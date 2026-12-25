//! Claude Code official `/statusline` zero-credential quota bridge:
//! stdin JSON payload parser (`rate_limits.five_hour`, `rate_limits.seven_day`, `cost`, `context_window`),
//! PII-stripped atomic companion state persistence (`claude_statusline_state.json`),
//! hot-reloading reader, and [`QuotaProvider`] implementation for [`QuotaProviderKind::ClaudeCode`].
//!
//! Safety guarantees:
//!   - Strictly zero network requests and zero credential access (never touches `.credentials.json` or auth files).
//!   - Strips all PII (`session_id`, `transcript_path`, `cwd`, `workspace`, `email`, `account`) before persistence.
//!   - Companion state `claude_statusline_state.json` is stored ONLY beside Gauge's own executable.
//!   - `~/.claude/settings.json` is NEVER modified silently; only explicit opt-in `--provider claude --install`
//!     backs up the file and protects third-party `statusLine` entries.

use chrono::{DateTime, Utc};
use serde::ser::{Serialize, SerializeMap, Serializer};
use serde_json::{json, Map, Value};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use super::bridge::{
    format_statusline_command_value, CliStatuslineInstallOutcome, CliStatuslineStatus,
};
use super::io::{
    atomic_write_file_with, atomic_write_json, default_companion_path, regular_file_sig, FileSig,
};
use super::types::{ProviderQuotaSnapshot, QuotaBucket, QuotaProvider, QuotaProviderKind};

const MIN_VALID_EPOCH_SECS: i64 = 1_577_836_800; // 2020-01-01T00:00:00Z
const MAX_VALID_EPOCH_SECS: i64 = 4_102_444_800; // 2100-01-01T00:00:00Z
const MAX_STATE_FILE_BYTES: u64 = 256 * 1024;
const SAME_WINDOW_TOLERANCE_SECS: i64 = 120;

/// Single rolling rate-limit window emitted by Claude Code `statusLine` JSON (`five_hour` / `seven_day`).
#[derive(Debug, Clone, PartialEq)]
pub struct ClaudeRateLimitWindow {
    /// Percentage of the window consumed (`0.0..=100.0`, occasionally >100 if overdrawn).
    pub used_percentage: f64,
    /// Absolute UTC reset timestamp parsed from `resets_at` (epoch seconds, epoch ms, or RFC3339).
    pub resets_at_utc: Option<DateTime<Utc>>,
}

impl ClaudeRateLimitWindow {
    pub fn remaining_fraction(&self) -> f64 {
        if !self.used_percentage.is_finite() {
            return 1.0;
        }
        ((100.0 - self.used_percentage) / 100.0).clamp(0.0, 1.0)
    }

    pub fn is_expired_at(&self, now_utc: DateTime<Utc>) -> bool {
        self.resets_at_utc
            .filter(|t| t.timestamp() > MIN_VALID_EPOCH_SECS)
            .is_some_and(|rt| rt <= now_utc)
    }
}

/// Sanitized, PII-free snapshot of Claude Code's native `statusLine` telemetry.
#[derive(Debug, Clone, PartialEq)]
pub struct ClaudeStatuslineSnapshot {
    pub captured_at_utc: DateTime<Utc>,
    pub model_id: String,
    pub model_display: String,
    pub plan_tier: String,
    pub context_used_pct: Option<f64>,
    pub context_window_size: Option<u64>,
    pub session_cost_usd: Option<f64>,
    pub total_api_duration_ms: Option<u64>,
    pub total_duration_ms: Option<u64>,
    pub five_hour: Option<ClaudeRateLimitWindow>,
    pub seven_day: Option<ClaudeRateLimitWindow>,
    pub extra_windows: Vec<(String, ClaudeRateLimitWindow)>,
}

impl ClaudeStatuslineSnapshot {
    pub fn has_any_window(&self) -> bool {
        self.five_hour.is_some() || self.seven_day.is_some() || !self.extra_windows.is_empty()
    }

    pub fn has_any_active_window(&self, now_utc: DateTime<Utc>) -> bool {
        self.five_hour.as_ref().is_some_and(|w| !w.is_expired_at(now_utc))
            || self.seven_day.as_ref().is_some_and(|w| !w.is_expired_at(now_utc))
            || self
                .extra_windows
                .iter()
                .any(|(_, w)| !w.is_expired_at(now_utc))
    }

