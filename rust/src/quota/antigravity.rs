//! Antigravity CLI `/statusline` quota provider: payload parser, PII-stripped atomic state
//! persistence (`statusline_state.json`), hot-reloading reader, and `QuotaProvider` impl.

use chrono::{DateTime, Utc};
use serde_json::{Map, Value};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use super::calibration::apply_local_projection_to_buckets;
use super::io::{atomic_write_file_with, default_companion_path, regular_file_sig, FileSig};
use super::types::{
    friendly_bucket_label, ProviderQuotaSnapshot, QuotaBucket, QuotaFamily, QuotaProvenance,
    QuotaProvider, QuotaProviderKind, LAG_UNSCALED_UNITS_THRESHOLD, MAX_CALIB_PCT_PER_USD,
    MAX_LONG_WINDOW_PCT_PER_USD, MIN_CALIB_PCT_PER_USD, STATUSLINE_STALE_SECS,
};

#[derive(Debug, Clone)]
pub struct StatuslineSnapshot {
    pub captured_at_utc: DateTime<Utc>,
    pub plan_tier: String,
    pub model_display: String,
    pub agent_state: String,
    pub context_used_pct: Option<f64>,
    pub context_window_size: Option<u64>,
    pub official_cost_usd: Option<f64>,
    pub buckets: Vec<QuotaBucket>,
}

impl StatuslineSnapshot {
    pub fn has_any_projection(&self) -> bool {
        self.buckets.iter().any(|b| !b.disabled && b.is_projected())
    }

    /// Most relevant official observation timestamp for the active model family (or freshest active bucket),
    /// reflecting when quota values actually changed rather than mere UI redraws.
    pub fn effective_observed_at(&self, active_model_hint: Option<&str>) -> DateTime<Utc> {
        if let Some(primary) = self.primary_bucket(active_model_hint) {
            if let Some(obs) = primary.observed_at_utc {
                return obs;
            }
        }
        self.buckets
            .iter()
            .filter(|b| !b.disabled)
            .filter_map(|b| b.observed_at_utc)
            .max()
            .unwrap_or(self.captured_at_utc)
    }

    pub fn effective_observed_age_secs(
        &self,
        active_model_hint: Option<&str>,
        now_utc: DateTime<Utc>,
    ) -> i64 {
        (now_utc - self.effective_observed_at(active_model_hint))
            .num_seconds()
            .max(0)
    }

    pub fn provenance(&self, now_utc: DateTime<Utc>) -> QuotaProvenance {
        if self.buckets.is_empty() {
            return QuotaProvenance::LocalEstimate;
        }
        if self.has_any_projection() {
            return QuotaProvenance::OfficialProjected;
        }
        let heartbeat_age = (now_utc - self.captured_at_utc).num_seconds();
        if heartbeat_age > STATUSLINE_STALE_SECS {
            return QuotaProvenance::OfficialStale;
        }
        if let Some(primary) = self.primary_bucket(None) {
            let obs_age =
                (now_utc - primary.effective_observed_at(self.captured_at_utc)).num_seconds();
            if obs_age > STATUSLINE_STALE_SECS
                && primary.delta_units_since_anchor >= LAG_UNSCALED_UNITS_THRESHOLD
            {
                return QuotaProvenance::OfficialStale;
            }
        }
        QuotaProvenance::OfficialLive
    }

    pub fn age_secs(&self, now_utc: DateTime<Utc>) -> i64 {
        (now_utc - self.captured_at_utc).num_seconds().max(0)
    }

