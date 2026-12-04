//! Official `/statusline` quota bridge reader, opt-in CLI installer, and local budget threshold evaluation.
//!
//! Safety guarantee:
//!   - Routine scanning is strictly read-only on all agent data under `~/.gemini`.
//!   - Companion state (`statusline_state.json`, `statusline_config.json`, `budget.json`)
//!     is stored ONLY inside the application's own directory.
//!   - `~/.gemini/antigravity-cli/settings.json` is NEVER touched silently; only explicit
//!     user-confirmed GUI clicks or explicit `--install` / `--uninstall` commands edit the
//!     `statusLine` key after backing up the file and guarding third-party entries.

use chrono::{DateTime, Utc};
use serde_json::{json, Map, Value};
use std::fs::{self, File};
use std::io::{BufWriter, Read, Write};
use std::path::{Path, PathBuf};

const STATUSLINE_STALE_SECS: i64 = 600; // 10 minutes before official statusline snapshot is marked cached/stale
const MIN_CALIB_PCT_PER_USD: f64 = 0.005;
const MAX_CALIB_PCT_PER_USD: f64 = 80.0;
const MAX_LONG_WINDOW_PCT_PER_USD: f64 = 20.0;
const SHORT_WINDOW_MIN_CALIB_DROP_PCT: f64 = 0.4;
const SHORT_WINDOW_MIN_CALIB_DELTA_UNITS: f64 = 0.50;
const LONG_WINDOW_MIN_CALIB_DROP_PCT: f64 = 1.0;
const LONG_WINDOW_MIN_CALIB_DELTA_UNITS: f64 = 5.0;
const LONG_WINDOW_MIN_PROJ_SAMPLES: u32 = 2;
const WINDOW_RATE_CAP_HEADROOM: f64 = 1.6;
const PROJECTION_DISPLAY_THRESHOLD_PCT: f64 = 0.8; // Show ~projection once estimated drop >= 0.8%
const LAG_UNSCALED_UNITS_THRESHOLD: f64 = 0.5; // $0.50 canonical burn without official change signals lag

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileSig {
    pub(crate) mtime_secs: u64,
    pub(crate) mtime_nanos: u32,
    pub(crate) len: u64,
}

pub(crate) fn regular_file_sig(path: &Path) -> Option<FileSig> {
    let s = crate::sources::stat_regular_file_fast(path)?;
    Some(FileSig {
        mtime_secs: s.mtime_secs,
        mtime_nanos: s.mtime_nanos,
        len: s.len,
    })
}

pub fn default_companion_path(filename: &str) -> Option<PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|dir| dir.join(filename)))
}

#[cfg(windows)]
fn atomic_replace_file(tmp: &Path, dst: &Path) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::{MoveFileExW, MOVEFILE_REPLACE_EXISTING};

    let tmp_w: Vec<u16> = tmp.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    let dst_w: Vec<u16> = dst.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    let ok = unsafe {
        MoveFileExW(
            PCWSTR(tmp_w.as_ptr()),
            PCWSTR(dst_w.as_ptr()),
            MOVEFILE_REPLACE_EXISTING,
        )
    };
    if ok.is_ok() {
        return Ok(());
    }
    // Fallback only if cross-volume or transient lock blocks MoveFileExW.
    fs::copy(tmp, dst).map_err(|e| {
        let _ = fs::remove_file(tmp);
        format!("覆盖保存失败: {e}")
    })?;
    let _ = fs::remove_file(tmp);
    Ok(())
}

#[cfg(not(windows))]
fn atomic_replace_file(tmp: &Path, dst: &Path) -> Result<(), String> {
    if fs::rename(tmp, dst).is_err() {
        fs::copy(tmp, dst).map_err(|e| {
            let _ = fs::remove_file(tmp);
            format!("覆盖保存失败: {e}")
        })?;
        let _ = fs::remove_file(tmp);
    }
    Ok(())
}

/// Streams content into a temp file and atomically replaces `path` (never touches agent dirs).
pub fn atomic_write_file_with<F>(path: &Path, sync: bool, write_fn: F) -> Result<(), String>
where
    F: FnOnce(&mut BufWriter<File>) -> Result<(), String>,
{
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            return Err(format!("拒绝写入符号链接: {}", path.display()));
        }
    }
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|e| format!("无法创建目录: {e}"))?;
        }
    }
    let tmp = path.with_extension(format!("json.tmp.{}", std::process::id()));
    {
        let f = File::create(&tmp).map_err(|e| format!("无法创建临时文件: {e}"))?;
        let mut bw = BufWriter::with_capacity(64 * 1024, f);
        if let Err(err) = write_fn(&mut bw) {
            drop(bw);
            let _ = fs::remove_file(&tmp);
            return Err(err);
        }
        bw.flush().map_err(|e| {
            let _ = fs::remove_file(&tmp);
            format!("写入失败: {e}")
        })?;
        if sync {
            if let Ok(inner) = bw.into_inner() {
                let _ = inner.sync_all();
            }
        }
    }
    atomic_replace_file(&tmp, path)
}

/// Atomic file write in the application's own directory (never touches `~/.gemini`).
pub fn atomic_write_json(path: &Path, text: &str) -> Result<(), String> {
    atomic_write_file_with(path, true, |w| {
        w.write_all(text.as_bytes())
            .map_err(|e| format!("写入失败: {e}"))
    })
}

pub fn fmt_countdown(secs: i64) -> String {
    let s = secs.max(0);
    if s >= 86_400 {
        let d = s / 86_400;
        let h = (s % 86_400) / 3600;
        format!("{}d{}h", d, h)
    } else if s >= 3600 {
        let h = s / 3600;
        let m = (s % 3600) / 60;
        format!("{}h{:02}m", h, m)
    } else if s >= 60 {
        let m = s / 60;
        format!("{}m", m)
    } else {
        format!("{}s", s)
    }
}

// ---------- Official `/statusline` Bridge State ----------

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
        let mut best = self.window_burn(bucket_id).filter(|v| v.is_finite() && *v > 0.0);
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
}

impl QuotaBucket {
    pub fn family(&self) -> QuotaFamily {
        QuotaFamily::from_bucket_id(&self.id)
    }