    fn make_bucket(
        &self,
        id: String,
        label: String,
        window_seconds: Option<i64>,
        win: &ClaudeRateLimitWindow,
        now_utc: DateTime<Utc>,
    ) -> QuotaBucket {
        let reset_time_utc = win
            .resets_at_utc
            .filter(|t| t.timestamp() > MIN_VALID_EPOCH_SECS);
        let reset_in_seconds = reset_time_utc.map(|rt| (rt - now_utc).num_seconds().max(0));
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
            rebound_since_utc: None,
            rebound_count: 0,
        }
    }

    pub fn to_quota_buckets(&self, now_utc: DateTime<Utc>) -> Vec<QuotaBucket> {
        let mut buckets = Vec::with_capacity(2 + self.extra_windows.len());
        if let Some(ref w) = self.five_hour {
            buckets.push(self.make_bucket(
                "claude-5h".to_string(),
                "Claude 5h".to_string(),
                Some(5 * 3600),
                w,
                now_utc,
            ));
        }
        if let Some(ref w) = self.seven_day {
            buckets.push(self.make_bucket(
                "claude-weekly".to_string(),
                "Claude 7d".to_string(),
                Some(7 * 86_400),
                w,
                now_utc,
            ));
        }
        for (raw_key, w) in &self.extra_windows {
            let (id, label, win_secs) = classify_extra_window(raw_key);
            buckets.push(self.make_bucket(id, label, win_secs, w, now_utc));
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

    pub fn session_summary(&self) -> Option<String> {
        let mut parts = Vec::new();
        if let Some(usd) = self.session_cost_usd.filter(|v| v.is_finite() && *v > 0.004) {
            parts.push(format!("Session ${usd:.2}"));
        }
        if let Some(api_ms) = self.total_api_duration_ms.filter(|&ms| ms >= 1000) {
            let secs = api_ms as f64 / 1000.0;
            if secs >= 60.0 {
                let total_secs = api_ms / 1000 + u64::from(api_ms % 1000 >= 500);
                let m = total_secs / 60;
                let s = total_secs % 60;
                parts.push(format!("API {m}m{s:02}s"));
            } else {
                parts.push(format!("API {secs:.1}s"));
            }
        }
        (!parts.is_empty()).then(|| parts.join(" · "))
    }

    pub fn to_provider_snapshot(&self, now_utc: DateTime<Utc>) -> ProviderQuotaSnapshot {
        ProviderQuotaSnapshot {
            provider: QuotaProviderKind::ClaudeCode,
            captured_at_utc: self.captured_at_utc,
            plan_tier: self.plan_tier.clone(),
            model_display: if !self.model_display.is_empty() {
                self.model_display.clone()
            } else {
                self.model_id.clone()
            },
            source_note: "Claude Code /statusline".to_string(),
            buckets: self.to_quota_buckets(now_utc),
            credits_summary: self.session_summary(),
        }
    }
}

fn classify_extra_window(raw_key: &str) -> (String, String, Option<i64>) {
    let low = raw_key.trim().to_ascii_lowercase();
    let slug: String = low
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect::<String>()
        .trim_matches('-')
        .to_string();
    let id = if slug.starts_with("claude-") {
        slug
    } else {
        format!("claude-{slug}")
    };
    let win_secs = if low.contains("five_hour") || low.contains("5h") {
        Some(5 * 3600)
    } else if low.contains("seven_day") || low.contains("7d") || low.contains("week") {
        Some(7 * 86_400)
    } else if low.contains("day") || low.contains("24h") {
        Some(86_400)
    } else {
        None
    };
    let label = if low.contains("sonnet") && (low.contains("seven_day") || low.contains("7d")) {
        "Claude Sonnet 7d".to_string()
    } else if low.contains("opus") && (low.contains("seven_day") || low.contains("7d")) {
        "Claude Opus 7d".to_string()
    } else if low.contains("sonnet") && (low.contains("five_hour") || low.contains("5h")) {
        "Claude Sonnet 5h".to_string()
    } else if low.contains("opus") && (low.contains("five_hour") || low.contains("5h")) {
        "Claude Opus 5h".to_string()
    } else {
        let clean = raw_key.replace('_', " ");
        format!("Claude {clean}")
    };
    (id, label, win_secs)
}

fn parse_resets_at_value(val: &Value) -> Option<DateTime<Utc>> {
    match val {
        Value::Number(n) => {
            let secs = if let Some(i) = n.as_i64() {
                if i > 10_000_000_000 {
                    i / 1000
                } else {
                    i
                }
            } else if let Some(f) = n.as_f64().filter(|v| v.is_finite() && *v > 0.0) {
                let s = if f > 10_000_000_000.0 { f / 1000.0 } else { f };
                if s > MAX_VALID_EPOCH_SECS as f64 {
                    return None;
                }
                s.round() as i64
            } else {
                return None;
            };
            if !(MIN_VALID_EPOCH_SECS..=MAX_VALID_EPOCH_SECS).contains(&secs) {
                return None;
            }
            DateTime::from_timestamp(secs, 0)
        }
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return None;
            }
            if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
                let utc = dt.with_timezone(&Utc);
                return (MIN_VALID_EPOCH_SECS..=MAX_VALID_EPOCH_SECS)
                    .contains(&utc.timestamp())
                    .then_some(utc);
            }
            if let Ok(i) = trimmed.parse::<i64>() {
                let secs = if i > 10_000_000_000 { i / 1000 } else { i };
                if (MIN_VALID_EPOCH_SECS..=MAX_VALID_EPOCH_SECS).contains(&secs) {
                    return DateTime::from_timestamp(secs, 0);
                }
            }
            None
        }
        _ => None,
    }
}