    /// Returns the tightest active quota bucket (lowest effective remaining percentage).
    pub fn tightest_bucket(&self) -> Option<&QuotaBucket> {
        self.buckets
            .iter()
            .filter(|b| !b.disabled && b.effective_remaining_pct().is_some())
            .min_by(|a, b| {
                a.effective_remaining_pct()
                    .unwrap_or(100.0)
                    .partial_cmp(&b.effective_remaining_pct().unwrap_or(100.0))
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
    }

    /// Picks the single most relevant active quota bucket for the active model family
    /// (matching `active_model_hint` or `self.model_display` first, otherwise the tightest pool).
    pub fn primary_bucket(&self, active_model_hint: Option<&str>) -> Option<&QuotaBucket> {
        let active: Vec<&QuotaBucket> = self
            .buckets
            .iter()
            .filter(|b| !b.disabled && b.effective_remaining_pct().is_some())
            .collect();
        if active.is_empty() {
            return None;
        }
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
        pool.iter().copied().min_by(|a, b| {
            a.priority_remaining_pct()
                .total_cmp(&b.priority_remaining_pct())
                .then_with(|| a.id.cmp(&b.id))
        })
    }

    /// Orders active buckets so the active model family's tightest pool appears first,
    /// followed by remaining active pools sorted by effective remaining percentage.
    pub fn prioritized_active_buckets(
        &self,
        active_model_hint: Option<&str>,
    ) -> Vec<&QuotaBucket> {
        let mut active: Vec<&QuotaBucket> = self
            .buckets
            .iter()
            .filter(|b| !b.disabled && b.effective_remaining_pct().is_some())
            .collect();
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
        active
    }

    /// Applies ephemeral live local quota projection on top of official anchor values
    /// without mutating official `remaining_fraction`.
    pub fn apply_local_projection<F>(&mut self, query_cum_from_day: F, now_utc: DateTime<Utc>)
    where
        F: Fn(&str, QuotaFamily) -> Option<f64>,
    {
        apply_local_projection_to_buckets(
            &mut self.buckets,
            self.captured_at_utc,
            query_cum_from_day,
            now_utc,
        );
    }

    /// Converts this Antigravity `/statusline` snapshot into the unified `ProviderQuotaSnapshot`.
    pub fn to_provider_snapshot(&self) -> ProviderQuotaSnapshot {
        ProviderQuotaSnapshot {
            provider: QuotaProviderKind::Antigravity,
            captured_at_utc: self.captured_at_utc,
            plan_tier: self.plan_tier.clone(),
            model_display: self.model_display.clone(),
            source_note: "Antigravity CLI /statusline".to_string(),
            buckets: self.buckets.clone(),
            credits_summary: None,
        }
    }
}

/// Ephemeral per-render CLI metadata extracted from `agy`'s `stdin` JSON payload.
/// Kept strictly in memory (NEVER persisted to `statusline_state.json`).
#[derive(Debug, Clone, Default)]
pub struct StatuslineStdinMeta {
    pub terminal_width: Option<usize>,
    pub conversation_id: Option<String>,
    pub cycle_mode: String,
    pub model_effort: String,
    pub vim_mode: String,
    pub waiting_for_approval: bool,
    pub active_subagents: usize,
}

fn extract_uuid_from_str(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    if bytes.len() < 36 {
        return None;
    }
    for i in 0..=bytes.len() - 36 {
        let seg = &bytes[i..i + 36];
        if seg[8] == b'-'
            && seg[13] == b'-'
            && seg[18] == b'-'
            && seg[23] == b'-'
            && seg.iter().enumerate().all(|(idx, &b)| {
                matches!(idx, 8 | 13 | 18 | 23) || b.is_ascii_hexdigit()
            })
        {
            return std::str::from_utf8(seg).ok().map(str::to_ascii_lowercase);
        }
    }
    None
}

/// Parses an official Antigravity CLI `statusLine` JSON payload (as documented at
/// `https://antigravity.google/docs/cli/statusline`) or our saved wrapper file.
pub fn parse_statusline_payload(
    text: &str,
    fallback_now: DateTime<Utc>,
) -> Option<StatuslineSnapshot> {
    parse_statusline_payload_with_meta(text, fallback_now).map(|(snap, _)| snap)
}

/// Parses an official Antigravity CLI `statusLine` JSON payload once, also extracting
/// optional `terminal_width` so `agy-statusline.exe` never parses stdin JSON twice.
pub fn parse_statusline_payload_with_width(
    text: &str,
    fallback_now: DateTime<Utc>,
) -> Option<(StatuslineSnapshot, Option<usize>)> {
    parse_statusline_payload_with_meta(text, fallback_now)
        .map(|(snap, meta)| (snap, meta.terminal_width))
}

/// Parses an official Antigravity CLI `statusLine` JSON payload together with ephemeral
/// in-memory terminal/session metadata (for live local TPS/cache lookup & 3-column rendering).
pub fn parse_statusline_payload_with_meta(
    text: &str,
    fallback_now: DateTime<Utc>,
) -> Option<(StatuslineSnapshot, StatuslineStdinMeta)> {
    let val: Value = serde_json::from_str(text).ok()?;
    let root = val.as_object()?;
    let terminal_width = root
        .get("terminal_width")
        .and_then(Value::as_u64)
        .map(|tw| (tw as usize).clamp(40, 320));

    let captured_at_utc = root
        .get("captured_at")
        .and_then(Value::as_str)
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|d| d.with_timezone(&Utc))
        .unwrap_or(fallback_now);

    let payload = root
        .get("payload")
        .and_then(Value::as_object)
        .unwrap_or(root);

    let conversation_id = [
        payload.get("conversation_id"),
        payload.get("conversationId"),
        payload.get("session_id"),
        payload.get("sessionId"),
        payload.get("transcript_path"),
        payload.get("transcriptPath"),
    ]
    .into_iter()
    .flatten()
    .filter_map(Value::as_str)
    .find_map(extract_uuid_from_str)
    .or_else(|| {
        std::env::var("ANTIGRAVITY_CONVERSATION_ID")
            .ok()
            .and_then(|v| extract_uuid_from_str(&v))
    });

    let cycle_mode = payload
        .get("cycle_mode")
        .or_else(|| payload.get("mode"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();

    let model_effort = payload
        .get("model")
        .and_then(Value::as_object)
        .and_then(|m| m.get("effort"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();

    let vim_mode = payload
        .get("vim")
        .and_then(Value::as_object)
        .and_then(|v| v.get("mode"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();

    let waiting_for_approval = payload
        .get("waiting_for_approval")
        .or_else(|| payload.get("awaiting_approval"))
        .or_else(|| payload.get("has_pending_approval"))
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let active_subagents = payload
        .get("subagents")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter(|s| {
                    let st = s
                        .as_object()
                        .and_then(|o| o.get("state").or_else(|| o.get("status")))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_ascii_uppercase();
                    !st.contains("DONE") && !st.contains("KILLED") && !st.contains("COMPLETED")
                })
                .count()
        })
        .unwrap_or(0);

    let plan_tier = payload
        .get("plan_tier")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let agent_state = payload
        .get("agent_state")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();

    let model_display = match payload.get("model") {
        Some(Value::Object(m)) => m
            .get("display_name")
            .or_else(|| m.get("id"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string(),
        Some(Value::String(s)) => s.trim().to_string(),
        _ => String::new(),
    };

    let ctx_obj = payload.get("context_window").and_then(Value::as_object);
    let context_used_pct = ctx_obj
        .and_then(|c| c.get("used_percentage"))
        .and_then(Value::as_f64);
    let context_window_size = ctx_obj
        .and_then(|c| c.get("context_window_size"))
        .and_then(Value::as_u64);
    let official_cost_usd = payload
        .get("cost")
        .and_then(Value::as_object)
        .and_then(|c| c.get("total_usd"))
        .and_then(Value::as_f64);

    let mut buckets = Vec::new();
    if let Some(q_val) = payload.get("quota") {
        if let Some(q_map) = q_val.as_object() {
            // Handle both official map format `{ "gemini-weekly": { ... } }` and `{ "pools": [...] }`.
            if let Some(arr) = q_map.get("pools").and_then(Value::as_array) {
                for item in arr {
                    if let Some(obj) = item.as_object() {
                        let prov = obj
                            .get("provider")
                            .and_then(Value::as_str)
                            .unwrap_or("quota");
                        let win = obj.get("window").and_then(Value::as_str).unwrap_or("");
                        let id = if win.is_empty() {
                            prov.to_string()
                        } else {
                            format!("{prov}-{win}")
                        };
                        if let Some(b) = parse_bucket_obj(&id, obj) {
                            buckets.push(b);
                        }
                    }
                }
            } else {
                for (id, v) in q_map {
                    if let Some(obj) = v.as_object() {
                        if let Some(b) = parse_bucket_obj(id, obj) {
                            buckets.push(b);
                        }
                    }
                }
            }
        }
    }

    buckets.sort_by(|a, b| {
        a.disabled
            .cmp(&b.disabled)
            .then_with(|| {
                a.remaining_fraction
                    .unwrap_or(2.0)
                    .partial_cmp(&b.remaining_fraction.unwrap_or(2.0))
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| a.id.cmp(&b.id))
    });

    Some((
        StatuslineSnapshot {
            captured_at_utc,
            plan_tier,
            model_display,
            agent_state,
            context_used_pct,
            context_window_size,
            official_cost_usd,
            buckets,
        },
        StatuslineStdinMeta {
            terminal_width,
            conversation_id,
            cycle_mode,
            model_effort,
            vim_mode,
            waiting_for_approval,
            active_subagents,
        },
    ))
}

fn parse_bucket_obj(id: &str, obj: &Map<String, Value>) -> Option<QuotaBucket> {
    let remaining_fraction = obj
        .get("remaining_fraction")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite());
    let remaining_amount = obj
        .get("remaining_amount")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite());
    let reset_time_utc = obj
        .get("reset_time")
        .and_then(Value::as_str)
        .and_then(|s| DateTime::parse_from_rfc3339(s.trim()).ok())
        .map(|d| d.with_timezone(&Utc));
    let reset_in_seconds = obj.get("reset_in_seconds").and_then(Value::as_i64);
    let disabled = obj
        .get("disabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let observed_at_utc = obj
        .get("observed_at")
        .and_then(Value::as_str)
        .and_then(|s| DateTime::parse_from_rfc3339(s.trim()).ok())
        .map(|d| d.with_timezone(&Utc));
    let anchor_day_key = obj
        .get("anchor_day_key")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| s.len() == 10 && s.as_bytes()[4] == b'-' && s.as_bytes()[7] == b'-')
        .map(str::to_string);
    let anchor_day_units = obj
        .get("anchor_day_units")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && *v >= 0.0);
    let pct_per_usd = obj
        .get("pct_per_usd")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && (MIN_CALIB_PCT_PER_USD..=MAX_CALIB_PCT_PER_USD).contains(v));
    let calib_samples = obj
        .get("calib_samples")
        .and_then(Value::as_u64)
        .map(|n| n.min(u32::MAX as u64) as u32)
        .unwrap_or(0);
    let calib_ref_fraction = obj
        .get("calib_ref_fraction")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && (0.0..=1.0).contains(v));
    let calib_ref_day_key = obj
        .get("calib_ref_day_key")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| s.len() == 10 && s.as_bytes()[4] == b'-' && s.as_bytes()[7] == b'-')
        .map(str::to_string);
    let calib_ref_day_units = obj
        .get("calib_ref_day_units")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && *v >= 0.0);
    let raw_rebound_since = obj
        .get("rebound_since")
        .and_then(Value::as_str)
        .and_then(|s| DateTime::parse_from_rfc3339(s.trim()).ok())
        .map(|d| d.with_timezone(&Utc));
    let raw_rebound_count = obj
        .get("rebound_count")
        .and_then(Value::as_u64)
        .map(|n| n.min(u8::MAX as u64) as u8)
        .unwrap_or(0);
    let (rebound_since_utc, rebound_count) = match (raw_rebound_since, raw_rebound_count) {
        (Some(ts), c) if c > 0 => (Some(ts), c),
        _ => (None, 0),
    };

    if remaining_fraction.is_none() && remaining_amount.is_none() && !disabled {
        return None;
    }

    let mut b = QuotaBucket {
        id: id.to_string(),
        label: friendly_bucket_label(id),
        remaining_fraction: remaining_fraction.map(|f| f.clamp(0.0, 1.0)),
        remaining_amount,
        reset_time_utc,
        reset_in_seconds,
        window_seconds: None,
        disabled,
        observed_at_utc,
        anchor_day_key,
        anchor_day_units,
        pct_per_usd,
        calib_samples,
        calib_ref_fraction,
        calib_ref_day_key,
        calib_ref_day_units,
        projected_remaining_fraction: None,
        delta_units_since_anchor: 0.0,
        rebound_since_utc,
        rebound_count,
    };
    if b.is_long_window_hint()
        && b.pct_per_usd
            .is_some_and(|r| r > MAX_LONG_WINDOW_PCT_PER_USD)
    {
        b.pct_per_usd = None;
        b.calib_samples = 0;
    }
    Some(b)
}

/// Serializes a sanitized statusline bridge state (stripping PII like `email`, `cwd`, `workspace`,
/// and `conversation_title` so the cached file stays privacy-safe).
/// Streams directly without building a `serde_json::Value` DOM and uses atomic rename without
/// `FlushFileBuffers` (`sync = false`) so `agy-statusline.exe` stays sub-millisecond on writes.
pub fn save_statusline_state(path: &Path, snap: &StatuslineSnapshot) -> Result<(), String> {
    use serde::ser::{Serialize, SerializeMap, Serializer};

    struct BucketSer<'a>(&'a QuotaBucket);
    impl<'a> Serialize for BucketSer<'a> {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            let b = self.0;
            let mut map = serializer.serialize_map(None)?;
            if let Some(rf) = b.remaining_fraction {
                let rounded = (rf * 10000.0).round() / 10000.0;
                map.serialize_entry("remaining_fraction", &rounded)?;
            }
            if let Some(ra) = b.remaining_amount {
                map.serialize_entry("remaining_amount", &ra)?;
            }
            if let Some(rt) = b.reset_time_utc {
                map.serialize_entry("reset_time", &rt.to_rfc3339())?;
            }
            if let Some(rs) = b.reset_in_seconds {
                map.serialize_entry("reset_in_seconds", &rs)?;
            }
            if b.disabled {
                map.serialize_entry("disabled", &true)?;
            }
            if let Some(obs) = b.observed_at_utc {
                map.serialize_entry("observed_at", &obs.to_rfc3339())?;
            }
            if let (Some(day), Some(units)) = (b.anchor_day_key.as_deref(), b.anchor_day_units) {
                if !day.is_empty() && units.is_finite() && units >= 0.0 {
                    let rounded = (units * 10000.0).round() / 10000.0;
                    map.serialize_entry("anchor_day_key", day)?;
                    map.serialize_entry("anchor_day_units", &rounded)?;
                }
            }
            if let Some(rate) = b.pct_per_usd {
                let max_rate = if b.is_long_window_hint() {
                    MAX_LONG_WINDOW_PCT_PER_USD
                } else {
                    MAX_CALIB_PCT_PER_USD
                };
                if rate.is_finite() && (MIN_CALIB_PCT_PER_USD..=max_rate).contains(&rate) {
                    let rounded = (rate * 10000.0).round() / 10000.0;
                    map.serialize_entry("pct_per_usd", &rounded)?;
                    if b.calib_samples > 0 {
                        map.serialize_entry("calib_samples", &b.calib_samples)?;
                    }
                }
            }
            if let (Some(rf), Some(day), Some(units)) = (
                b.calib_ref_fraction,
                b.calib_ref_day_key.as_deref(),
                b.calib_ref_day_units,
            ) {
                if rf.is_finite()
                    && (0.0..=1.0).contains(&rf)
                    && !day.is_empty()
                    && units.is_finite()
                    && units >= 0.0
                {
                    let rf_rounded = (rf * 10000.0).round() / 10000.0;
                    let u_rounded = (units * 10000.0).round() / 10000.0;
                    map.serialize_entry("calib_ref_fraction", &rf_rounded)?;
                    map.serialize_entry("calib_ref_day_key", day)?;
                    map.serialize_entry("calib_ref_day_units", &u_rounded)?;
                }
            }
            if let Some(rs) = b.rebound_since_utc {
                if b.rebound_count > 0 {
                    map.serialize_entry("rebound_since", &rs.to_rfc3339())?;
                    map.serialize_entry("rebound_count", &b.rebound_count)?;
                }
            }
            map.end()
        }
    }

    struct QuotaMapSer<'a>(&'a [QuotaBucket]);
    impl<'a> Serialize for QuotaMapSer<'a> {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            let mut map = serializer.serialize_map(Some(self.0.len()))?;
            for b in self.0 {
                map.serialize_entry(&b.id, &BucketSer(b))?;
            }
            map.end()
        }
    }

    struct ModelSer<'a>(&'a str);
    impl<'a> Serialize for ModelSer<'a> {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            let mut map = serializer.serialize_map(Some(1))?;
            map.serialize_entry("display_name", self.0)?;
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
                map.serialize_entry("used_percentage", &pct)?;
            }
            if let Some(sz) = self.context_window_size {
                map.serialize_entry("context_window_size", &sz)?;
            }
            map.end()
        }
    }

    struct CostSer(f64);
    impl Serialize for CostSer {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            let mut map = serializer.serialize_map(Some(1))?;
            map.serialize_entry("total_usd", &self.0)?;
            map.end()
        }
    }

    struct PayloadSer<'a>(&'a StatuslineSnapshot);
    impl<'a> Serialize for PayloadSer<'a> {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            let s = self.0;
            let mut map = serializer.serialize_map(None)?;
            if !s.plan_tier.is_empty() {
                map.serialize_entry("plan_tier", &s.plan_tier)?;
            }
            if !s.model_display.is_empty() {
                map.serialize_entry("model", &ModelSer(&s.model_display))?;
            }
            if !s.agent_state.is_empty() {
                map.serialize_entry("agent_state", &s.agent_state)?;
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
            if let Some(usd) = s.official_cost_usd {
                map.serialize_entry("cost", &CostSer(usd))?;
            }
            map.serialize_entry("quota", &QuotaMapSer(&s.buckets))?;
            map.end()
        }
    }

    struct RootSer<'a> {
        captured_at: String,
        snap: &'a StatuslineSnapshot,
    }
    impl<'a> Serialize for RootSer<'a> {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            let mut map = serializer.serialize_map(Some(3))?;
            map.serialize_entry("schema_version", &1u8)?;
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

/// Loads an existing saved `statusline_state.json` snapshot (read-only, bounded size).
pub fn load_statusline_state(path: &Path) -> Option<StatuslineSnapshot> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > 256 * 1024 {
        return None;
    }
    let text = fs::read_to_string(path).ok()?;
    parse_statusline_payload(&text, Utc::now())
}