    /// Concise statusline/pill tag such as `G5h`, `G7d`, `3p7d`, `C5h`, `A5h`.
    pub fn compact_tag(&self) -> String {
        let low = self.id.to_ascii_lowercase();
        let prov = if low.contains("argon") {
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

    pub fn live_remaining_secs(&self, captured_at: DateTime<Utc>, now_utc: DateTime<Utc>) -> Option<i64> {
        if let Some(rt) = self.reset_time_utc {
            return Some((rt - now_utc).num_seconds().max(0));
        }
        self.reset_in_seconds.map(|r| {
            let age = (now_utc - captured_at).num_seconds().max(0);
            (r - age).max(0)
        })
    }

    pub fn inferred_window_secs(&self, live_rem: Option<i64>) -> i64 {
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
        if low.contains("week") || low.contains("7d") || low.contains("7-day") || low.contains("month") || low.contains("30d") {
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
    fn priority_remaining_pct(&self) -> f64 {
        let eff = self.effective_remaining_pct().unwrap_or(100.0);
        if self.is_projected() && self.is_long_window_hint() {
            let off = self.remaining_pct().unwrap_or(eff);
            (eff + 2.0).min(off)
        } else {
            eff
        }
    }

    /// Time elapsed fraction in `[0, 100]` for pace comparison against `used_pct()`.
    pub fn time_elapsed_pct(&self, captured_at: DateTime<Utc>, now_utc: DateTime<Utc>) -> Option<f64> {
        let rem = self.live_remaining_secs(captured_at, now_utc)?;
        let win = self.inferred_window_secs(Some(rem)).max(60);
        let elapsed = (win - rem).clamp(0, win);
        Some((elapsed as f64 / win as f64) * 100.0)
    }

    /// Positive means burning faster than steady pace (`effective_used_pct - time_elapsed_pct`).
    pub fn pace_delta_pct(&self, captured_at: DateTime<Utc>, now_utc: DateTime<Utc>) -> Option<f64> {
        Some(self.effective_used_pct()? - self.time_elapsed_pct(captured_at, now_utc)?)
    }
}

pub fn friendly_bucket_label(id: &str) -> String {
    let low = id.to_ascii_lowercase();
    let provider = if low.contains("argon") {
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
    } else if low.contains("month") {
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

    pub fn effective_observed_age_secs(&self, active_model_hint: Option<&str>, now_utc: DateTime<Utc>) -> i64 {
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
            let obs_age = (now_utc - primary.effective_observed_at(self.captured_at_utc)).num_seconds();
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
    pub fn prioritized_active_buckets(&self, active_model_hint: Option<&str>) -> Vec<&QuotaBucket> {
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
                .then_with(|| a.priority_remaining_pct().total_cmp(&b.priority_remaining_pct()))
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
        let short_rate_for_family = |buckets: &[QuotaBucket], fam: QuotaFamily, cap_at: DateTime<Utc>| -> Option<f64> {
            if fam == QuotaFamily::Other {
                return None;
            }
            buckets
                .iter()
                .filter(|b| {
                    !b.disabled
                        && b.family() == fam
                        && !b.is_long_window_at(cap_at, now_utc)
                })
                .filter_map(|b| b.pct_per_usd.filter(|r| r.is_finite() && *r > 0.0))
                .reduce(f64::min)
        };
        let cap_at = self.captured_at_utc;
        let short_gemini = short_rate_for_family(&self.buckets, QuotaFamily::Gemini, cap_at);
        let short_3p = short_rate_for_family(&self.buckets, QuotaFamily::ThirdParty, cap_at);
        let short_argon = short_rate_for_family(&self.buckets, QuotaFamily::Argon, cap_at);

        for b in &mut self.buckets {
            b.projected_remaining_fraction = None;
            b.delta_units_since_anchor = 0.0;
            if b.disabled {
                continue;
            }
            let Some(official_frac) = b.remaining_fraction else {
                continue;
            };
            if valid_quota_reset_time(b).is_some_and(|rt| rt <= now_utc) {
                continue;
            }
            let fam = b.family();
            if fam == QuotaFamily::Other {
                continue;
            }
            let (Some(day_key), Some(anchor_units)) = (b.anchor_day_key.as_deref(), b.anchor_day_units)
            else {
                continue;
            };
            let Some(cum_units) = query_cum_from_day(day_key, fam) else {
                continue;
            };
            let delta = (cum_units - anchor_units).max(0.0);
            b.delta_units_since_anchor = delta;
            if official_frac <= 0.0005 {
                continue;
            }
            let is_long = b.is_long_window_at(cap_at, now_utc);
            if is_long && b.calib_samples < LONG_WINDOW_MIN_PROJ_SAMPLES {
                continue;
            }
            let max_rate = b.max_calib_rate_at(cap_at, now_utc);
            if let Some(mut rate) = b
                .pct_per_usd
                .filter(|r| r.is_finite() && (MIN_CALIB_PCT_PER_USD..=max_rate).contains(r))
            {
                if is_long {
                    let fam_short = match fam {
                        QuotaFamily::Gemini => short_gemini,
                        QuotaFamily::ThirdParty => short_3p,
                        QuotaFamily::Argon => short_argon,
                        QuotaFamily::Other => None,
                    };
                    if let Some(sr) = fam_short {
                        // Reject clearly poisoned legacy long-window slopes that exceed same-family short window.
                        if rate > sr * 1.05 {
                            continue;
                        }
                        rate = rate.min(sr);
                    }
                }
                let est_drop_pct = delta * rate;
                if est_drop_pct >= PROJECTION_DISPLAY_THRESHOLD_PCT {
                    let proj = (official_frac - est_drop_pct / 100.0).clamp(0.0, official_frac);
                    b.projected_remaining_fraction = Some(proj);
                }
            }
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
pub fn parse_statusline_payload(text: &str, fallback_now: DateTime<Utc>) -> Option<StatuslineSnapshot> {
    parse_statusline_payload_with_meta(text, fallback_now).map(|(snap, _)| snap)
}

/// Parses an official Antigravity CLI `statusLine` JSON payload once, also extracting
/// optional `terminal_width` so `agy-statusline.exe` never parses stdin JSON twice.
pub fn parse_statusline_payload_with_width(
    text: &str,
    fallback_now: DateTime<Utc>,
) -> Option<(StatuslineSnapshot, Option<usize>)> {
    parse_statusline_payload_with_meta(text, fallback_now).map(|(snap, meta)| (snap, meta.terminal_width))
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
                        let prov = obj.get("provider").and_then(Value::as_str).unwrap_or("quota");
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
    let disabled = obj.get("disabled").and_then(Value::as_bool).unwrap_or(false);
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

fn valid_quota_reset_time(b: &QuotaBucket) -> Option<DateTime<Utc>> {
    // Filter out placeholder epoch timestamps (`1970-01-01T00:00:00Z`) emitted for untouched windows.
    b.reset_time_utc.filter(|t| t.timestamp() > 1_577_836_800)
}

fn refine_pct_per_usd(
    prev_rate: Option<f64>,
    prev_samples: u32,
    sample_rate: f64,
    max_rate: f64,
) -> (Option<f64>, u32) {
    if !sample_rate.is_finite() || !(MIN_CALIB_PCT_PER_USD..=max_rate).contains(&sample_rate) {
        return (prev_rate, prev_samples);
    }
    match prev_rate.filter(|r| r.is_finite() && *r > 0.0) {
        None => (Some(sample_rate), prev_samples.saturating_add(1)),
        Some(prev) => {
            let ratio = sample_rate / prev;
            // Asymmetric outlier guard:
            // - Cross-device spend or lagging batch catch-up skews `sample_rate` UPWARD (`ratio > 4.0`),
            //   so reject extreme upward spikes once calibrated.
            // - A much LOWER `sample_rate` (`ratio < 0.2`) comes from real local spend that produced
            //   a small official drop — never hard-reject it (which caused an unbreakable high-slope
            //   deadlock); instead clamp the per-step downward pull to `0.2x` so true rates converge cleanly.
            if prev_samples >= 2 && ratio > 4.0 {
                return (Some(prev), prev_samples);
            }
            let effective_sample = if prev_samples >= 2 && ratio < 0.2 {
                (prev * 0.2).max(MIN_CALIB_PCT_PER_USD)
            } else {
                sample_rate
            };
            let alpha = if prev_samples < 3 { 0.45 } else { 0.25 };
            let blended = (prev * (1.0 - alpha) + effective_sample * alpha)
                .clamp(MIN_CALIB_PCT_PER_USD, max_rate);
            (Some(blended), prev_samples.saturating_add(1))
        }
    }
}

fn apply_window_burn_rate_cap(
    b: &mut QuotaBucket,
    now: DateTime<Utc>,
    burn_ctx: &QuotaBurnContext,
) {
    let Some(rate) = b.pct_per_usd.filter(|r| r.is_finite() && *r > 0.0) else {
        return;
    };
    let Some(rt) = valid_quota_reset_time(b).filter(|t| *t > now) else {
        return;
    };
    let Some(used_pct) = b.used_pct().filter(|u| *u >= 1.0) else {
        return;
    };
    let fam = b.family();
    if fam == QuotaFamily::Other {
        return;
    }
    let rem_secs = (rt - now).num_seconds().max(0);
    let win_secs = b.inferred_window_secs(Some(rem_secs));
    let win_start = rt - chrono::Duration::seconds(win_secs);
    let min_cap_units = if win_secs > 86_400 { 10.0 } else { 2.0 };
    let Some(known_units) = burn_ctx
        .known_in_window_burn(&b.id, fam, win_start)
        .filter(|u| *u >= min_cap_units)
    else {
        return;
    };
    let max_rate = b.max_calib_rate_at(now, now);
    let ceiling = ((used_pct / known_units) * WINDOW_RATE_CAP_HEADROOM)
        .clamp(MIN_CALIB_PCT_PER_USD, max_rate);
    if rate > ceiling {
        b.pct_per_usd = Some(ceiling);
        // Drop stale sample inertia so subsequent real samples converge rapidly.
        b.calib_samples = b.calib_samples.min(1);
    }
}

/// Enforces the physical invariant that within the same provider family (e.g. `Gemini`),
/// a longer quota window (`7d` / `30d`) cannot burn faster per dollar than a shorter window (`5h`).
fn enforce_family_window_rate_hierarchy(buckets: &mut [QuotaBucket], now: DateTime<Utc>) {
    for fam in [QuotaFamily::Gemini, QuotaFamily::ThirdParty, QuotaFamily::Argon] {
        let short_rate = buckets
            .iter()
            .filter(|b| !b.disabled && b.family() == fam && !b.is_long_window_at(now, now))
            .filter_map(|b| b.pct_per_usd.filter(|r| r.is_finite() && *r > 0.0))
            .reduce(f64::min);
        let Some(sr) = short_rate else {
            continue;
        };
        for b in buckets.iter_mut() {
            if b.disabled || b.family() != fam || !b.is_long_window_at(now, now) {
                continue;
            }
            if let Some(lr) = b.pct_per_usd {
                if lr > sr * 1.05 {
                    // Clearly poisoned long-window slope: wipe so it recalibrates cleanly.
                    b.pct_per_usd = None;
                    b.calib_samples = 0;
                } else if lr > sr {
                    b.pct_per_usd = Some(sr);
                }
            }
        }
    }
}

fn try_cold_start_rate(
    b: &QuotaBucket,
    now: DateTime<Utc>,
    burn_ctx: Option<&QuotaBurnContext>,
) -> Option<f64> {
    let ctx = burn_ctx?;
    if valid_quota_reset_time(b).is_none() {
        return None;
    }
    let rem_secs = b.live_remaining_secs(now, now);
    // Only cold-start from short windows (5h / 24h) where local transcripts cover the full window.
    if b.inferred_window_secs(rem_secs) > 86_400 {
        return None;
    }
    let used_pct = b.used_pct()?;
    if used_pct < 3.0 {
        return None;
    }
    let win_units = ctx.window_burn(&b.id)?;
    if !win_units.is_finite() || win_units < 0.5 {
        return None;
    }
    let rate = used_pct / win_units;
    (MIN_CALIB_PCT_PER_USD..=MAX_CALIB_PCT_PER_USD)
        .contains(&rate)
        .then_some(rate)
}

/// Merges account-shared quota buckets from an on-disk `existing` snapshot into `incoming`
/// (anti-rollback across concurrent sessions) while preserving true official observation anchors
/// and online-calibrating each bucket's `pct_per_usd` slope from local Antigravity burn units.
///
/// Session-local fields (`model_display`, `agent_state`, `context_used_pct`, `official_cost_usd`)
/// always come from `incoming`.
pub fn merge_statusline_quota_with_burn(
    incoming: &StatuslineSnapshot,
    existing: Option<&StatuslineSnapshot>,
    burn_ctx: Option<&QuotaBurnContext>,
) -> StatuslineSnapshot {
    let mut merged = incoming.clone();
    let now = incoming.captured_at_utc;

    let plan_compatible = existing.is_some_and(|ex| {
        incoming.plan_tier.is_empty()
            || ex.plan_tier.is_empty()
            || incoming.plan_tier.eq_ignore_ascii_case(&ex.plan_tier)
    });
    let compat_existing = existing.filter(|_| plan_compatible);
    let existing_fresh = compat_existing
        .is_some_and(|ex| (now - ex.captured_at_utc).num_seconds() <= STATUSLINE_STALE_SECS);

    // If the incoming session has not received quota buckets yet (e.g., startup redraw),
    // inherit non-expired buckets from `existing` while keeping `existing.captured_at_utc`.
    if merged.buckets.is_empty() {
        if let Some(ex) = compat_existing.filter(|_| existing_fresh) {
            if !ex.buckets.is_empty() {
                let mut inherited = Vec::with_capacity(ex.buckets.len());
                for eb in &ex.buckets {
                    if let Some(rt) = valid_quota_reset_time(eb) {
                        if rt <= now {
                            continue;
                        }
                    }
                    let mut b = eb.clone();
                    if let Some(rem) = eb.live_remaining_secs(ex.captured_at_utc, now) {
                        b.reset_in_seconds = Some(rem);
                    }
                    inherited.push(b);
                }
                if !inherited.is_empty() {
                    merged.buckets = inherited;
                    merged.captured_at_utc = ex.captured_at_utc;
                }
            }
        }
        return merged;
    }

    for ib in &mut merged.buckets {
        if ib.disabled {
            continue;
        }
        let fam = ib.family();
        let eb_opt = compat_existing.and_then(|ex| {
            ex.buckets
                .iter()
                .find(|b| !b.disabled && b.id.eq_ignore_ascii_case(&ib.id))
                .map(|b| (ex, b))
        });

        let Some(ib_rem) = ib.remaining_fraction else {
            continue;
        };

        let mut handled_with_eb = false;
        if let Some((ex, eb)) = eb_opt {
            // Always carry forward previously learned burn slope across idle gaps & window rollovers
            // within the same plan tier.
            if eb.pct_per_usd.is_some() {
                ib.pct_per_usd = eb.pct_per_usd;
                ib.calib_samples = eb.calib_samples;
            }

            if let Some(eb_rem) = eb.remaining_fraction {
                let ib_reset = valid_quota_reset_time(ib);
                let eb_reset = valid_quota_reset_time(eb);
                let eb_expired = eb_reset.is_some_and(|t| t <= now);

                if !eb_expired {
                    let (same_window, adopt_eb) = match (ib_reset, eb_reset) {
                        (Some(ir), Some(er)) => {
                            let diff_secs = (er - ir).num_seconds();
                            if diff_secs.abs() <= 180 {
                                // Same active non-expired reset window: quota only decreases
                                // monotonically until reset, even if `existing` was saved >10m ago
                                // (prevents waking a dormant terminal from rolling weekly quota back).
                                (true, eb_rem < ib_rem - 0.0005)
                            } else if diff_secs > 180
                                && ir <= now + chrono::Duration::seconds(60)
                            {
                                // `incoming` still holds an expired previous window while `existing`
                                // already rotated into a still-active future window.
                                (false, true)
                            } else {
                                (false, false)
                            }
                        }
                        (None, Some(_er)) => {
                            // `incoming` still shows an untouched idle window (e.g. 1970-01-01 @ 100%)
                            // while another session has already activated a non-expired future window.
                            (false, eb_rem < ib_rem - 0.0005)
                        }
                        (None, None) => {
                            // Legacy/countdown-only payloads without explicit RFC3339 reset timestamps.
                            if (now - ex.captured_at_utc).num_seconds() <= 300 {
                                match (
                                    ib.live_remaining_secs(now, now),
                                    eb.live_remaining_secs(ex.captured_at_utc, now),
                                ) {
                                    (Some(ir_s), Some(er_s))
                                        if er_s > 0 && (er_s - ir_s).abs() <= 180 =>
                                    {
                                        (true, existing_fresh && eb_rem < ib_rem - 0.0005)
                                    }
                                    _ => (false, false),
                                }
                            } else {
                                (false, false)
                            }
                        }
                        (Some(_), None) => (false, false),
                    };

                    if adopt_eb {
                        ib.remaining_fraction = eb.remaining_fraction;
                        ib.remaining_amount = eb.remaining_amount;
                        ib.reset_time_utc = eb.reset_time_utc;
                        ib.reset_in_seconds = eb.live_remaining_secs(ex.captured_at_utc, now);
                        ib.observed_at_utc = eb.observed_at_utc.or(Some(ex.captured_at_utc));
                        ib.anchor_day_key = eb.anchor_day_key.clone();
                        ib.anchor_day_units = eb.anchor_day_units;
                        ib.calib_ref_fraction = eb.calib_ref_fraction;
                        ib.calib_ref_day_key = eb.calib_ref_day_key.clone();
                        ib.calib_ref_day_units = eb.calib_ref_day_units;
                        handled_with_eb = true;
                    } else if same_window && (ib_rem - eb_rem).abs() <= 0.0005 {
                        // Official value did NOT change: keep the lower fraction (suppress sub-0.05%
                        // upward jitter) and keep both live anchor and calibration baseline untouched
                        // so redraws never hide quota staleness or reset local burn projection.
                        ib.remaining_fraction = Some(ib_rem.min(eb_rem));
                        ib.observed_at_utc = eb.observed_at_utc.or(Some(ex.captured_at_utc));
                        ib.anchor_day_key = eb.anchor_day_key.clone();
                        ib.anchor_day_units = eb.anchor_day_units;
                        if ib.anchor_day_key.is_none() {
                            if let Some(ctx) = burn_ctx {
                                if fam != QuotaFamily::Other && !ctx.today_key.is_empty() {
                                    ib.anchor_day_key = Some(ctx.today_key.clone());
                                    ib.anchor_day_units = Some(ctx.today_burn.get(fam));
                                }
                            }
                        }
                        if eb.calib_ref_fraction.is_some()
                            && eb.calib_ref_day_key.is_some()
                            && eb.calib_ref_day_units.is_some()
                        {
                            ib.calib_ref_fraction = eb.calib_ref_fraction;
                            ib.calib_ref_day_key = eb.calib_ref_day_key.clone();
                            ib.calib_ref_day_units = eb.calib_ref_day_units;
                        } else if ib.anchor_day_key.is_some() && ib.anchor_day_units.is_some() {
                            ib.calib_ref_fraction = ib.remaining_fraction;
                            ib.calib_ref_day_key = ib.anchor_day_key.clone();
                            ib.calib_ref_day_units = ib.anchor_day_units;
                        }
                        if ib.pct_per_usd.is_none() {
                            ib.pct_per_usd = try_cold_start_rate(ib, now, burn_ctx);
                        }
                        handled_with_eb = true;
                    } else if same_window && ib_rem < eb_rem - 0.0005 {
                        // Official quota genuinely dropped within the same window:
                        // decouple calibration interval baseline (`calib_ref_*`) from the live
                        // projection anchor (`anchor_day_*`) so sub-threshold batch ticks never
                        // drop accumulated local spend before the server catches up.
                        let is_long_window = ib.is_long_window_at(now, now);
                        let (min_drop_pct, min_delta_units, max_rate) = if is_long_window {
                            (
                                LONG_WINDOW_MIN_CALIB_DROP_PCT,
                                LONG_WINDOW_MIN_CALIB_DELTA_UNITS,
                                MAX_LONG_WINDOW_PCT_PER_USD,
                            )
                        } else {
                            (
                                SHORT_WINDOW_MIN_CALIB_DROP_PCT,
                                SHORT_WINDOW_MIN_CALIB_DELTA_UNITS,
                                MAX_CALIB_PCT_PER_USD,
                            )
                        };
                        let ref_frac = eb.calib_ref_fraction.unwrap_or(eb_rem);
                        let ref_day = eb
                            .calib_ref_day_key
                            .as_deref()
                            .or(eb.anchor_day_key.as_deref());
                        let ref_units = eb.calib_ref_day_units.or(eb.anchor_day_units);
                        let calib_drop_pct = (ref_frac - ib_rem) * 100.0;
                        let mut advance_calib_ref = false;

                        if let (Some(ctx), Some(prev_day), Some(prev_units)) =
                            (burn_ctx, ref_day, ref_units)
                        {
                            if let Some(cum) = ctx.query_since_day(prev_day, fam) {
                                let delta_units = (cum - prev_units).max(0.0);
                                if calib_drop_pct >= min_drop_pct {
                                    if delta_units >= min_delta_units {
                                        let sample_rate = calib_drop_pct / delta_units;
                                        let (new_rate, new_samples) = refine_pct_per_usd(
                                            ib.pct_per_usd,
                                            ib.calib_samples,
                                            sample_rate,
                                            max_rate,
                                        );
                                        ib.pct_per_usd = new_rate;
                                        ib.calib_samples = new_samples;
                                    }
                                    // Either calibrated cleanly or saw a large drop with negligible local spend
                                    // (e.g. cross-device usage): advance baseline so unattributable spend
                                    // does not bleed into the next calibration interval.
                                    advance_calib_ref = true;
                                }
                            } else {
                                // Calibration baseline fell outside the lookback horizon; re-seed cleanly.
                                advance_calib_ref = true;
                            }
                        } else {
                            advance_calib_ref = true;
                        }

                        if ib.pct_per_usd.is_none() {
                            ib.pct_per_usd = try_cold_start_rate(ib, now, burn_ctx);
                        }
                        ib.observed_at_utc = Some(now);
                        if let Some(ctx) = burn_ctx {
                            if fam != QuotaFamily::Other && !ctx.today_key.is_empty() {
                                ib.anchor_day_key = Some(ctx.today_key.clone());
                                ib.anchor_day_units = Some(ctx.today_burn.get(fam));
                            }
                        }
                        if advance_calib_ref {
                            if ib.anchor_day_key.is_some() && ib.anchor_day_units.is_some() {
                                ib.calib_ref_fraction = Some(ib_rem);
                                ib.calib_ref_day_key = ib.anchor_day_key.clone();
                                ib.calib_ref_day_units = ib.anchor_day_units;
                            } else {
                                ib.calib_ref_fraction = None;
                                ib.calib_ref_day_key = None;
                                ib.calib_ref_day_units = None;
                            }
                        } else {
                            ib.calib_ref_fraction = Some(ref_frac);
                            ib.calib_ref_day_key = ref_day.map(str::to_string);
                            ib.calib_ref_day_units = ref_units;
                        }
                        handled_with_eb = true;
                    }
                }
            }
        }

        if !handled_with_eb {
            // First-seen bucket, window rollover, or expired disk state: seed a fresh anchor
            // (preserving any carried-over `pct_per_usd`, or cold-starting from current short window).
            if ib.observed_at_utc.is_none() {
                ib.observed_at_utc = Some(now);
            }
            if let Some(ctx) = burn_ctx {
                if fam != QuotaFamily::Other && !ctx.today_key.is_empty() {
                    ib.anchor_day_key = Some(ctx.today_key.clone());
                    ib.anchor_day_units = Some(ctx.today_burn.get(fam));
                }
            }
            if ib.anchor_day_key.is_some() && ib.anchor_day_units.is_some() {
                ib.calib_ref_fraction = ib.remaining_fraction;
                ib.calib_ref_day_key = ib.anchor_day_key.clone();
                ib.calib_ref_day_units = ib.anchor_day_units;
            }
            if ib.pct_per_usd.is_none() {
                ib.pct_per_usd = try_cold_start_rate(ib, now, burn_ctx);
            }
        }
    }

    // 1) Wipe clearly poisoned long-window slopes (> same-family short window) before window capping
    //    so a corrupted weekly rate starts fresh instead of keeping an artificial ceiling prior.
    enforce_family_window_rate_hierarchy(&mut merged.buckets, now);
    // 2) Bound any remaining over-estimated slopes by actual in-window cumulative burn.
    if let Some(ctx) = burn_ctx {
        for ib in &mut merged.buckets {
            if !ib.disabled {
                apply_window_burn_rate_cap(ib, now, ctx);
            }
        }
    }
    // 3) Re-verify hierarchy in case step 2 lowered a short-window slope below a long-window slope.
    enforce_family_window_rate_hierarchy(&mut merged.buckets, now);

    merged
}

/// Merges account-shared quota buckets from a recent on-disk `existing` snapshot into `incoming`
/// so an idle `agy` session refreshing its status line never rolls back fresher quota consumed by
/// another concurrent session (and immediately reflects that fresher quota in its own bar).
///
/// Session-local fields (`model_display`, `agent_state`, `context_used_pct`, `official_cost_usd`)
/// always come from `incoming`.
pub fn merge_statusline_quota(
    incoming: &StatuslineSnapshot,
    existing: &StatuslineSnapshot,
) -> StatuslineSnapshot {
    merge_statusline_quota_with_burn(incoming, Some(existing), None)
}

pub struct StatuslineReader {
    path: Option<PathBuf>,
    sig: Option<FileSig>,
    cached: Option<StatuslineSnapshot>,
}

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

// ---------- Budget & Alert Thresholds ----------

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BudgetConfig {
    pub daily_usd: f64,          // 0 = disabled
    pub weekly_usd: f64,         // 0 = disabled
    pub warn_pct: f64,           // default 70.0
    pub critical_pct: f64,       // default 90.0
    pub quota_warn_rem_pct: f64, // default 20.0 (alert when official quota remaining <= 20%)
    pub quota_crit_rem_pct: f64, // default 10.0
}

impl Default for BudgetConfig {
    fn default() -> Self {
        Self {
            daily_usd: 0.0,
            weekly_usd: 0.0,
            warn_pct: 70.0,
            critical_pct: 90.0,
            quota_warn_rem_pct: 20.0,
            quota_crit_rem_pct: 10.0,
        }
    }
}

impl BudgetConfig {
    pub fn has_any_usd_budget(&self) -> bool {
        self.daily_usd > 0.0 || self.weekly_usd > 0.0
    }

    pub fn classify_usage_pct(&self, pct: f64) -> AlertSeverity {
        if pct >= self.critical_pct.max(1.0) {
            AlertSeverity::Critical
        } else if pct >= self.warn_pct.max(1.0) {
            AlertSeverity::Warn
        } else {
            AlertSeverity::Normal
        }
    }

    pub fn classify_quota_remaining(&self, rem_pct: f64) -> AlertSeverity {
        if rem_pct <= self.quota_crit_rem_pct {
            AlertSeverity::Critical
        } else if rem_pct <= self.quota_warn_rem_pct {
            AlertSeverity::Warn
        } else {
            AlertSeverity::Normal
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum AlertSeverity {
    Normal = 0,
    Warn = 1,
    Critical = 2,
}

#[derive(Debug, Clone)]
pub struct AlertEvent {
    pub dedup_key: String,
    pub severity: AlertSeverity,
    pub title: String,
    pub message: String,
}

pub fn evaluate_alerts(
    cfg: &BudgetConfig,
    today_key: &str,
    today_usd: f64,
    week_key: &str,
    week_usd: f64,
    statusline: Option<&StatuslineSnapshot>,
    now_utc: DateTime<Utc>,
) -> Vec<AlertEvent> {
    let mut events = Vec::new();

    if cfg.daily_usd > 0.0 {
        let pct = (today_usd / cfg.daily_usd) * 100.0;
        let sev = cfg.classify_usage_pct(pct);
        if sev != AlertSeverity::Normal {
            events.push(AlertEvent {
                dedup_key: format!("day:{}:{:?}", today_key, sev),
                severity: sev,
                title: if sev == AlertSeverity::Critical {
                    "Gauge 今日预算临界".into()
                } else {
                    "Gauge 今日预算预警".into()
                },
                message: format!(
                    "今日估算费用已达 ${:.2} / ${:.2} ({:.0}%)",
                    today_usd, cfg.daily_usd, pct
                ),
            });
        }
    }

    if cfg.weekly_usd > 0.0 {
        let pct = (week_usd / cfg.weekly_usd) * 100.0;
        let sev = cfg.classify_usage_pct(pct);
        if sev != AlertSeverity::Normal {
            events.push(AlertEvent {
                dedup_key: format!("week:{}:{:?}", week_key, sev),
                severity: sev,
                title: if sev == AlertSeverity::Critical {
                    "Gauge 本周预算临界".into()
                } else {
                    "Gauge 本周预算预警".into()
                },
                message: format!(
                    "{} 估算费用已达 ${:.2} / ${:.2} ({:.0}%)",
                    week_key, week_usd, cfg.weekly_usd, pct
                ),
            });
        }
    }

    if let Some(sl) = statusline {
        if sl.provenance(now_utc) != QuotaProvenance::LocalEstimate {
            for b in &sl.buckets {
                if b.disabled {
                    continue;
                }
                let Some(rem_pct) = b.effective_remaining_pct() else { continue };
                let sev = cfg.classify_quota_remaining(rem_pct);
                if sev != AlertSeverity::Normal {
                    let reset_key = b
                        .reset_time_utc
                        .map(|t| t.format("%Y%m%d%H").to_string())
                        .unwrap_or_else(|| today_key.to_string());
                    let rem_t = b
                        .live_remaining_secs(sl.captured_at_utc, now_utc)
                        .map(fmt_countdown)
                        .unwrap_or_else(|| "-".into());
                    let message = if b.is_projected() {
                        let off_pct = b.remaining_pct().unwrap_or(rem_pct);
                        format!(
                            "{} 推演剩 {:.0}%（官方锚点 {:.0}%）· 重置倒计时 {}",
                            b.label, rem_pct, off_pct, rem_t
                        )
                    } else {
                        format!(
                            "{} 剩余 {:.0}% · 重置倒计时 {}",
                            b.label, rem_pct, rem_t
                        )
                    };
                    events.push(AlertEvent {
                        dedup_key: format!("quota:{}:{}:{:?}", b.id, reset_key, sev),
                        severity: sev,
                        title: if sev == AlertSeverity::Critical {
                            format!("AGY {} 额度即将耗尽", b.label)
                        } else {
                            format!("AGY {} 额度偏低", b.label)
                        },
                        message,
                    });
                }
            }
        }
    }

    events
}

pub struct BudgetStore {
    path: Option<PathBuf>,
    sig: Option<FileSig>,
    config: BudgetConfig,
}

impl BudgetStore {
    pub fn new(path: Option<PathBuf>) -> Self {
        let mut s = Self {
            path,
            sig: None,
            config: BudgetConfig::default(),
        };
        s.refresh();
        s
    }

    pub fn default_path() -> Option<PathBuf> {
        default_companion_path("budget.json")
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub fn config(&self) -> BudgetConfig {
        self.config
    }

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
                let changed = self.config != BudgetConfig::default();
                self.config = BudgetConfig::default();
                changed
            }
            Some(_) => {
                if let Ok(mut f) = File::open(path) {
                    let mut text = String::new();
                    if f.read_to_string(&mut text).is_ok() {
                        if let Some(parsed) = parse_budget_json(&text) {
                            let changed = self.config != parsed;
                            self.config = parsed;
                            return changed;
                        }
                    }
                }
                false
            }
        }
    }

    pub fn save(&mut self, cfg: BudgetConfig) -> Result<(), String> {
        let path = self
            .path
            .clone()
            .ok_or_else(|| "未配置 budget.json 路径".to_string())?;
        let warn_pct = cfg.warn_pct.clamp(1.0, 500.0);
        let critical_pct = cfg.critical_pct.clamp(warn_pct, 500.0);
        let quota_warn_rem_pct = cfg.quota_warn_rem_pct.clamp(1.0, 95.0);
        let quota_crit_rem_pct = cfg.quota_crit_rem_pct.clamp(0.0, quota_warn_rem_pct);
        let saved_cfg = BudgetConfig {
            daily_usd: (cfg.daily_usd.max(0.0) * 100.0).round() / 100.0,
            weekly_usd: (cfg.weekly_usd.max(0.0) * 100.0).round() / 100.0,
            warn_pct,
            critical_pct,
            quota_warn_rem_pct,
            quota_crit_rem_pct,
        };
        let val = json!({
            "daily_usd": saved_cfg.daily_usd,
            "weekly_usd": saved_cfg.weekly_usd,
            "warn_pct": saved_cfg.warn_pct,
            "critical_pct": saved_cfg.critical_pct,
            "quota_warn_rem_pct": saved_cfg.quota_warn_rem_pct,
            "quota_crit_rem_pct": saved_cfg.quota_crit_rem_pct,
        });
        let text = serde_json::to_string_pretty(&val).map_err(|e| format!("序列化失败: {e}"))?;
        atomic_write_json(&path, &format!("{text}\n"))?;
        self.config = saved_cfg;
        self.sig = regular_file_sig(&path);
        Ok(())
    }
}

pub fn parse_budget_json(text: &str) -> Option<BudgetConfig> {
    let val: Value = serde_json::from_str(text).ok()?;
    let obj = val.as_object()?;
    let mut cfg = BudgetConfig::default();
    let get_nonneg = |k: &str| {
        obj.get(k)
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && *v >= 0.0)
    };
    if let Some(v) = get_nonneg("daily_usd") {
        cfg.daily_usd = v;
    }
    if let Some(v) = get_nonneg("weekly_usd") {
        cfg.weekly_usd = v;
    }
    if let Some(v) = get_nonneg("warn_pct") {
        cfg.warn_pct = v.clamp(1.0, 500.0);
    }
    if let Some(v) = get_nonneg("critical_pct") {
        cfg.critical_pct = v.clamp(cfg.warn_pct, 500.0);
    }
    if let Some(v) = get_nonneg("quota_warn_rem_pct") {
        cfg.quota_warn_rem_pct = v.clamp(1.0, 95.0);
    }
    if let Some(v) = get_nonneg("quota_crit_rem_pct") {
        cfg.quota_crit_rem_pct = v.clamp(0.0, cfg.quota_warn_rem_pct);
    }
    Some(cfg)
}

// ---------- `/statusline` Display Config (App-Local) & Opt-In CLI Bridge Manager ----------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StatuslineStyle {
    #[default]
    Pill,
    Bar,
    Compact,
}

impl StatuslineStyle {
    pub const ALL: [StatuslineStyle; 3] = [
        StatuslineStyle::Pill,
        StatuslineStyle::Bar,
        StatuslineStyle::Compact,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pill => "pill",
            Self::Bar => "bar",
            Self::Compact => "compact",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "pill" | "badge" => Some(Self::Pill),
            "bar" | "progress" | "braille" => Some(Self::Bar),
            "compact" | "plain" | "text" => Some(Self::Compact),
            _ => None,
        }
    }

    pub fn label_cn(self) -> &'static str {
        match self {
            Self::Pill => "胶囊",
            Self::Bar => "进度条",
            Self::Compact => "极简",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatuslineConfig {
    pub style: StatuslineStyle,
    pub show_tps: bool,
    pub show_cache_hit: bool,
    pub show_today: bool,
    pub use_color: bool,
}

impl Default for StatuslineConfig {
    fn default() -> Self {
        Self {
            style: StatuslineStyle::Pill,
            show_tps: true,
            show_cache_hit: true,
            show_today: true,
            use_color: true,
        }
    }
}

pub fn default_statusline_config_path() -> Option<PathBuf> {
    default_companion_path("statusline_config.json")
}

pub fn load_statusline_config(path: &Path) -> StatuslineConfig {
    let mut cfg = StatuslineConfig::default();
    let Ok(mut f) = File::open(path) else {
        return cfg;
    };
    let mut text = String::new();
    if f.read_to_string(&mut text).is_err() {
        return cfg;
    }
    let trimmed = text.trim_start_matches('\u{feff}').trim();
    let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(trimmed) else {
        return cfg;
    };
    if let Some(st) = obj
        .get("style")
        .and_then(Value::as_str)
        .and_then(StatuslineStyle::parse)
    {
        cfg.style = st;
    }
    if let Some(v) = obj.get("show_tps").and_then(Value::as_bool) {
        cfg.show_tps = v;
    }
    if let Some(v) = obj.get("show_cache_hit").and_then(Value::as_bool) {
        cfg.show_cache_hit = v;
    }
    if let Some(v) = obj.get("show_today").and_then(Value::as_bool) {
        cfg.show_today = v;
    }
    if let Some(v) = obj.get("use_color").and_then(Value::as_bool) {
        cfg.use_color = v;
    }
    cfg
}

pub fn save_statusline_config(path: &Path, cfg: &StatuslineConfig) -> Result<(), String> {
    let val = json!({
        "style": cfg.style.as_str(),
        "show_tps": cfg.show_tps,
        "show_cache_hit": cfg.show_cache_hit,
        "show_today": cfg.show_today,
        "use_color": cfg.use_color,
    });
    let text = serde_json::to_string_pretty(&val).map_err(|e| format!("序列化失败: {e}"))?;
    atomic_write_json(path, &format!("{text}\n"))
}

pub fn default_agy_cli_settings_path() -> Option<PathBuf> {
    let gemini_base = std::env::var_os("ANTIGRAVITY_GEMINI_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("USERPROFILE")
                .or_else(|| std::env::var_os("HOME"))
                .filter(|v| !v.is_empty())
                .map(|h| PathBuf::from(h).join(".gemini"))
        })?;
    Some(gemini_base.join("antigravity-cli").join("settings.json"))
}

pub fn resolve_agy_statusline_exe_path() -> PathBuf {
    if let Ok(cur) = std::env::current_exe() {
        let is_sl = cur
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case("agy-statusline.exe"));
        if is_sl {
            return cur;
        }
        if let Some(dir) = cur.parent() {
            return dir.join("agy-statusline.exe");
        }
    }
    PathBuf::from("agy-statusline.exe")
}

#[cfg(windows)]
fn windows_short_path(path: &Path) -> Option<String> {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::GetShortPathNameW;

    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    let needed = unsafe { GetShortPathNameW(PCWSTR(wide.as_ptr()), None) };
    if needed == 0 {
        return None;
    }
    let mut buf = vec![0u16; needed as usize + 1];
    let written = unsafe { GetShortPathNameW(PCWSTR(wide.as_ptr()), Some(&mut buf)) };
    if written == 0 || (written as usize) >= buf.len() {
        return None;
    }
    let s = String::from_utf16_lossy(&buf[..written as usize]);
    if s.is_empty() { None } else { Some(s) }
}

#[cfg(windows)]
fn exe_matches_first_on_path(exe_path: &Path) -> bool {
    let Some(file_name) = exe_path.file_name() else {
        return false;
    };
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    let target = normalize_cmd_path_for_compare(&exe_path.display().to_string());
    for dir in std::env::split_paths(&path_var) {
        let cand = dir.join(file_name);
        if cand.is_file() {
            let cand_norm = normalize_cmd_path_for_compare(&cand.display().to_string());
            return cand_norm == target;
        }
    }
    false
}

/// Formats `statusLine.command` safely for `agy` CLI execution.
///
/// On Windows, `agy` invokes the command via Go's `exec.Command("cmd", "/c", command)`, whose
/// `syscall.EscapeArg` escapes every `"` into a literal `\"` that `cmd.exe` does NOT unquote,
/// causing `\"C:\...\agy-statusline.exe\"` to fail with "is not recognized". Therefore Windows
/// commands MUST contain zero double quotes (using the unquoted path, 8.3 short path, or bare
/// executable name when resolved via `PATH`).
pub fn format_statusline_command_value(exe_path: &Path) -> String {
    let raw_full = exe_path.display().to_string();
    let clean = raw_full.strip_prefix(r"\\?\").unwrap_or(&raw_full).to_string();
    #[cfg(windows)]
    {
        if !clean.chars().any(char::is_whitespace) && !clean.contains('"') {
            return clean;
        }
        if let Some(short) = windows_short_path(exe_path) {
            let short_clean = short.strip_prefix(r"\\?\").unwrap_or(&short).to_string();
            if !short_clean.chars().any(char::is_whitespace) && !short_clean.contains('"') {
                return short_clean;
            }
        }
        if exe_matches_first_on_path(exe_path) {
            if let Some(name) = exe_path.file_name().and_then(|n| n.to_str()) {
                if !name.chars().any(char::is_whitespace) {
                    return name.to_string();
                }
            }
        }
        clean
    }
    #[cfg(not(windows))]
    {
        if clean.chars().any(char::is_whitespace) {
            format!("\"{}\"", clean.replace('"', "\\\""))
        } else {
            clean
        }
    }
}

pub fn format_tui_statusline_command(exe_path: &Path) -> String {
    format!("/statusline {}", format_statusline_command_value(exe_path))
}

pub fn format_statusline_settings_snippet(exe_path: &Path) -> String {
    let cmd = format_statusline_command_value(exe_path);
    let val = json!({
        "statusLine": {
            "type": "command",
            "command": cmd,
            "padding": 0,
            "stack_with_default": false
        }
    });
    serde_json::to_string_pretty(&val).unwrap_or_else(|_| {
        format!(
            "{{\n  \"statusLine\": {{\n    \"type\": \"command\",\n    \"command\": \"{}\",\n    \"padding\": 0,\n    \"stack_with_default\": false\n  }}\n}}",
            cmd.replace('\\', "\\\\")
        )
    })
}

fn normalize_cmd_path_for_compare(raw: &str) -> String {
    let trimmed = raw.trim();
    let token = if let Some(rest) = trimmed.strip_prefix('"') {
        rest.split('"').next().unwrap_or(rest)
    } else if let Some(rest) = trimmed.strip_prefix('\'') {
        rest.split('\'').next().unwrap_or(rest)
    } else {
        trimmed.split_whitespace().next().unwrap_or(trimmed)
    };
    let clean = token
        .trim()
        .trim_start_matches(r"\\?\")
        .replace('/', "\\");
    clean.to_ascii_lowercase()
}

pub fn is_gauge_managed_statusline_cmd(cmd: &str) -> bool {
    let norm = normalize_cmd_path_for_compare(cmd);
    let leaf = norm.rsplit('\\').next().unwrap_or(norm.as_str());
    matches!(
        leaf,
        "agy-statusline.exe" | "agy-statusline.cmd" | "agy-statusline"
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliStatuslineStatus {
    CliDirMissing,
    NotConfigured,
    ManagedCurrent { command: String },
    ManagedOtherPath { command: String },
    ThirdParty { command: String },
    ParseError(String),
}

impl CliStatuslineStatus {
    pub fn is_managed(&self) -> bool {
        matches!(self, Self::ManagedCurrent { .. } | Self::ManagedOtherPath { .. })
    }
}

pub fn inspect_cli_statusline_at(settings_path: &Path, current_exe: &Path) -> CliStatuslineStatus {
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
    match File::open(settings_path).and_then(|mut f| f.read_to_string(&mut text)) {
        Ok(_) => {}
        Err(e) => return CliStatuslineStatus::ParseError(format!("读取失败: {e}")),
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
        Value::Object(map) => {
            if map.get("enabled").and_then(Value::as_bool) == Some(false) {
                return CliStatuslineStatus::NotConfigured;
            }
            map.get("command")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string()
        }
        Value::String(s) => s.trim().to_string(),
        _ => return CliStatuslineStatus::ThirdParty {
            command: "(非标准配置)".into(),
        },
    };
    if cmd.is_empty() {
        return CliStatuslineStatus::NotConfigured;
    }
    if is_gauge_managed_statusline_cmd(&cmd) {
        let cur_cmd = format_statusline_command_value(current_exe);
        let cur_norm = normalize_cmd_path_for_compare(&cur_cmd);
        let cmd_norm = normalize_cmd_path_for_compare(&cmd);
        let has_windows_breaking_quotes = cfg!(windows) && cmd.contains('"');
        if !has_windows_breaking_quotes && !cur_norm.is_empty() && cmd_norm == cur_norm {
            CliStatuslineStatus::ManagedCurrent { command: cmd }
        } else {
            CliStatuslineStatus::ManagedOtherPath { command: cmd }
        }
    } else {
        CliStatuslineStatus::ThirdParty { command: cmd }
    }
}

pub fn inspect_default_cli_statusline() -> CliStatuslineStatus {
    let Some(settings_path) = default_agy_cli_settings_path() else {
        return CliStatuslineStatus::CliDirMissing;
    };
    let exe = resolve_agy_statusline_exe_path();
    inspect_cli_statusline_at(&settings_path, &exe)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliStatuslineInstallOutcome {
    pub backup_path: Option<PathBuf>,
    pub replaced_third_party: bool,
    pub already_current: bool,
}

/// Explicitly writes Gauge's `statusLine` entry into Antigravity CLI `settings.json`.
///
/// Safety invariants:
///   - Refuses symlinks on both parent directory and target/backup files.
///   - Preserves every unrelated key in `settings.json`.
///   - Refuses to overwrite third-party `statusLine` commands unless `force_replace_third_party` is true.
///   - Writes a backup (`settings.json.gauge.bak`) before mutating an existing file.
pub fn install_cli_statusline_at(
    settings_path: &Path,
    exe_path: &Path,
    force_replace_third_party: bool,
) -> Result<CliStatuslineInstallOutcome, String> {
    let cli_dir = settings_path
        .parent()
        .ok_or_else(|| "无法解析 Antigravity CLI 配置目录".to_string())?;
    match fs::symlink_metadata(cli_dir) {
        Ok(m) if !m.file_type().is_symlink() && m.is_dir() => {}
        _ => return Err("未检测到 ~/.gemini/antigravity-cli 目录，请先运行一次 agy CLI".into()),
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

    let desired_cmd = format_statusline_command_value(exe_path);
    let desired_norm = normalize_cmd_path_for_compare(&desired_cmd);
    let mut replaced_third_party = false;
    if let Some(existing_sl) = root_map.get("statusLine") {
        if !existing_sl.is_null() {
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
                if is_gauge_managed_statusline_cmd(&existing_cmd) {
                    let has_windows_breaking_quotes = cfg!(windows) && existing_cmd.contains('"');
                    let same_cmd = !has_windows_breaking_quotes
                        && normalize_cmd_path_for_compare(&existing_cmd) == desired_norm;
                    let already_std = existing_sl.as_object().is_some_and(|m| {
                        m.get("type").and_then(Value::as_str) == Some("command")
                            && m.get("padding").and_then(Value::as_u64) == Some(0)
                            && m.get("stack_with_default").and_then(Value::as_bool) == Some(false)
                            && m.get("enabled").and_then(Value::as_bool) != Some(false)
                    });
                    if same_cmd && already_std {
                        return Ok(CliStatuslineInstallOutcome {
                            backup_path: None,
                            replaced_third_party: false,
                            already_current: true,
                        });
                    }
                } else if !force_replace_third_party {
                    return Err(format!(
                        "检测到已有其他 /statusline 配置（{}），已保护未覆盖",
                        existing_cmd
                    ));
                } else {
                    replaced_third_party = true;
                }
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
            "command": desired_cmd,
            "padding": 0,
            "stack_with_default": false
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

/// Safely removes Gauge's `statusLine` entry from Antigravity CLI `settings.json`.
/// Never removes third-party `statusLine` entries.
pub fn uninstall_cli_statusline_at(settings_path: &Path) -> Result<bool, String> {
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
    if !is_gauge_managed_statusline_cmd(&existing_cmd) {
        return Err("当前 /statusline 并非由 Gauge 接入，已保护未移除".into());
    }

    if let Some(cli_dir) = settings_path.parent() {
        let bak = cli_dir.join("settings.json.gauge.bak");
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_budget_json_ignores_legacy_block_5h_usd() {
        let legacy = r#"{
            "block_5h_usd": 15.0,
            "daily_usd": 30.0,
            "weekly_usd": 120.0,
            "warn_pct": 75.0,
            "critical_pct": 95.0,
            "quota_warn_rem_pct": 25.0,
            "quota_crit_rem_pct": 12.0
        }"#;
        let cfg = parse_budget_json(legacy).expect("legacy budget.json should still parse");
        assert!((cfg.daily_usd - 30.0).abs() < 1e-9);
        assert!((cfg.weekly_usd - 120.0).abs() < 1e-9);
        assert!((cfg.warn_pct - 75.0).abs() < 1e-9);
        assert!((cfg.critical_pct - 95.0).abs() < 1e-9);
        assert!((cfg.quota_warn_rem_pct - 25.0).abs() < 1e-9);
        assert!((cfg.quota_crit_rem_pct - 12.0).abs() < 1e-9);
        assert!(cfg.has_any_usd_budget());
    }

    #[test]
    fn test_official_statusline_parsing_and_alerts() {
        let now = DateTime::parse_from_rfc3339("2026-11-23T02:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let raw = r#"{
            "plan_tier": "Pro",
            "agent_state": "working",
            "model": { "display_name": "Gemini 4 Neon (XHigh)" },
            "context_window": { "used_percentage": 24.5, "context_window_size": 1048576 },
            "cost": { "total_usd": 1.25 },
            "quota": {
                "gemini-weekly": {
                    "remaining_fraction": 0.85,
                    "reset_time": "2026-11-28T02:00:00Z",
                    "reset_in_seconds": 432000
                },
                "claude-5h": {
                    "remaining_fraction": 0.08,
                    "reset_time": "2026-11-23T04:00:00Z",
                    "reset_in_seconds": 7200
                }
            }
        }"#;
        let snap = parse_statusline_payload(raw, now).expect("valid payload");
        assert_eq!(snap.provenance(now), QuotaProvenance::OfficialLive);
        assert_eq!(snap.plan_tier, "Pro");
        assert_eq!(snap.buckets.len(), 2);
        // Tightest bucket comes first (claude-5h @ 8% remaining)
        assert_eq!(snap.buckets[0].id, "claude-5h");
        assert_eq!(snap.buckets[0].label, "Claude 5h");
        assert!((snap.buckets[0].remaining_pct().unwrap() - 8.0).abs() < 0.01);
        // 3h elapsed out of 5h = 60% time, 92% used -> pace delta +32%
        let delta = snap.buckets[0].pace_delta_pct(now, now).unwrap();
        assert!((delta - 32.0).abs() < 0.5);

        let cfg = BudgetConfig {
            daily_usd: 10.0,
            ..Default::default()
        };
        let alerts = evaluate_alerts(&cfg, "2026-11-23", 7.5, "2026-W48", 7.5, Some(&snap), now);
        assert_eq!(alerts.len(), 2);
        assert!(alerts.iter().any(|a| a.dedup_key == "day:2026-11-23:Warn"));
        assert!(alerts.iter().any(|a| a.dedup_key.starts_with("quota:claude-5h:") && a.severity == AlertSeverity::Critical));
    }

    #[test]
    fn test_statusline_config_and_safe_cli_install_uninstall() {
        let base = std::env::temp_dir().join(format!(
            "gauge_sl_installer_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let cli_dir = base.join("antigravity-cli");
        fs::create_dir_all(&cli_dir).unwrap();
        let settings = cli_dir.join("settings.json");
        let exe_a = base.join("agy-statusline.exe");
        let exe_b = base.join("moved").join("agy-statusline.exe");

        // 1) App-local statusline_config.json roundtrip
        let cfg_path = base.join("statusline_config.json");
        assert_eq!(load_statusline_config(&cfg_path), StatuslineConfig::default());
        let custom_cfg = StatuslineConfig {
            style: StatuslineStyle::Bar,
            show_tps: true,
            show_cache_hit: false,
            show_today: false,
            use_color: true,
        };
        save_statusline_config(&cfg_path, &custom_cfg).unwrap();
        assert_eq!(load_statusline_config(&cfg_path), custom_cfg);

        // 2) Existing settings.json with unrelated keys + no statusLine -> installs cleanly + backup
        fs::write(&settings, "{\n  \"theme\": \"dark\",\n  \"telemetry\": false\n}\n").unwrap();
        assert_eq!(
            inspect_cli_statusline_at(&settings, &exe_a),
            CliStatuslineStatus::NotConfigured
        );
        let out1 = install_cli_statusline_at(&settings, &exe_a, false).unwrap();
        assert!(!out1.already_current);
        assert!(!out1.replaced_third_party);
        assert!(out1.backup_path.as_deref().is_some_and(Path::exists));
        assert!(matches!(
            inspect_cli_statusline_at(&settings, &exe_a),
            CliStatuslineStatus::ManagedCurrent { .. }
        ));
        // Unrelated keys remain intact.
        let body = fs::read_to_string(&settings).unwrap();
        let parsed: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(parsed["theme"], "dark");
        assert_eq!(parsed["telemetry"], false);
        assert_eq!(parsed["statusLine"]["stack_with_default"], false);

        // 3) Idempotent re-install reports already_current
        let out2 = install_cli_statusline_at(&settings, &exe_a, false).unwrap();
        assert!(out2.already_current);

        // 4) Moved executable path is detected as ManagedOtherPath and updated cleanly
        assert!(matches!(
            inspect_cli_statusline_at(&settings, &exe_b),
            CliStatuslineStatus::ManagedOtherPath { .. }
        ));
        let out3 = install_cli_statusline_at(&settings, &exe_b, false).unwrap();
        assert!(!out3.already_current);
        assert!(matches!(
            inspect_cli_statusline_at(&settings, &exe_b),
            CliStatuslineStatus::ManagedCurrent { .. }
        ));

        // 5) Safe uninstall removes only Gauge statusLine, keeps other keys
        assert!(uninstall_cli_statusline_at(&settings).unwrap());
        assert_eq!(
            inspect_cli_statusline_at(&settings, &exe_b),
            CliStatuslineStatus::NotConfigured
        );
        let after_rm: Value = serde_json::from_str(&fs::read_to_string(&settings).unwrap()).unwrap();
        assert_eq!(after_rm["theme"], "dark");
        assert!(after_rm.get("statusLine").is_none());

        // 6) Third-party statusLine is protected from overwrite and uninstall unless forced
        fs::write(
            &settings,
            r#"{"theme":"dark","statusLine":{"type":"command","command":"node custom-bar.mjs"}}"#,
        )
        .unwrap();
        assert!(matches!(
            inspect_cli_statusline_at(&settings, &exe_a),
            CliStatuslineStatus::ThirdParty { .. }
        ));
        assert!(install_cli_statusline_at(&settings, &exe_a, false).is_err());
        assert!(uninstall_cli_statusline_at(&settings).is_err());

        // Explicit force_replace succeeds with backup
        let forced = install_cli_statusline_at(&settings, &exe_a, true).unwrap();
        assert!(forced.replaced_third_party);
        assert!(matches!(
            inspect_cli_statusline_at(&settings, &exe_a),
            CliStatuslineStatus::ManagedCurrent { .. }
        ));

        // 7) Windows cmd /c safety: generated command & snippet never embed double quotes,
        //    and legacy quoted commands are flagged as ManagedOtherPath and auto-repaired.
        let cmd_val = format_statusline_command_value(&exe_a);
        assert!(!cmd_val.contains('"'), "command must avoid quotes on Windows: {cmd_val}");
        let snippet = format_statusline_settings_snippet(&exe_a);
        let snip_val: Value = serde_json::from_str(&snippet).unwrap();
        let snip_cmd = snip_val["statusLine"]["command"].as_str().unwrap();
        assert!(!snip_cmd.contains('"'), "snippet command must avoid embedded quotes: {snip_cmd}");

        let legacy_quoted = format!("\"{}\"", exe_a.display());
        fs::write(
            &settings,
            serde_json::to_string_pretty(&json!({
                "statusLine": {
                    "type": "command",
                    "command": legacy_quoted,
                    "stack_with_default": false
                }
            }))
            .unwrap(),
        )
        .unwrap();
        if cfg!(windows) {
            assert!(matches!(
                inspect_cli_statusline_at(&settings, &exe_a),
                CliStatuslineStatus::ManagedOtherPath { .. }
            ));
            let repaired = install_cli_statusline_at(&settings, &exe_a, false).unwrap();
            assert!(!repaired.already_current);
            let after_fix: Value =
                serde_json::from_str(&fs::read_to_string(&settings).unwrap()).unwrap();
            assert!(!after_fix["statusLine"]["command"].as_str().unwrap().contains('"'));
            assert!(matches!(
                inspect_cli_statusline_at(&settings, &exe_a),
                CliStatuslineStatus::ManagedCurrent { .. }
            ));
        }

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_merge_statusline_quota_cross_session_and_window_rollover() {
        let now = DateTime::parse_from_rfc3339("2026-11-29T16:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let reset_cur = now + chrono::Duration::seconds(7200);
        let reset_old = now - chrono::Duration::seconds(600);
        let reset_new = now + chrono::Duration::seconds(18000);
        let epoch_zero = DateTime::parse_from_rfc3339("1970-01-01T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);

        let make_bucket = |id: &str, rem: f64, reset: Option<DateTime<Utc>>| QuotaBucket {
            id: id.to_string(),
            label: friendly_bucket_label(id),
            remaining_fraction: Some(rem),
            remaining_amount: None,
            reset_time_utc: reset,
            reset_in_seconds: reset.map(|r| (r - now).num_seconds().max(0)),
            disabled: false,
            observed_at_utc: None,
            anchor_day_key: None,
            anchor_day_units: None,
            pct_per_usd: None,
            calib_samples: 0,
            calib_ref_fraction: None,
            calib_ref_day_key: None,
            calib_ref_day_units: None,
            projected_remaining_fraction: None,
            delta_units_since_anchor: 0.0,
        };

        // 1) Same active window: idle session A (74%) must adopt active session B's fresher 60%,
        //    and also adopt B's activation of an idle 1970 window (100% -> 92%), while preserving A's context/model.
        let existing_b = StatuslineSnapshot {
            captured_at_utc: now - chrono::Duration::seconds(20),
            plan_tier: "Google AI Pro".into(),
            model_display: "Claude Opus".into(),
            agent_state: "idle".into(),
            context_used_pct: Some(55.0),
            context_window_size: Some(200_000),
            official_cost_usd: None,
            buckets: vec![
                make_bucket("gemini-5h", 0.60, Some(reset_cur)),
                make_bucket("3p-5h", 0.92, Some(reset_cur)),
            ],
        };
        let incoming_a = StatuslineSnapshot {
            captured_at_utc: now,
            plan_tier: "Google AI Pro".into(),
            model_display: "Gemini 4 Neon".into(),
            agent_state: "working".into(),
            context_used_pct: Some(22.0),
            context_window_size: Some(1_048_576),
            official_cost_usd: None,
            buckets: vec![
                make_bucket("gemini-5h", 0.74, Some(reset_cur + chrono::Duration::seconds(10))),
                make_bucket("3p-5h", 1.0, Some(epoch_zero)),
            ],
        };
        let merged = merge_statusline_quota(&incoming_a, &existing_b);
        assert_eq!(merged.model_display, "Gemini 4 Neon");
        assert_eq!(merged.context_used_pct, Some(22.0));
        assert!((merged.buckets[0].remaining_fraction.unwrap() - 0.60).abs() < 1e-6);
        assert!((merged.buckets[1].remaining_fraction.unwrap() - 0.92).abs() < 1e-6);
        assert_eq!(merged.buckets[1].reset_time_utc, Some(reset_cur));

        // 2) Window rollover: existing held expired old window (12%), incoming has brand-new window (100%) -> keep 100%.
        let existing_expired = StatuslineSnapshot {
            captured_at_utc: now - chrono::Duration::seconds(120),
            plan_tier: "Google AI Pro".into(),
            model_display: "Gemini 4 Neon".into(),
            agent_state: "idle".into(),
            context_used_pct: Some(10.0),
            context_window_size: None,
            official_cost_usd: None,
            buckets: vec![make_bucket("gemini-5h", 0.12, Some(reset_old))],
        };
        let incoming_fresh = StatuslineSnapshot {
            captured_at_utc: now,
            plan_tier: "Google AI Pro".into(),
            model_display: "Gemini 4 Neon".into(),
            agent_state: "idle".into(),
            context_used_pct: Some(10.0),
            context_window_size: None,
            official_cost_usd: None,
            buckets: vec![make_bucket("gemini-5h", 1.0, Some(reset_new))],
        };
        let after_rollover = merge_statusline_quota(&incoming_fresh, &existing_expired);
        assert!((after_rollover.buckets[0].remaining_fraction.unwrap() - 1.0).abs() < 1e-6);
        assert_eq!(after_rollover.buckets[0].reset_time_utc, Some(reset_new));

        // 3) Plan tier mismatch -> do not mix quotas across plans/accounts.
        let mut other_plan = incoming_a.clone();
        other_plan.plan_tier = "Google AI Ultra".into();
        let no_mix = merge_statusline_quota(&other_plan, &existing_b);
        assert!((no_mix.buckets[0].remaining_fraction.unwrap() - 0.74).abs() < 1e-6);

        // 4) Incoming empty buckets (session startup) inherits non-expired cached buckets + preserves captured_at.
        let mut startup_empty = incoming_a.clone();
        startup_empty.buckets.clear();
        let inherited = merge_statusline_quota(&startup_empty, &existing_b);
        assert_eq!(inherited.buckets.len(), 2);
        assert_eq!(inherited.captured_at_utc, existing_b.captured_at_utc);
    }

    #[test]
    fn test_anchor_preservation_online_calibration_projection_and_persistence() {
        let t0 = DateTime::parse_from_rfc3339("2026-12-01T09:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let reset_cur = t0 + chrono::Duration::hours(3);
        let reset_next = t0 + chrono::Duration::hours(8);

        let make_snap = |ts: DateTime<Utc>, rem: f64, reset: DateTime<Utc>, plan: &str| StatuslineSnapshot {
            captured_at_utc: ts,
            plan_tier: plan.to_string(),
            model_display: "Gemini 4 Neon (XHigh)".to_string(),
            agent_state: "working".to_string(),
            context_used_pct: Some(25.0),
            context_window_size: Some(1_048_576),
            official_cost_usd: None,
            buckets: vec![QuotaBucket {
                id: "gemini-5h".to_string(),
                label: friendly_bucket_label("gemini-5h"),
                remaining_fraction: Some(rem),
                remaining_amount: None,
                reset_time_utc: Some(reset),
                reset_in_seconds: Some((reset - ts).num_seconds().max(0)),
                disabled: false,
                observed_at_utc: None,
                anchor_day_key: None,
                anchor_day_units: None,
                pct_per_usd: None,
                calib_samples: 0,
                calib_ref_fraction: None,
                calib_ref_day_key: None,
                calib_ref_day_units: None,
                projected_remaining_fraction: None,
                delta_units_since_anchor: 0.0,
            }],
        };

        // 1) First observation cold-starts pct_per_usd = 40% / $10.0 = 4.0%/$, anchors at today_burn = $20.0.
        let burn_t0 = QuotaBurnContext {
            today_key: "2026-12-01".into(),
            today_start_utc: None,
            today_burn: QuotaFamilyBurn {
                gemini: 20.0,
                third_party: 0.0,
                argon: 0.0,
            },
            since_day_burn: Vec::new(),
            window_burn_by_bucket: vec![("gemini-5h".into(), 10.0)],
        };
        let s0 = merge_statusline_quota_with_burn(
            &make_snap(t0, 0.60, reset_cur, "Google AI Pro"),
            None,
            Some(&burn_t0),
        );
        assert_eq!(s0.buckets[0].observed_at_utc, Some(t0));
        assert_eq!(s0.buckets[0].anchor_day_key.as_deref(), Some("2026-12-01"));
        assert!((s0.buckets[0].anchor_day_units.unwrap() - 20.0).abs() < 1e-6);
        assert!((s0.buckets[0].pct_per_usd.unwrap() - 4.0).abs() < 1e-6);

        // 2) 5 minutes later, agy redraws with FROZEN official 60% while swarm burned +$2.50 -> projects ~50%!
        let t1 = t0 + chrono::Duration::minutes(5);
        let burn_t1 = QuotaBurnContext {
            today_key: "2026-12-01".into(),
            today_start_utc: None,
            today_burn: QuotaFamilyBurn {
                gemini: 22.5,
                third_party: 0.0,
                argon: 0.0,
            },
            since_day_burn: Vec::new(),
            window_burn_by_bucket: Vec::new(),
        };
        let mut s1 = merge_statusline_quota_with_burn(
            &make_snap(t1, 0.60, reset_cur, "Google AI Pro"),
            Some(&s0),
            Some(&burn_t1),
        );
        // True anchor must NOT be overwritten by a no-op redraw!
        assert_eq!(s1.buckets[0].observed_at_utc, Some(t0));
        assert!((s1.buckets[0].anchor_day_units.unwrap() - 20.0).abs() < 1e-6);
        s1.apply_local_projection(|day, fam| burn_t1.query_since_day(day, fam), t1);
        assert!(s1.buckets[0].is_projected());
        assert_eq!(s1.provenance(t1), QuotaProvenance::OfficialProjected);
        assert!((s1.buckets[0].remaining_pct().unwrap() - 60.0).abs() < 1e-6);
        assert!((s1.buckets[0].effective_remaining_pct().unwrap() - 50.0).abs() < 0.05);

        // Persist and reload: official value stays clean (60%), anchor/calibration round-trips intact.
        let tmp_state = std::env::temp_dir().join(format!("gauge_quota_anchor_rt_{}.json", std::process::id()));
        save_statusline_state(&tmp_state, &s1).unwrap();
        let reloaded = load_statusline_state(&tmp_state).expect("reload state");
        let _ = fs::remove_file(&tmp_state);
        assert!((reloaded.buckets[0].remaining_pct().unwrap() - 60.0).abs() < 1e-4);
        assert!(!reloaded.buckets[0].is_projected());
        assert_eq!(reloaded.buckets[0].observed_at_utc, Some(t0));
        assert_eq!(reloaded.buckets[0].anchor_day_key.as_deref(), Some("2026-12-01"));
        assert!((reloaded.buckets[0].anchor_day_units.unwrap() - 20.0).abs() < 1e-4);
        assert!((reloaded.buckets[0].pct_per_usd.unwrap() - 4.0).abs() < 1e-4);

        // 3) Official quota genuinely drops 60% -> 48% (-12%) over $2.50 -> EMA refines slope & advances anchor.
        let t2 = t0 + chrono::Duration::minutes(7);
        let mut s2 = merge_statusline_quota_with_burn(
            &make_snap(t2, 0.48, reset_cur, "Google AI Pro"),
            Some(&reloaded),
            Some(&burn_t1),
        );
        assert_eq!(s2.buckets[0].observed_at_utc, Some(t2));
        assert!((s2.buckets[0].anchor_day_units.unwrap() - 22.5).abs() < 1e-6);
        assert_eq!(s2.buckets[0].calib_samples, 1);
        // 4.0 * 0.55 + (12.0/2.5=4.8) * 0.45 = 4.36
        assert!((s2.buckets[0].pct_per_usd.unwrap() - 4.36).abs() < 1e-4);
        s2.apply_local_projection(|day, fam| burn_t1.query_since_day(day, fam), t2);
        assert!(!s2.buckets[0].is_projected());
        assert_eq!(s2.provenance(t2), QuotaProvenance::OfficialLive);

        // 4) Cross-midnight projection: anchor on 2026-12-01 (22.5), on 2026-12-02 cumulative since 12-01 is 24.5 (+2.0).
        let t3 = t2 + chrono::Duration::minutes(20);
        let burn_midnight = QuotaBurnContext {
            today_key: "2026-12-02".into(),
            today_start_utc: None,
            today_burn: QuotaFamilyBurn {
                gemini: 1.5,
                third_party: 0.0,
                argon: 0.0,
            },
            since_day_burn: vec![(
                "2026-12-01".into(),
                QuotaFamilyBurn {
                    gemini: 24.5,
                    third_party: 0.0,
                    argon: 0.0,
                },
            )],
            window_burn_by_bucket: Vec::new(),
        };
        let mut s3 = merge_statusline_quota_with_burn(
            &make_snap(t3, 0.48, reset_cur, "Google AI Pro"),
            Some(&s2),
            Some(&burn_midnight),
        );
        s3.apply_local_projection(|day, fam| burn_midnight.query_since_day(day, fam), t3);
        // 48.0 - 2.0 * 4.36 = 39.28%
        assert!(s3.buckets[0].is_projected());
        assert!((s3.buckets[0].effective_remaining_pct().unwrap() - 39.28).abs() < 0.05);

        // 5) Window rollover preserves learned pct_per_usd for same plan, plan switch resets it.
        let t4 = reset_cur + chrono::Duration::minutes(5);
        let rolled = merge_statusline_quota_with_burn(
            &make_snap(t4, 1.0, reset_next, "Google AI Pro"),
            Some(&s2),
            Some(&burn_midnight),
        );
        assert!((rolled.buckets[0].pct_per_usd.unwrap() - 4.36).abs() < 1e-4);
        assert_eq!(rolled.buckets[0].calib_samples, 1);

        let switched_plan = merge_statusline_quota_with_burn(
            &make_snap(t4, 1.0, reset_next, "Google AI Ultra"),
            Some(&s2),
            Some(&burn_midnight),
        );
        assert!(switched_plan.buckets[0].pct_per_usd.is_none());
    }

    #[test]
    fn test_primary_bucket_selection_and_projected_alerts() {
        let now = DateTime::parse_from_rfc3339("2026-12-01T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let snap = StatuslineSnapshot {
            captured_at_utc: now,
            plan_tier: "Google AI Pro".into(),
            model_display: "Gemini 4 Neon (XHigh)".into(),
            agent_state: "working".into(),
            context_used_pct: Some(20.0),
            context_window_size: Some(1_048_576),
            official_cost_usd: None,
            buckets: vec![
                QuotaBucket {
                    id: "3p-weekly".into(),
                    label: friendly_bucket_label("3p-weekly"),
                    remaining_fraction: Some(0.0),
                    remaining_amount: None,
                    reset_time_utc: Some(now + chrono::Duration::days(3)),
                    reset_in_seconds: Some(3 * 86_400),
                    disabled: false,
                    observed_at_utc: Some(now - chrono::Duration::hours(2)),
                    anchor_day_key: None,
                    anchor_day_units: None,
                    pct_per_usd: None,
                    calib_samples: 0,
                    calib_ref_fraction: None,
                    calib_ref_day_key: None,
                    calib_ref_day_units: None,
                    projected_remaining_fraction: None,
                    delta_units_since_anchor: 0.0,
                },
                QuotaBucket {
                    id: "gemini-5h".into(),
                    label: friendly_bucket_label("gemini-5h"),
                    remaining_fraction: Some(0.28),
                    remaining_amount: None,
                    reset_time_utc: Some(now + chrono::Duration::hours(3)),
                    reset_in_seconds: Some(3 * 3600),
                    disabled: false,
                    observed_at_utc: Some(now - chrono::Duration::minutes(6)),
                    anchor_day_key: Some("2026-12-01".into()),
                    anchor_day_units: Some(10.0),
                    pct_per_usd: Some(4.0),
                    calib_samples: 2,
                    calib_ref_fraction: Some(0.28),
                    calib_ref_day_key: Some("2026-12-01".into()),
                    calib_ref_day_units: Some(10.0),
                    projected_remaining_fraction: Some(0.18),
                    delta_units_since_anchor: 2.5,
                },
            ],
        };

        // Active Gemini model must pick `gemini-5h` (not exhausted `3p-weekly`)!
        assert_eq!(snap.buckets[0].label, "3P 7d");
        let primary = snap.primary_bucket(Some("gemini-4-neon-xhigh")).unwrap();
        assert_eq!(primary.id, "gemini-5h");
        assert!((primary.effective_remaining_pct().unwrap() - 18.0).abs() < 1e-6);

        let ordered = snap.prioritized_active_buckets(Some("gemini-4-neon-xhigh"));
        assert_eq!(ordered[0].id, "gemini-5h");
        assert_eq!(ordered[1].id, "3p-weekly");

        // Projected drop from 28% -> 18% triggers Warn alert with honest projection wording.
        let cfg = BudgetConfig::default(); // quota_warn = 20%, quota_crit = 10%
        let alerts = evaluate_alerts(&cfg, "2026-12-01", 0.0, "2026-W49", 0.0, Some(&snap), now);
        let g_alert = alerts
            .iter()
            .find(|a| a.dedup_key.starts_with("quota:gemini-5h:"))
            .expect("projected gemini-5h warn alert");
        assert_eq!(g_alert.severity, AlertSeverity::Warn);
        assert!(g_alert.message.contains("推演剩 18%"));
        assert!(g_alert.message.contains("官方锚点 28%"));
    }

    #[test]
    fn test_weekly_batch_settlement_preserves_calib_ref_and_prevents_slope_inflation() {
        let t0 = DateTime::parse_from_rfc3339("2026-12-03T16:12:25Z")
            .unwrap()
            .with_timezone(&Utc);
        let reset_wk = DateTime::parse_from_rfc3339("2026-12-09T15:47:54Z")
            .unwrap()
            .with_timezone(&Utc);
        let today_start = DateTime::parse_from_rfc3339("2026-12-03T16:00:00Z")
            .unwrap()
            .with_timezone(&Utc);

        let make_wk = |ts: DateTime<Utc>, rem: f64| StatuslineSnapshot {
            captured_at_utc: ts,
            plan_tier: "Google AI Ultra".into(),
            model_display: "Gemini 4 Neon (XHigh)".into(),
            agent_state: "working".into(),
            context_used_pct: Some(10.0),
            context_window_size: Some(1_048_576),
            official_cost_usd: None,
            buckets: vec![QuotaBucket {
                id: "gemini-weekly".into(),
                label: friendly_bucket_label("gemini-weekly"),
                remaining_fraction: Some(rem),
                remaining_amount: None,
                reset_time_utc: Some(reset_wk),
                reset_in_seconds: Some((reset_wk - ts).num_seconds().max(0)),
                disabled: false,
                observed_at_utc: None,
                anchor_day_key: None,
                anchor_day_units: None,
                pct_per_usd: None,
                calib_samples: 0,
                calib_ref_fraction: None,
                calib_ref_day_key: None,
                calib_ref_day_units: None,
                projected_remaining_fraction: None,
                delta_units_since_anchor: 0.0,
            }],
        };

        let burn_at = |units: f64| QuotaBurnContext {
            today_key: "2026-12-04".into(),
            today_start_utc: Some(today_start),
            today_burn: QuotaFamilyBurn {
                gemini: units,
                third_party: 0.0,
                argon: 0.0,
            },
            since_day_burn: Vec::new(),
            window_burn_by_bucket: Vec::new(),
        };

        // T0: seed anchor & calibration baseline at 84.30% ($11.60).
        let s0 = merge_statusline_quota_with_burn(&make_wk(t0, 0.8430), None, Some(&burn_at(11.60)));
        assert!((s0.buckets[0].calib_ref_fraction.unwrap() - 0.8430).abs() < 1e-6);
        assert!((s0.buckets[0].calib_ref_day_units.unwrap() - 11.60).abs() < 1e-6);

        // T1 (+15m, +$26.95): server lags and only ticks down 0.21% (84.30% -> 84.09%).
        // Live anchor MUST advance to $38.55, but calib_ref MUST stay at (0.8430, $11.60) so spend isn't lost!
        let t1 = t0 + chrono::Duration::minutes(15);
        let s1 = merge_statusline_quota_with_burn(
            &make_wk(t1, 0.8409),
            Some(&s0),
            Some(&burn_at(38.55)),
        );
        assert!(s1.buckets[0].pct_per_usd.is_none());
        assert_eq!(s1.buckets[0].calib_samples, 0);
        assert!((s1.buckets[0].anchor_day_units.unwrap() - 38.55).abs() < 1e-6);
        assert!((s1.buckets[0].calib_ref_fraction.unwrap() - 0.8430).abs() < 1e-6);
        assert!((s1.buckets[0].calib_ref_day_units.unwrap() - 11.60).abs() < 1e-6);

        // Verify calib_ref round-trips cleanly across disk save/load.
        let tmp = std::env::temp_dir().join(format!("gauge_calib_ref_rt_{}.json", std::process::id()));
        save_statusline_state(&tmp, &s1).unwrap();
        let s1_reloaded = load_statusline_state(&tmp).expect("reload calib_ref");
        let _ = fs::remove_file(&tmp);
        assert!((s1_reloaded.buckets[0].calib_ref_fraction.unwrap() - 0.8430).abs() < 1e-4);
        assert!((s1_reloaded.buckets[0].calib_ref_day_units.unwrap() - 11.60).abs() < 1e-4);

        // T2 (+92s, +$4.65): server catches up by -0.68% (84.09% -> 83.41%).
        // Cumulative drop from calib_ref is 0.89% (< 1.0% weekly min), so still accumulates!
        let t2 = t1 + chrono::Duration::seconds(92);
        let s2 = merge_statusline_quota_with_burn(
            &make_wk(t2, 0.8341),
            Some(&s1_reloaded),
            Some(&burn_at(43.20)),
        );
        assert!(s2.buckets[0].pct_per_usd.is_none());
        assert!((s2.buckets[0].calib_ref_fraction.unwrap() - 0.8430).abs() < 1e-4);

        // T3 (+3m, +$5.00): official drops to 83.20% (cumulative 1.10% over $36.60 => 0.03005 %/$).
        let t3 = t2 + chrono::Duration::minutes(3);
        let mut s3 = merge_statusline_quota_with_burn(
            &make_wk(t3, 0.8320),
            Some(&s2),
            Some(&burn_at(48.20)),
        );
        let rate = s3.buckets[0].pct_per_usd.expect("weekly calibrated");
        assert!((rate - (1.10 / 36.60)).abs() < 0.002, "expected ~0.030, got {rate}");
        assert_eq!(s3.buckets[0].calib_samples, 1);
        assert!((s3.buckets[0].calib_ref_fraction.unwrap() - 0.8320).abs() < 1e-6);
        assert!((s3.buckets[0].calib_ref_day_units.unwrap() - 48.20).abs() < 1e-6);

        // With only 1 calibration sample, weekly projection stays conservative (disabled) until >= 2 samples.
        s3.apply_local_projection(|day, fam| burn_at(88.20).query_since_day(day, fam), t3);
        assert!(!s3.buckets[0].is_projected());
    }

    #[test]
    fn test_dormant_terminal_cannot_rollback_same_window_after_stale_gap() {
        let t_night = DateTime::parse_from_rfc3339("2026-12-03T18:27:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let t_morning = t_night + chrono::Duration::hours(8); // >> 10m STATUSLINE_STALE_SECS
        let reset_wk = DateTime::parse_from_rfc3339("2026-12-09T15:47:54Z")
            .unwrap()
            .with_timezone(&Utc);
        let reset_5h_expired = t_night - chrono::Duration::hours(1);
        let reset_5h_active = t_morning + chrono::Duration::hours(2);

        let make_b = |id: &str, rem: f64, reset: DateTime<Utc>| QuotaBucket {
            id: id.into(),
            label: friendly_bucket_label(id),
            remaining_fraction: Some(rem),
            remaining_amount: None,
            reset_time_utc: Some(reset),
            reset_in_seconds: Some((reset - t_morning).num_seconds().max(0)),
            disabled: false,
            observed_at_utc: Some(t_night),
            anchor_day_key: Some("2026-12-04".into()),
            anchor_day_units: Some(168.0),
            pct_per_usd: Some(0.05),
            calib_samples: 5,
            calib_ref_fraction: Some(rem),
            calib_ref_day_key: Some("2026-12-04".into()),
            calib_ref_day_units: Some(168.0),
            projected_remaining_fraction: None,
            delta_units_since_anchor: 0.0,
        };

        let existing = StatuslineSnapshot {
            captured_at_utc: t_night,
            plan_tier: "Google AI Ultra".into(),
            model_display: "Gemini 4 Neon (XHigh)".into(),
            agent_state: "idle".into(),
            context_used_pct: Some(20.0),
            context_window_size: Some(1_048_576),
            official_cost_usd: None,
            buckets: vec![
                make_b("gemini-weekly", 0.77, reset_wk),
                make_b("gemini-5h", 0.91, reset_5h_active),
            ],
        };
        // Dormant terminal wakes up 8h later with stale higher weekly (83.34%) and expired old 5h window.
        let dormant_incoming = StatuslineSnapshot {
            captured_at_utc: t_morning,
            plan_tier: "Google AI Ultra".into(),
            model_display: "Gemini 4 Neon (XHigh)".into(),
            agent_state: "working".into(),
            context_used_pct: Some(12.0),
            context_window_size: Some(1_048_576),
            official_cost_usd: None,
            buckets: vec![
                make_b("gemini-weekly", 0.8334, reset_wk),
                make_b("gemini-5h", 0.83, reset_5h_expired),
            ],
        };

        let merged = merge_statusline_quota_with_burn(&dormant_incoming, Some(&existing), None);
        let wk = merged.buckets.iter().find(|b| b.id == "gemini-weekly").unwrap();
        let b5 = merged.buckets.iter().find(|b| b.id == "gemini-5h").unwrap();
        assert!((wk.remaining_fraction.unwrap() - 0.77).abs() < 1e-6);
        assert_eq!(wk.observed_at_utc, Some(t_night));
        assert!((b5.remaining_fraction.unwrap() - 0.91).abs() < 1e-6);
        assert_eq!(b5.reset_time_utc, Some(reset_5h_active));
    }

    #[test]
    fn test_poisoned_weekly_slope_is_unblocked_capped_and_hierarchy_enforced() {
        // 1) Asymmetric outlier guard: still rejects >4x upward spikes, but allows downward convergence.
        let (rej_up, s_up) = refine_pct_per_usd(Some(0.05), 10, 0.50, MAX_LONG_WINDOW_PCT_PER_USD);
        assert!((rej_up.unwrap() - 0.05).abs() < 1e-9);
        assert_eq!(s_up, 10);

        let (pulled, s_dn) = refine_pct_per_usd(Some(0.676), 79, 0.05, MAX_LONG_WINDOW_PCT_PER_USD);
        assert!(pulled.unwrap() < 0.55, "must pull down instead of deadlocking at 0.676");
        assert_eq!(s_dn, 80);

        // 2) Legacy poisoned state: gemini-weekly (0.5434) > gemini-5h (0.2159), 3p-weekly = 24.9783 (> 20.0 cap).
        let now = DateTime::parse_from_rfc3339("2026-12-04T03:03:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let today_start = DateTime::parse_from_rfc3339("2026-12-03T16:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let reset_wk = DateTime::parse_from_rfc3339("2026-12-09T15:47:54Z")
            .unwrap()
            .with_timezone(&Utc);
        let reset_5h = now + chrono::Duration::hours(3);

        let raw_poisoned = format!(
            r#"{{"schema_version":1,"captured_at":"{}","payload":{{"plan_tier":"Google AI Ultra","model":{{"display_name":"Gemini 4 Neon (XHigh)"}},"agent_state":"working","quota":{{"gemini-5h":{{"remaining_fraction":0.84,"reset_time":"{}","observed_at":"{}","anchor_day_key":"2026-12-04","anchor_day_units":160.0,"pct_per_usd":0.2159,"calib_samples":51}},"gemini-weekly":{{"remaining_fraction":0.8334,"reset_time":"{}","observed_at":"{}","anchor_day_key":"2026-12-04","anchor_day_units":120.0,"pct_per_usd":0.5434,"calib_samples":80}},"3p-weekly":{{"remaining_fraction":1.0,"reset_time":"1970-01-01T00:00:00+00:00","pct_per_usd":24.9783,"calib_samples":1}}}}}}}}"#,
            now.to_rfc3339(),
            reset_5h.to_rfc3339(),
            now.to_rfc3339(),
            reset_wk.to_rfc3339(),
            now.to_rfc3339(),
        );
        let mut parsed = parse_statusline_payload(&raw_poisoned, now).unwrap();
        // Parsing immediately scrubs absurd >20.0 long-window rate on 3p-weekly.
        let p3 = parsed.buckets.iter().find(|b| b.id == "3p-weekly").unwrap();
        assert!(p3.pct_per_usd.is_none());

        // Even before merge, apply_local_projection refuses to project poisoned weekly > short_rate * 1.05.
        parsed.apply_local_projection(|_, _| Some(168.0), now);
        let wk_proj = parsed.buckets.iter().find(|b| b.id == "gemini-weekly").unwrap();
        assert!(!wk_proj.is_projected());
        assert!((wk_proj.effective_remaining_pct().unwrap() - 83.34).abs() < 0.05);

        // Merge with real today burn ($168.0): hierarchy check wipes poisoned weekly > 5h.
        let burn = QuotaBurnContext {
            today_key: "2026-12-04".into(),
            today_start_utc: Some(today_start),
            today_burn: QuotaFamilyBurn {
                gemini: 168.0,
                third_party: 0.0,
                argon: 0.0,
            },
            since_day_burn: Vec::new(),
            window_burn_by_bucket: Vec::new(),
        };
        let merged = merge_statusline_quota_with_burn(&parsed, Some(&parsed), Some(&burn));
        let wk_m = merged.buckets.iter().find(|b| b.id == "gemini-weekly").unwrap();
        assert!(wk_m.pct_per_usd.is_none());
        assert_eq!(wk_m.calib_samples, 0);

        // Standalone weekly (no 5h bucket) with $168 spent inside window and only 16.66% used
        // gets capped by in-window ceiling (16.66 / 168 * 1.6 = 0.1587 %/$) and drops sample inertia.
        let mut wk_only = parsed.clone();
        wk_only.buckets.retain(|b| b.id == "gemini-weekly");
        let capped = merge_statusline_quota_with_burn(&wk_only, Some(&wk_only), Some(&burn));
        let wk_c = &capped.buckets[0];
        assert!(wk_c.pct_per_usd.unwrap() < 0.165);
        assert!(wk_c.calib_samples <= 1);
    }

    #[test]
    fn test_primary_bucket_long_window_projection_hysteresis() {
        let now = DateTime::parse_from_rfc3339("2026-12-04T03:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let make_b = |id: &str, off: f64, proj: Option<f64>| QuotaBucket {
            id: id.into(),
            label: friendly_bucket_label(id),
            remaining_fraction: Some(off),
            remaining_amount: None,
            reset_time_utc: Some(now + chrono::Duration::hours(if id.contains("5h") { 2 } else { 120 })),
            reset_in_seconds: Some(if id.contains("5h") { 7200 } else { 120 * 3600 }),
            disabled: false,
            observed_at_utc: Some(now),
            anchor_day_key: Some("2026-12-04".into()),
            anchor_day_units: Some(10.0),
            pct_per_usd: Some(0.05),
            calib_samples: 4,
            calib_ref_fraction: Some(off),
            calib_ref_day_key: Some("2026-12-04".into()),
            calib_ref_day_units: Some(10.0),
            projected_remaining_fraction: proj,
            delta_units_since_anchor: 20.0,
        };

        // G7d official 83.4% projected slightly to 82.5% vs live G5h 83.2%:
        // marginal 0.7% projection must NOT preempt live G5h!
        let snap_marginal = StatuslineSnapshot {
            captured_at_utc: now,
            plan_tier: "Google AI Ultra".into(),
            model_display: "Gemini 4 Neon".into(),
            agent_state: "working".into(),
            context_used_pct: Some(20.0),
            context_window_size: Some(1_048_576),
            official_cost_usd: None,
            buckets: vec![
                make_b("gemini-5h", 0.832, None),
                make_b("gemini-weekly", 0.834, Some(0.825)),
            ],
        };
        assert_eq!(snap_marginal.primary_bucket(None).unwrap().id, "gemini-5h");

        // When G7d official itself is tighter (82% vs 86%) or projected clearly below (>2% below 5h), G7d wins.
        let snap_real_tight = StatuslineSnapshot {
            buckets: vec![
                make_b("gemini-5h", 0.86, None),
                make_b("gemini-weekly", 0.82, Some(0.81)),
            ],
            ..snap_marginal.clone()
        };
        assert_eq!(snap_real_tight.primary_bucket(None).unwrap().id, "gemini-weekly");

        let snap_heavy_drop = StatuslineSnapshot {
            buckets: vec![
                make_b("gemini-5h", 0.832, None),
                make_b("gemini-weekly", 0.834, Some(0.80)),
            ],
            ..snap_marginal
        };
        assert_eq!(snap_heavy_drop.primary_bucket(None).unwrap().id, "gemini-weekly");
    }
}