fn parse_rate_limit_window(obj: &Map<String, Value>) -> Option<ClaudeRateLimitWindow> {
    let used_percentage = obj
        .get("used_percentage")
        .or_else(|| obj.get("used_percent"))
        .or_else(|| obj.get("utilization"))
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && *v >= 0.0 && *v <= 1000.0)?;
    let resets_at_utc = obj
        .get("resets_at")
        .or_else(|| obj.get("reset_time"))
        .and_then(parse_resets_at_value);
    Some(ClaudeRateLimitWindow {
        used_percentage,
        resets_at_utc,
    })
}

fn sanitize_short_label(raw: &str, max_chars: usize) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    trimmed
        .chars()
        .filter(|c| !c.is_control())
        .take(max_chars)
        .collect()
}

/// Parses either a raw Claude Code `statusLine` stdin JSON payload OR Gauge's persisted
/// `claude_statusline_state.json` wrapper. Returns `None` on invalid/non-object JSON.
///
/// Deliberately ignores all PII fields (`session_id`, `transcript_path`, `cwd`, `workspace`,
/// `email`, `account`).
pub fn parse_claude_statusline_payload(
    text: &str,
    fallback_now: DateTime<Utc>,
) -> Option<ClaudeStatuslineSnapshot> {
    let trimmed = text.trim_start_matches('\u{feff}').trim();
    if trimmed.is_empty() {
        return None;
    }
    let val: Value = serde_json::from_str(trimmed).ok()?;
    let root = val.as_object()?;

    let captured_at_utc = root
        .get("captured_at")
        .and_then(Value::as_str)
        .and_then(|s| DateTime::parse_from_rfc3339(s.trim()).ok())
        .map(|d| d.with_timezone(&Utc))
        .unwrap_or(fallback_now);

    let payload = root
        .get("payload")
        .and_then(Value::as_object)
        .unwrap_or(root);

    let (model_id, model_display) = match payload.get("model") {
        Some(Value::Object(m)) => {
            let id = m
                .get("id")
                .and_then(Value::as_str)
                .map(|s| sanitize_short_label(s, 80))
                .unwrap_or_default();
            let disp = m
                .get("display_name")
                .and_then(Value::as_str)
                .map(|s| sanitize_short_label(s, 80))
                .unwrap_or_default();
            (id, disp)
        }
        Some(Value::String(s)) => {
            let clean = sanitize_short_label(s, 80);
            (clean.clone(), clean)
        }
        _ => (String::new(), String::new()),
    };

    let plan_tier = payload
        .get("plan_tier")
        .or_else(|| payload.get("plan"))
        .and_then(Value::as_str)
        .map(|s| sanitize_short_label(s, 40))
        .unwrap_or_default();

    let ctx_obj = payload.get("context_window").and_then(Value::as_object);
    let context_used_pct = ctx_obj
        .and_then(|c| c.get("used_percentage"))
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && *v >= 0.0)
        .map(|v| v.clamp(0.0, 100.0));
    let context_window_size = ctx_obj
        .and_then(|c| c.get("context_window_size"))
        .and_then(Value::as_u64)
        .filter(|&v| v > 0);

    let cost_obj = payload.get("cost").and_then(Value::as_object);
    let session_cost_usd = cost_obj
        .and_then(|c| {
            c.get("total_cost_usd")
                .or_else(|| c.get("total_usd"))
                .or_else(|| c.get("cost_usd"))
        })
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && *v >= 0.0);
    let total_api_duration_ms = cost_obj
        .and_then(|c| c.get("total_api_duration_ms"))
        .and_then(Value::as_u64);
    let total_duration_ms = cost_obj
        .and_then(|c| c.get("total_duration_ms"))
        .and_then(Value::as_u64);

    let mut five_hour = None;
    let mut seven_day = None;
    let mut extra_windows = Vec::new();

    if let Some(rl) = payload.get("rate_limits").and_then(Value::as_object) {
        if let Some(fh) = rl
            .get("five_hour")
            .and_then(Value::as_object)
            .and_then(parse_rate_limit_window)
        {
            five_hour = Some(fh);
        }
        if let Some(sd) = rl
            .get("seven_day")
            .and_then(Value::as_object)
            .and_then(parse_rate_limit_window)
        {
            seven_day = Some(sd);
        }
        for (k, v) in rl {
            if k == "five_hour" || k == "seven_day" {
                continue;
            }
            if let Some(obj) = v.as_object() {
                if let Some(win) = parse_rate_limit_window(obj) {
                    let key_clean = sanitize_short_label(k, 40);
                    if !key_clean.is_empty() {
                        extra_windows.push((key_clean, win));
                    }
                }
            }
        }
        extra_windows.sort_by(|a, b| a.0.cmp(&b.0));
    }

    // Require at least one recognized Claude Code statusLine field so arbitrary unrelated JSON
    // objects like `{"foo": 123}` do not overwrite valid cached state.
    let has_any_signal = !model_id.is_empty()
        || !model_display.is_empty()
        || context_used_pct.is_some()
        || session_cost_usd.is_some()
        || total_api_duration_ms.is_some()
        || five_hour.is_some()
        || seven_day.is_some()
        || !extra_windows.is_empty();
    if !has_any_signal {
        return None;
    }

    Some(ClaudeStatuslineSnapshot {
        captured_at_utc,
        model_id,
        model_display,
        plan_tier,
        context_used_pct,
        context_window_size,
        session_cost_usd,
        total_api_duration_ms,
        total_duration_ms,
        five_hour,
        seven_day,
        extra_windows,
    })
}