pub struct StatuslineReader {
    path: Option<PathBuf>,
    sig: Option<FileSig>,
    cached: Option<StatuslineSnapshot>,
}

/// Alias highlighting `StatuslineReader`'s role as the Antigravity [`QuotaProvider`].
pub type AntigravityQuotaProvider = StatuslineReader;

impl StatuslineReader {
    pub fn new(path: Option<PathBuf>) -> Self {
        let mut r = Self {
            path,
            sig: None,
            cached: None,
        };
        r.refresh();
        r
    }

    pub fn default_path() -> Option<PathBuf> {
        default_companion_path("statusline_state.json")
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub fn snapshot(&self) -> Option<&StatuslineSnapshot> {
        self.cached.as_ref()
    }

    /// Hot-reloads `statusline_state.json` if mtime/size changed. Returns `true` on change.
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
            Some(_) => {
                if let Ok(mut f) = File::open(path) {
                    let mut text = String::new();
                    if f.read_to_string(&mut text).is_ok() {
                        self.cached = parse_statusline_payload(&text, Utc::now());
                        return true;
                    }
                }
                false
            }
        }
    }
}

impl QuotaProvider for StatuslineReader {
    fn kind(&self) -> QuotaProviderKind {
        QuotaProviderKind::Antigravity
    }

    fn refresh(&mut self) -> bool {
        StatuslineReader::refresh(self)
    }

    fn snapshot(&self, _now_utc: DateTime<Utc>) -> Option<ProviderQuotaSnapshot> {
        self.cached
            .as_ref()
            .filter(|s| !s.buckets.is_empty())
            .map(StatuslineSnapshot::to_provider_snapshot)
    }
}
