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
    OfficialStale,
    LocalEstimate,
}

impl QuotaProvenance {
    pub fn label_cn(self) -> &'static str {
        match self {
            QuotaProvenance::OfficialLive => "官方实时",
            QuotaProvenance::OfficialStale => "官方缓存",
            QuotaProvenance::LocalEstimate => "本地估算",
        }
    }

    pub fn label_en(self) -> &'static str {
        match self {
            QuotaProvenance::OfficialLive => "official",
            QuotaProvenance::OfficialStale => "official_cached",
            QuotaProvenance::LocalEstimate => "local_estimate",
        }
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
}

impl QuotaBucket {
    pub fn remaining_pct(&self) -> Option<f64> {
        self.remaining_fraction.map(|f| (f * 100.0).clamp(0.0, 100.0))
    }

    pub fn used_pct(&self) -> Option<f64> {
        self.remaining_pct().map(|r| (100.0 - r).clamp(0.0, 100.0))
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

    /// Time elapsed fraction in `[0, 100]` for pace comparison against `used_pct()`.
    pub fn time_elapsed_pct(&self, captured_at: DateTime<Utc>, now_utc: DateTime<Utc>) -> Option<f64> {
        let rem = self.live_remaining_secs(captured_at, now_utc)?;
        let win = self.inferred_window_secs(Some(rem)).max(60);
        let elapsed = (win - rem).clamp(0, win);
        Some((elapsed as f64 / win as f64) * 100.0)
    }

    /// Positive means burning faster than steady pace (`used_pct - time_elapsed_pct`).
    pub fn pace_delta_pct(&self, captured_at: DateTime<Utc>, now_utc: DateTime<Utc>) -> Option<f64> {
        Some(self.used_pct()? - self.time_elapsed_pct(captured_at, now_utc)?)
    }
}

pub fn friendly_bucket_label(id: &str) -> String {
    let low = id.to_ascii_lowercase();
    let provider = if low.contains("argon") {
        "Argon"
    } else if low.contains("claude") || low.contains("anthropic") {
        "Claude"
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
    pub fn provenance(&self, now_utc: DateTime<Utc>) -> QuotaProvenance {
        if self.buckets.is_empty() {
            return QuotaProvenance::LocalEstimate;
        }
        let age = (now_utc - self.captured_at_utc).num_seconds();
        if age <= STATUSLINE_STALE_SECS {
            QuotaProvenance::OfficialLive
        } else {
            QuotaProvenance::OfficialStale
        }
    }

    pub fn age_secs(&self, now_utc: DateTime<Utc>) -> i64 {
        (now_utc - self.captured_at_utc).num_seconds().max(0)
    }

    /// Returns the tightest active quota bucket (lowest remaining percentage).
    pub fn tightest_bucket(&self) -> Option<&QuotaBucket> {
        self.buckets
            .iter()
            .filter(|b| !b.disabled && b.remaining_fraction.is_some())
            .min_by(|a, b| {
                a.remaining_fraction
                    .unwrap_or(1.0)
                    .partial_cmp(&b.remaining_fraction.unwrap_or(1.0))
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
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

    if remaining_fraction.is_none() && remaining_amount.is_none() && !disabled {
        return None;
    }

    Some(QuotaBucket {
        id: id.to_string(),
        label: friendly_bucket_label(id),
        remaining_fraction: remaining_fraction.map(|f| f.clamp(0.0, 1.0)),
        remaining_amount,
        reset_time_utc,
        reset_in_seconds,
        disabled,
    })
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
    let mut merged = incoming.clone();
    let now = incoming.captured_at_utc;

    // Ignore stale cached snapshots or snapshots from a different plan/account tier.
    if (now - existing.captured_at_utc).num_seconds() > STATUSLINE_STALE_SECS {
        return merged;
    }
    if !incoming.plan_tier.is_empty()
        && !existing.plan_tier.is_empty()
        && !incoming.plan_tier.eq_ignore_ascii_case(&existing.plan_tier)
    {
        return merged;
    }

    // If the incoming session has not received quota buckets yet (e.g., startup redraw),
    // inherit non-expired buckets from `existing` while keeping `existing.captured_at_utc`.
    if merged.buckets.is_empty() && !existing.buckets.is_empty() {
        let mut inherited = Vec::with_capacity(existing.buckets.len());
        for eb in &existing.buckets {
            if let Some(rt) = valid_quota_reset_time(eb) {
                if rt <= now {
                    continue;
                }
            }
            let mut b = eb.clone();
            if let Some(rem) = eb.live_remaining_secs(existing.captured_at_utc, now) {
                b.reset_in_seconds = Some(rem);
            }
            inherited.push(b);
        }
        if !inherited.is_empty() {
            merged.buckets = inherited;
            merged.captured_at_utc = existing.captured_at_utc;
        }
        return merged;
    }

    for ib in &mut merged.buckets {
        if ib.disabled {
            continue;
        }
        let Some(eb) = existing
            .buckets
            .iter()
            .find(|b| !b.disabled && b.id.eq_ignore_ascii_case(&ib.id))
        else {
            continue;
        };
        let (Some(ib_rem), Some(eb_rem)) = (ib.remaining_fraction, eb.remaining_fraction) else {
            continue;
        };

        let ib_reset = valid_quota_reset_time(ib);
        let eb_reset = valid_quota_reset_time(eb);

        // Never adopt an already-expired window from disk.
        if eb_reset.is_some_and(|t| t <= now) {
            continue;
        }

        let adopt_eb = match (ib_reset, eb_reset) {
            (Some(ir), Some(er)) => {
                let diff_secs = (er - ir).num_seconds();
                if diff_secs.abs() <= 180 {
                    // Same active reset window: quota only decreases monotonically until reset.
                    eb_rem < ib_rem - 0.0005
                } else if diff_secs > 180 && ir <= now + chrono::Duration::seconds(60) {
                    // `incoming` still holds an expired previous window while `existing` rotated into the new window.
                    true
                } else {
                    false
                }
            }
            (None, Some(_er)) => {
                // `incoming` still shows an untouched idle window (e.g. 1970-01-01 @ 100%)
                // while another session has already activated it with a future reset time.
                eb_rem < ib_rem - 0.0005
            }
            (None, None) => {
                // Legacy/countdown-only payloads without explicit RFC3339 reset timestamps.
                if (now - existing.captured_at_utc).num_seconds() <= 300 {
                    match (
                        ib.live_remaining_secs(now, now),
                        eb.live_remaining_secs(existing.captured_at_utc, now),
                    ) {
                        (Some(ir_s), Some(er_s)) if er_s > 0 && (er_s - ir_s).abs() <= 180 => {
                            eb_rem < ib_rem - 0.0005
                        }
                        _ => false,
                    }
                } else {
                    false
                }
            }
            (Some(_), None) => false,
        };

        if adopt_eb {
            ib.remaining_fraction = eb.remaining_fraction;
            ib.remaining_amount = eb.remaining_amount;
            ib.reset_time_utc = eb.reset_time_utc;
            ib.reset_in_seconds = eb.live_remaining_secs(existing.captured_at_utc, now);
        }
    }

    merged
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
                let Some(rem_pct) = b.remaining_pct() else { continue };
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
                    events.push(AlertEvent {
                        dedup_key: format!("quota:{}:{}:{:?}", b.id, reset_key, sev),
                        severity: sev,
                        title: if sev == AlertSeverity::Critical {
                            format!("AGY {} 额度即将耗尽", b.label)
                        } else {
                            format!("AGY {} 额度偏低", b.label)
                        },
                        message: format!(
                            "{} 剩余 {:.0}% · 重置倒计时 {}",
                            b.label, rem_pct, rem_t
                        ),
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
}