fn merge_window(
    incoming: Option<&ClaudeRateLimitWindow>,
    existing: Option<&ClaudeRateLimitWindow>,
    now_utc: DateTime<Utc>,
) -> Option<ClaudeRateLimitWindow> {
    match (incoming, existing) {
        (Some(inc), Some(prev)) => {
            if prev.is_expired_at(now_utc) {
                return Some(inc.clone());
            }
            match (inc.resets_at_utc, prev.resets_at_utc) {
                (Some(rt_inc), Some(rt_prev)) => {
                    let diff = (rt_inc - rt_prev).num_seconds();
                    if diff > SAME_WINDOW_TOLERANCE_SECS {
                        // Rolled over to a brand-new window.
                        Some(inc.clone())
                    } else if diff < -SAME_WINDOW_TOLERANCE_SECS {
                        // Incoming is an older stale window than existing.
                        Some(prev.clone())
                    } else {
                        // Same rolling window: guard against concurrent session rollback.
                        let used = inc.used_percentage.max(prev.used_percentage);
                        Some(ClaudeRateLimitWindow {
                            used_percentage: used,
                            resets_at_utc: Some(rt_inc.max(rt_prev)),
                        })
                    }
                }
                (Some(_), None) => Some(inc.clone()),
                (None, Some(rt_prev)) => Some(ClaudeRateLimitWindow {
                    used_percentage: inc.used_percentage.max(prev.used_percentage),
                    resets_at_utc: Some(rt_prev),
                }),
                (None, None) => Some(ClaudeRateLimitWindow {
                    used_percentage: inc.used_percentage.max(prev.used_percentage),
                    resets_at_utc: None,
                }),
            }
        }
        (Some(inc), None) => Some(inc.clone()),
        (None, Some(prev)) => (!prev.is_expired_at(now_utc)).then(|| prev.clone()),
        (None, None) => None,
    }
}

/// Anti-rollback cross-session merge for concurrent Claude Code terminals.
///
/// If an incoming startup payload has not populated `rate_limits` yet, preserves active
/// windows and original `captured_at_utc` from `existing` so staleness stays truthful.
pub fn merge_claude_statusline_state(
    incoming: &ClaudeStatuslineSnapshot,
    existing: Option<&ClaudeStatuslineSnapshot>,
    now_utc: DateTime<Utc>,
) -> ClaudeStatuslineSnapshot {
    let Some(prev) = existing else {
        return incoming.clone();
    };
    if !incoming.has_any_window() {
        let mut out = incoming.clone();
        if prev.has_any_active_window(now_utc) {
            out.captured_at_utc = prev.captured_at_utc;
            out.five_hour = prev
                .five_hour
                .as_ref()
                .filter(|w| !w.is_expired_at(now_utc))
                .cloned();
            out.seven_day = prev
                .seven_day
                .as_ref()
                .filter(|w| !w.is_expired_at(now_utc))
                .cloned();
            out.extra_windows = prev
                .extra_windows
                .iter()
                .filter(|(_, w)| !w.is_expired_at(now_utc))
                .cloned()
                .collect();
        }
        return out;
    }

    let five_hour = merge_window(incoming.five_hour.as_ref(), prev.five_hour.as_ref(), now_utc);
    let seven_day = merge_window(incoming.seven_day.as_ref(), prev.seven_day.as_ref(), now_utc);

    let mut extra_windows = Vec::new();
    for (k, inc_w) in &incoming.extra_windows {
        let prev_w = prev
            .extra_windows
            .iter()
            .find(|(pk, _)| pk == k)
            .map(|(_, w)| w);
        if let Some(m) = merge_window(Some(inc_w), prev_w, now_utc) {
            extra_windows.push((k.clone(), m));
        }
    }
    for (pk, prev_w) in &prev.extra_windows {
        if !extra_windows.iter().any(|(k, _)| k == pk) && !prev_w.is_expired_at(now_utc) {
            extra_windows.push((pk.clone(), prev_w.clone()));
        }
    }
    extra_windows.sort_by(|a, b| a.0.cmp(&b.0));

    ClaudeStatuslineSnapshot {
        captured_at_utc: incoming.captured_at_utc.max(prev.captured_at_utc),
        model_id: if !incoming.model_id.is_empty() {
            incoming.model_id.clone()
        } else {
            prev.model_id.clone()
        },
        model_display: if !incoming.model_display.is_empty() {
            incoming.model_display.clone()
        } else {
            prev.model_display.clone()
        },
        plan_tier: if !incoming.plan_tier.is_empty() {
            incoming.plan_tier.clone()
        } else {
            prev.plan_tier.clone()
        },
        context_used_pct: incoming.context_used_pct.or(prev.context_used_pct),
        context_window_size: incoming.context_window_size.or(prev.context_window_size),
        session_cost_usd: incoming.session_cost_usd.or(prev.session_cost_usd),
        total_api_duration_ms: incoming.total_api_duration_ms.or(prev.total_api_duration_ms),
        total_duration_ms: incoming.total_duration_ms.or(prev.total_duration_ms),
        five_hour,
        seven_day,
        extra_windows,
    }
}

/// Atomically writes a PII-stripped `claude_statusline_state.json` snapshot.
pub fn save_claude_statusline_state(
    path: &Path,
    snap: &ClaudeStatuslineSnapshot,
) -> Result<(), String> {
    struct WinSer<'a>(&'a ClaudeRateLimitWindow);
    impl<'a> Serialize for WinSer<'a> {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            let mut map = serializer.serialize_map(None)?;
            let rounded = (self.0.used_percentage * 100.0).round() / 100.0;
            map.serialize_entry("used_percentage", &rounded)?;
            if let Some(rt) = self.0.resets_at_utc {
                map.serialize_entry("resets_at", &rt.timestamp())?;
            }
            map.end()
        }
    }

    struct RateLimitsSer<'a>(&'a ClaudeStatuslineSnapshot);
    impl<'a> Serialize for RateLimitsSer<'a> {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            let mut map = serializer.serialize_map(None)?;
            if let Some(ref w) = self.0.five_hour {
                map.serialize_entry("five_hour", &WinSer(w))?;
            }
            if let Some(ref w) = self.0.seven_day {
                map.serialize_entry("seven_day", &WinSer(w))?;
            }
            for (k, w) in &self.0.extra_windows {
                map.serialize_entry(k, &WinSer(w))?;
            }
            map.end()
        }
    }

    struct ModelSer<'a>(&'a str, &'a str);
    impl<'a> Serialize for ModelSer<'a> {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            let mut map = serializer.serialize_map(None)?;
            if !self.0.is_empty() {
                map.serialize_entry("id", self.0)?;
            }
            if !self.1.is_empty() {
                map.serialize_entry("display_name", self.1)?;
            }
            map.end()
        }
    }

    struct CtxSer {
        used_percentage: Option<f64>,
        context_window_size: Option<u64>,
    }
    impl Serialize for CtxSer {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            let mut map = serializer.serialize_map(None)?;
            if let Some(pct) = self.used_percentage {
                let rounded = (pct * 100.0).round() / 100.0;
                map.serialize_entry("used_percentage", &rounded)?;
            }
            if let Some(sz) = self.context_window_size {
                map.serialize_entry("context_window_size", &sz)?;
            }
            map.end()
        }
    }

    struct CostSer {
        total_cost_usd: Option<f64>,
        total_api_duration_ms: Option<u64>,
        total_duration_ms: Option<u64>,
    }
    impl Serialize for CostSer {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            let mut map = serializer.serialize_map(None)?;
            if let Some(usd) = self.total_cost_usd {
                let rounded = (usd * 1_000_000.0).round() / 1_000_000.0;
                map.serialize_entry("total_cost_usd", &rounded)?;
            }
            if let Some(ms) = self.total_api_duration_ms {
                map.serialize_entry("total_api_duration_ms", &ms)?;
            }
            if let Some(ms) = self.total_duration_ms {
                map.serialize_entry("total_duration_ms", &ms)?;
            }
            map.end()
        }
    }

    struct PayloadSer<'a>(&'a ClaudeStatuslineSnapshot);
    impl<'a> Serialize for PayloadSer<'a> {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            let s = self.0;
            let mut map = serializer.serialize_map(None)?;
            if !s.plan_tier.is_empty() {
                map.serialize_entry("plan_tier", &s.plan_tier)?;
            }
            if !s.model_id.is_empty() || !s.model_display.is_empty() {
                map.serialize_entry("model", &ModelSer(&s.model_id, &s.model_display))?;
            }
            if s.context_used_pct.is_some() || s.context_window_size.is_some() {
                map.serialize_entry(
                    "context_window",
                    &CtxSer {
                        used_percentage: s.context_used_pct,
                        context_window_size: s.context_window_size,
                    },
                )?;
            }
            if s.session_cost_usd.is_some()
                || s.total_api_duration_ms.is_some()
                || s.total_duration_ms.is_some()
            {
                map.serialize_entry(
                    "cost",
                    &CostSer {
                        total_cost_usd: s.session_cost_usd,
                        total_api_duration_ms: s.total_api_duration_ms,
                        total_duration_ms: s.total_duration_ms,
                    },
                )?;
            }
            if s.has_any_window() {
                map.serialize_entry("rate_limits", &RateLimitsSer(s))?;
            }
            map.end()
        }
    }

    struct RootSer<'a> {
        captured_at: String,
        snap: &'a ClaudeStatuslineSnapshot,
    }
    impl<'a> Serialize for RootSer<'a> {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            let mut map = serializer.serialize_map(Some(4))?;
            map.serialize_entry("schema_version", &1u8)?;
            map.serialize_entry("provider", "claude_code")?;
            map.serialize_entry("captured_at", &self.captured_at)?;
            map.serialize_entry("payload", &PayloadSer(self.snap))?;
            map.end()
        }
    }

    let root = RootSer {
        captured_at: snap.captured_at_utc.to_rfc3339(),
        snap,
    };
    atomic_write_file_with(path, false, |bw| {
        serde_json::to_writer(&mut *bw, &root).map_err(|e| format!("序列化失败: {e}"))?;
        bw.write_all(b"\n").map_err(|e| format!("写入失败: {e}"))
    })
}

/// Strictly read-only, bounded loader for `claude_statusline_state.json` (rejects symlinks).
pub fn load_claude_statusline_state(path: &Path) -> Option<ClaudeStatuslineSnapshot> {
    let meta = fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink()
        || !meta.is_file()
        || meta.len() == 0
        || meta.len() > MAX_STATE_FILE_BYTES
    {
        return None;
    }
    let text = fs::read_to_string(path).ok()?;
    parse_claude_statusline_payload(&text, Utc::now())
}

/// Hot-reloading [`QuotaProvider`] backed by app-local `claude_statusline_state.json`.
pub struct ClaudeCodeQuotaProvider {
    path: Option<PathBuf>,
    sig: Option<FileSig>,
    cached: Option<ClaudeStatuslineSnapshot>,
}

impl ClaudeCodeQuotaProvider {
    pub fn new(path: Option<PathBuf>) -> Self {
        let mut p = Self {
            path,
            sig: None,
            cached: None,
        };
        p.refresh();
        p
    }

    pub fn default_path() -> Option<PathBuf> {
        default_companion_path("claude_statusline_state.json")
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub fn raw_snapshot(&self) -> Option<&ClaudeStatuslineSnapshot> {
        self.cached.as_ref()
    }

    /// Hot-reloads `claude_statusline_state.json` if mtime/size changed. Returns `true` on change.
    pub fn refresh(&mut self) -> bool {
        let Some(path) = self.path.as_deref() else {
            return false;
        };
        let sig = regular_file_sig(path);
        if sig == self.sig {
            return false;
        }
        self.sig = sig;
        match sig {
            None => {
                let had = self.cached.is_some();
                self.cached = None;
                had
            }
            Some(s) if s.len == 0 || s.len > MAX_STATE_FILE_BYTES => {
                let had = self.cached.is_some();
                self.cached = None;
                had
            }
            Some(_) => {
                if let Ok(mut f) = File::open(path) {
                    let mut text = String::new();
                    if f.read_to_string(&mut text).is_ok() {
                        self.cached = parse_claude_statusline_payload(&text, Utc::now());
                        return true;
                    }
                }
                false
            }
        }
    }
}

impl QuotaProvider for ClaudeCodeQuotaProvider {
    fn kind(&self) -> QuotaProviderKind {
        QuotaProviderKind::ClaudeCode
    }

    fn refresh(&mut self) -> bool {
        ClaudeCodeQuotaProvider::refresh(self)
    }

    fn snapshot(&self, now_utc: DateTime<Utc>) -> Option<ProviderQuotaSnapshot> {
        let raw = self.cached.as_ref().filter(|s| s.has_any_window())?;
        Some(raw.to_provider_snapshot(now_utc))
    }
}

// ---------- Opt-in Claude Code `~/.claude/settings.json` Snippet & Installer ----------

pub fn default_claude_settings_path() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("CLAUDE_CONFIG_DIR").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(dir).join("settings.json"));
    }
    let home = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .filter(|v| !v.is_empty())?;
    Some(PathBuf::from(home).join(".claude").join("settings.json"))
}

pub fn format_claude_statusline_command_value(exe_path: &Path) -> String {
    format!("{} --provider claude", format_statusline_command_value(exe_path))
}

pub fn format_claude_statusline_settings_snippet(exe_path: &Path) -> String {
    let cmd = format_claude_statusline_command_value(exe_path);
    let val = json!({
        "statusLine": {
            "type": "command",
            "command": cmd
        }
    });
    serde_json::to_string_pretty(&val).unwrap_or_else(|_| {
        format!(
            "{{\n  \"statusLine\": {{\n    \"type\": \"command\",\n    \"command\": \"{}\"\n  }}\n}}",
            cmd.replace('\\', "\\\\")
        )
    })
}

fn normalize_first_token(raw: &str) -> String {
    let trimmed = raw.trim();
    let token = if let Some(rest) = trimmed.strip_prefix('"') {
        rest.split('"').next().unwrap_or(rest)
    } else if let Some(rest) = trimmed.strip_prefix('\'') {
        rest.split('\'').next().unwrap_or(rest)
    } else {
        trimmed.split_whitespace().next().unwrap_or(trimmed)
    };
    token
        .trim()
        .trim_start_matches(r"\\?\")
        .replace('/', "\\")
        .to_ascii_lowercase()
}

pub fn is_gauge_managed_claude_statusline_cmd(cmd: &str) -> bool {
    let norm = normalize_first_token(cmd);
    let leaf = norm.rsplit('\\').next().unwrap_or(norm.as_str());
    matches!(
        leaf,
        "agy-statusline.exe"
            | "agy-statusline.cmd"
            | "agy-statusline"
            | "claude-statusline.exe"
            | "claude-statusline.cmd"
            | "claude-statusline"
    )
}

pub fn inspect_claude_statusline_at(
    settings_path: &Path,
    current_exe: &Path,
) -> CliStatuslineStatus {
    let Some(cli_dir) = settings_path.parent() else {
        return CliStatuslineStatus::CliDirMissing;
    };
    match fs::symlink_metadata(cli_dir) {
        Ok(m) if !m.file_type().is_symlink() && m.is_dir() => {}
        _ => return CliStatuslineStatus::CliDirMissing,
    }
    let meta = match fs::symlink_metadata(settings_path) {
        Ok(m) => m,
        Err(_) => return CliStatuslineStatus::NotConfigured,
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return CliStatuslineStatus::ParseError("settings.json 为符号链接或非常规文件".into());
    }
    let mut text = String::new();
    if let Err(e) = File::open(settings_path).and_then(|mut f| f.read_to_string(&mut text)) {
        return CliStatuslineStatus::ParseError(format!("读取失败: {e}"));
    }
    let trimmed = text.trim_start_matches('\u{feff}').trim();
    if trimmed.is_empty() {
        return CliStatuslineStatus::NotConfigured;
    }
    let val: Value = match serde_json::from_str(trimmed) {
        Ok(v) => v,
        Err(e) => return CliStatuslineStatus::ParseError(format!("JSON 格式错误: {e}")),
    };
    let Some(root) = val.as_object() else {
        return CliStatuslineStatus::ParseError("settings.json 根节点不是 JSON 对象".into());
    };
    let Some(sl) = root.get("statusLine") else {
        return CliStatuslineStatus::NotConfigured;
    };
    if sl.is_null() {
        return CliStatuslineStatus::NotConfigured;
    }
    let cmd = match sl {
        Value::Object(map) => map
            .get("command")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string(),
        Value::String(s) => s.trim().to_string(),
        _ => {
            return CliStatuslineStatus::ThirdParty {
                command: "(非标准配置)".into(),
            }
        }
    };
    if cmd.is_empty() {
        return CliStatuslineStatus::NotConfigured;
    }
    if is_gauge_managed_claude_statusline_cmd(&cmd) {
        let desired = format_claude_statusline_command_value(current_exe);
        let same_exe = normalize_first_token(&cmd) == normalize_first_token(&desired);
        let has_claude_flag = cmd.to_ascii_lowercase().contains("--provider")
            && cmd.to_ascii_lowercase().contains("claude");
        if same_exe && has_claude_flag {
            CliStatuslineStatus::ManagedCurrent { command: cmd }
        } else {
            CliStatuslineStatus::ManagedOtherPath { command: cmd }
        }
    } else {
        CliStatuslineStatus::ThirdParty { command: cmd }
    }
}

/// Explicitly writes Gauge's Claude Code `statusLine` entry into `settings.json` with backup
/// (`settings.json.gauge.bak`) and third-party protection. Never invoked automatically.
pub fn install_claude_statusline_at(
    settings_path: &Path,
    exe_path: &Path,
    force_replace_third_party: bool,
) -> Result<CliStatuslineInstallOutcome, String> {
    let cli_dir = settings_path
        .parent()
        .ok_or_else(|| "无法解析 Claude Code 配置目录".to_string())?;
    match fs::symlink_metadata(cli_dir) {
        Ok(m) if !m.file_type().is_symlink() && m.is_dir() => {}
        _ => return Err("未检测到 ~/.claude 目录，请先运行一次 Claude Code".into()),
    }

    let mut had_existing_file = false;
    let mut existing_raw = String::new();
    let mut root_map = Map::new();
    if let Ok(meta) = fs::symlink_metadata(settings_path) {
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err("拒绝写入符号链接或非常规 settings.json".into());
        }
        had_existing_file = true;
        File::open(settings_path)
            .and_then(|mut f| f.read_to_string(&mut existing_raw))
            .map_err(|e| format!("读取 settings.json 失败: {e}"))?;
        let trimmed = existing_raw.trim_start_matches('\u{feff}').trim();
        if !trimmed.is_empty() {
            let val: Value = serde_json::from_str(trimmed)
                .map_err(|e| format!("settings.json JSON 解析失败，为安全已中止写入: {e}"))?;
            root_map = val
                .as_object()
                .cloned()
                .ok_or_else(|| "settings.json 根节点不是 JSON 对象，已中止写入".to_string())?;
        }
    }

    let desired_cmd = format_claude_statusline_command_value(exe_path);
    let mut replaced_third_party = false;
    if let Some(existing_sl) = root_map.get("statusLine").filter(|v| !v.is_null()) {
        let existing_cmd = match existing_sl {
            Value::Object(m) => m
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string(),
            Value::String(s) => s.trim().to_string(),
            _ => "(非标准配置)".into(),
        };
        if !existing_cmd.is_empty() {
            if is_gauge_managed_claude_statusline_cmd(&existing_cmd) {
                let same_exe =
                    normalize_first_token(&existing_cmd) == normalize_first_token(&desired_cmd);
                let has_claude_flag = existing_cmd.to_ascii_lowercase().contains("--provider")
                    && existing_cmd.to_ascii_lowercase().contains("claude");
                let already_std = existing_sl
                    .as_object()
                    .is_some_and(|m| m.get("type").and_then(Value::as_str) == Some("command"));
                if same_exe && has_claude_flag && already_std {
                    return Ok(CliStatuslineInstallOutcome {
                        backup_path: None,
                        replaced_third_party: false,
                        already_current: true,
                    });
                }
            } else if !force_replace_third_party {
                return Err(format!(
                    "检测到已有其他 statusLine 配置（{}），已保护未覆盖",
                    existing_cmd
                ));
            } else {
                replaced_third_party = true;
            }
        }
    }

    let backup_path = if had_existing_file {
        let bak = cli_dir.join("settings.json.gauge.bak");
        atomic_write_file_with(&bak, true, |w| {
            w.write_all(existing_raw.as_bytes())
                .map_err(|e| format!("备份失败: {e}"))
        })?;
        Some(bak)
    } else {
        None
    };

    root_map.insert(
        "statusLine".to_string(),
        json!({
            "type": "command",
            "command": desired_cmd
        }),
    );
    let out = serde_json::to_string_pretty(&Value::Object(root_map))
        .map_err(|e| format!("序列化 settings.json 失败: {e}"))?;
    atomic_write_json(settings_path, &format!("{out}\n"))?;

    Ok(CliStatuslineInstallOutcome {
        backup_path,
        replaced_third_party,
        already_current: false,
    })
}

pub fn uninstall_claude_statusline_at(settings_path: &Path) -> Result<bool, String> {
    let meta = match fs::symlink_metadata(settings_path) {
        Ok(m) => m,
        Err(_) => return Ok(false),
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err("拒绝修改符号链接或非常规 settings.json".into());
    }
    let mut raw = String::new();
    File::open(settings_path)
        .and_then(|mut f| f.read_to_string(&mut raw))
        .map_err(|e| format!("读取 settings.json 失败: {e}"))?;
    let trimmed = raw.trim_start_matches('\u{feff}').trim();
    if trimmed.is_empty() {
        return Ok(false);
    }
    let val: Value = serde_json::from_str(trimmed)
        .map_err(|e| format!("settings.json JSON 解析失败: {e}"))?;
    let mut root_map = val
        .as_object()
        .cloned()
        .ok_or_else(|| "settings.json 根节点不是 JSON 对象".to_string())?;

    let Some(existing_sl) = root_map.get("statusLine") else {
        return Ok(false);
    };
    let existing_cmd = match existing_sl {
        Value::Object(m) => m
            .get("command")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string(),
        Value::String(s) => s.trim().to_string(),
        _ => String::new(),
    };
    if !is_gauge_managed_claude_statusline_cmd(&existing_cmd) {
        return Err("当前 statusLine 并非由 Gauge 接入，已保护未移除".into());
    }
    if let Some(cli_dir) = settings_path.parent() {
        let bak = cli_dir.join("settings.json.gauge.uninstall.bak");
        let _ = atomic_write_file_with(&bak, true, |w| {
            w.write_all(raw.as_bytes()).map_err(|e| format!("{e}"))
        });
    }
    root_map.remove("statusLine");
    let out = serde_json::to_string_pretty(&Value::Object(root_map))
        .map_err(|e| format!("序列化失败: {e}"))?;
    atomic_write_json(settings_path, &format!("{out}\n"))?;
    Ok(true)
}
