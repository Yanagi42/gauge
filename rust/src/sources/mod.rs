//! Strictly read-only multi-agent local log source adapters & shared safety helpers.
//!
//! Safety invariants enforced across every adapter:
//!   - Pure-text whitelisted files only: NEVER open SQLite DBs (`*.sqlite*`, `*.db`),
//!     NEVER read credentials/OAuth tokens/cookies/config secrets, NEVER write inside agent dirs.
//!   - Every regular file access passes `SafeFs::is_safe_regular_file` (rejects symlinks and
//!     verifies canonical-root containment, caching verified paths for sub-millisecond warm polls).

pub mod antigravity;
pub mod claude_code;
pub mod codex;
pub mod gemini_cli;
pub mod grok_build;

use chrono::{DateTime, FixedOffset, NaiveDate, TimeZone, Utc};
use serde::de::{self, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::Deserialize;
use serde_json::Value;
use std::borrow::Cow;
use std::collections::HashSet;
use std::fmt;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use crate::pricing::{CostBreakdown, CostCalcMode, PricingCatalog};
use crate::quota::ProviderQuotaSnapshot;
use crate::stats::{
    intern_str, intern_str_id, is_compaction_model, AgentFamily, LocalTzCache, SourceKind, StrId,
    TokenCounts, TurnRecord,
};

pub const RUNNING_STEP_STALE_SECS: i64 = 180;
pub const ACTIVE_MTIME_WINDOW_SECS: i64 = 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FileSig {
    pub mtime_secs: u64,
    pub mtime_nanos: u32,
    pub len: u64,
}

impl FileSig {
    pub fn mtime_utc(self) -> Option<DateTime<Utc>> {
        DateTime::from_timestamp(self.mtime_secs as i64, self.mtime_nanos)
    }
}

/// Prefix fingerprint of the first up to 64 bytes of a JSONL file to safely verify
/// append-only growth before seeking to `committed_offset` for incremental tailing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeaderFingerprint {
    pub len: u8,
    pub bytes: [u8; 64],
}

impl Default for HeaderFingerprint {
    fn default() -> Self {
        Self {
            len: 0,
            bytes: [0u8; 64],
        }
    }
}

impl HeaderFingerprint {
    pub fn matches_prefix(&self, current: &HeaderFingerprint) -> bool {
        let n = self.len as usize;
        if n == 0 || (current.len as usize) < n {
            return false;
        }
        self.bytes[..n] == current.bytes[..n]
    }
}

/// Reads up to the first 64 bytes from `fh` (seeking to offset 0 first).
pub fn read_header_fingerprint(fh: &mut File) -> Option<HeaderFingerprint> {
    fh.seek(SeekFrom::Start(0)).ok()?;
    let mut fp = HeaderFingerprint::default();
    let mut filled = 0usize;
    while filled < fp.bytes.len() {
        match fh.read(&mut fp.bytes[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(_) => return None,
        }
    }
    fp.len = filled as u8;
    Some(fp)
}

/// Verifies that `fh` still starts with `prev_hdr` and did not shrink below `committed_offset`.
/// On success, seeks `fh` to `committed_offset` and returns `Some(fresh_header)`; otherwise
/// rewinds `fh` to byte 0 and returns `None` so caller falls back to full re-parse.
pub fn try_seek_for_tail(
    fh: &mut File,
    prev_sig: FileSig,
    new_sig: FileSig,
    prev_hdr: HeaderFingerprint,
    committed_offset: u64,
) -> Option<HeaderFingerprint> {
    if committed_offset == 0 || new_sig.len < committed_offset || new_sig.len < prev_sig.len {
        let _ = fh.seek(SeekFrom::Start(0));
        return None;
    }
    let fresh_hdr = read_header_fingerprint(fh)?;
    if prev_hdr.matches_prefix(&fresh_hdr) && fh.seek(SeekFrom::Start(committed_offset)).is_ok() {
        Some(fresh_hdr)
    } else {
        let _ = fh.seek(SeekFrom::Start(0));
        None
    }
}

fn file_sig_from_meta(meta: &fs::Metadata) -> Option<FileSig> {
    let mtime = meta.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
    Some(FileSig {
        mtime_secs: mtime.as_secs(),
        mtime_nanos: mtime.subsec_nanos(),
        len: meta.len(),
    })
}

#[cfg(windows)]
enum FastStat {
    Found(u32, FileSig),
    Missing,
    Fallback,
}

#[cfg(windows)]
fn fast_stat_windows(path: &Path) -> FastStat {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, WIN32_ERROR};
    use windows::Win32::Storage::FileSystem::{
        GetFileAttributesExW, GetFileExInfoStandard, FILE_ATTRIBUTE_REPARSE_POINT,
        WIN32_FILE_ATTRIBUTE_DATA,
    };

    // Stack-encode common paths (< 320 UTF-16 units) with zero heap allocations.
    let mut stack_buf = [0u16; 320];
    let mut len = 0usize;
    let mut overflow = false;
    for unit in path.as_os_str().encode_wide() {
        if len + 1 < stack_buf.len() {
            stack_buf[len] = unit;
            len += 1;
        } else {
            overflow = true;
            break;
        }
    }
    let heap_buf: Vec<u16>;
    let ptr = if !overflow {
        stack_buf[len] = 0;
        stack_buf.as_ptr()
    } else {
        heap_buf = path.as_os_str().encode_wide().chain(Some(0)).collect();
        heap_buf.as_ptr()
    };

    let mut data = WIN32_FILE_ATTRIBUTE_DATA::default();
    let res = unsafe {
        GetFileAttributesExW(
            PCWSTR(ptr),
            GetFileExInfoStandard,
            (&mut data as *mut WIN32_FILE_ATTRIBUTE_DATA).cast(),
        )
    };
    if let Err(err) = res {
        return match WIN32_ERROR::from_error(&err) {
            Some(e) if e == ERROR_FILE_NOT_FOUND || e == ERROR_PATH_NOT_FOUND => FastStat::Missing,
            _ => FastStat::Fallback,
        };
    }
    // Reparse points (symlinks, junctions, cloud placeholders) fall back to symlink_metadata
    // so symlinks are always strictly rejected.
    if (data.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
        return FastStat::Fallback;
    }
    let ticks = ((data.ftLastWriteTime.dwHighDateTime as u64) << 32)
        | (data.ftLastWriteTime.dwLowDateTime as u64);
    const WINDOWS_EPOCH_DIFF_100NS: u64 = 116_444_736_000_000_000;
    let Some(unix_100ns) = ticks.checked_sub(WINDOWS_EPOCH_DIFF_100NS) else {
        return FastStat::Fallback;
    };
    let file_len = ((data.nFileSizeHigh as u64) << 32) | (data.nFileSizeLow as u64);
    FastStat::Found(
        data.dwFileAttributes,
        FileSig {
            mtime_secs: unix_100ns / 10_000_000,
            mtime_nanos: ((unix_100ns % 10_000_000) * 100) as u32,
            len: file_len,
        },
    )
}

/// 1-syscall non-symlink regular file stat (`GetFileAttributesExW` on Windows; `symlink_metadata` elsewhere).
pub(crate) fn stat_regular_file_fast(path: &Path) -> Option<FileSig> {
    #[cfg(windows)]
    {
        use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_DIRECTORY;
        match fast_stat_windows(path) {
            FastStat::Found(attrs, sig) => {
                if (attrs & FILE_ATTRIBUTE_DIRECTORY.0) != 0 {
                    return None;
                }
                return Some(sig);
            }
            FastStat::Missing => return None,
            FastStat::Fallback => {}
        }
    }
    let meta = fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return None;
    }
    file_sig_from_meta(&meta)
}

/// 1-syscall non-symlink directory stat (`GetFileAttributesExW` on Windows; `symlink_metadata` elsewhere).
pub(crate) fn stat_dir_fast(path: &Path) -> Option<FileSig> {
    #[cfg(windows)]
    {
        use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_DIRECTORY;
        match fast_stat_windows(path) {
            FastStat::Found(attrs, sig) => {
                if (attrs & FILE_ATTRIBUTE_DIRECTORY.0) == 0 {
                    return None;
                }
                return Some(sig);
            }
            FastStat::Missing => return None,
            FastStat::Fallback => {}
        }
    }
    let meta = fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return None;
    }
    file_sig_from_meta(&meta)
}

/// Verifies that an ALREADY-OPEN read-only file handle resolves to a canonical path inside
/// `canon_root`. On Windows this calls `GetFinalPathNameByHandleW` on the open `HANDLE`, avoiding
/// a redundant second `CreateFileW` syscall and eliminating the TOCTOU window between canonicalize
/// and open.
#[cfg(windows)]
pub(crate) fn verify_handle_inside_canon_root(fh: &File, canon_root: &Path) -> bool {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{
        GetFinalPathNameByHandleW, FILE_NAME_NORMALIZED, GETFINALPATHNAMEBYHANDLE_FLAGS,
        VOLUME_NAME_DOS,
    };

    let handle = HANDLE(fh.as_raw_handle());
    let flags = GETFINALPATHNAMEBYHANDLE_FLAGS(VOLUME_NAME_DOS.0 | FILE_NAME_NORMALIZED.0);
    let mut stack_buf = [0u16; 512];
    let n = unsafe { GetFinalPathNameByHandleW(handle, &mut stack_buf, flags) } as usize;
    if n == 0 {
        return false;
    }
    if n < stack_buf.len() {
        let canon = PathBuf::from(OsString::from_wide(&stack_buf[..n]));
        return canon.starts_with(canon_root);
    }
    let mut heap_buf = vec![0u16; n + 1];
    let n2 = unsafe { GetFinalPathNameByHandleW(handle, &mut heap_buf, flags) } as usize;
    if n2 == 0 || n2 >= heap_buf.len() {
        return false;
    }
    let canon = PathBuf::from(OsString::from_wide(&heap_buf[..n2]));
    canon.starts_with(canon_root)
}

#[cfg(not(windows))]
pub(crate) fn verify_handle_inside_canon_root(_fh: &File, _canon_root: &Path) -> bool {
    false
}

/// Strictly read-only, thread-safe single-open file verification against a pre-resolved
/// `canon_root`. Rejects symlinks/reparse points and directories before opening, opens `path`
/// once, and verifies canonical root containment on the open file handle (Windows) or via
/// `fs::canonicalize` (non-Windows).
pub(crate) fn open_and_verify_file_under_canon_root(
    path: &Path,
    canon_root: &Path,
) -> Option<(FileSig, File)> {
    let sig = stat_regular_file_fast(path)?;
    #[cfg(windows)]
    {
        let fh = File::open(path).ok()?;
        if !verify_handle_inside_canon_root(&fh, canon_root) {
            return None;
        }
        Some((sig, fh))
    }
    #[cfg(not(windows))]
    {
        let canon = fs::canonicalize(path).ok()?;
        if !canon.starts_with(canon_root) {
            return None;
        }
        let fh = File::open(path).ok()?;
        Some((sig, fh))
    }
}

/// Strictly read-only filesystem guard bound to a single source root directory.
/// Rejects symlinks and verifies canonical containment inside `root` (caching verified paths & dirs).
#[derive(Debug, Clone)]
pub struct SafeFs {
    root: PathBuf,
    canon_root: Option<PathBuf>,
    verified_paths: HashSet<PathBuf>,
    verified_dirs: HashSet<PathBuf>,
}

impl SafeFs {
    pub fn new(root: PathBuf) -> Self {
        let canon_root = if non_symlink_dir(&root) {
            fs::canonicalize(&root).ok()
        } else {
            None
        };
        Self {
            root,
            canon_root,
            verified_paths: HashSet::new(),
            verified_dirs: HashSet::new(),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Re-resolves canonical root if it did not exist at construction time.
    pub fn refresh_root(&mut self) {
        if self.canon_root.is_none() && non_symlink_dir(&self.root) {
            self.canon_root = fs::canonicalize(&self.root).ok();
        }
    }

    /// Returns the canonicalized root directory path, refreshing lazily if needed.
    pub(crate) fn canon_root(&mut self) -> Option<&Path> {
        self.refresh_root();
        self.canon_root.as_deref()
    }

    /// Marks `path` as verified after passing `open_and_verify_file_under_canon_root` on a worker thread.
    pub(crate) fn mark_verified_file(&mut self, path: PathBuf) {
        self.verified_paths.insert(path);
    }

    fn verify_canonical_inside_root(&mut self, path: &Path) -> bool {
        if self.canon_root.is_none() && non_symlink_dir(&self.root) {
            self.canon_root = fs::canonicalize(&self.root).ok();
        }
        let Some(root) = self.canon_root.as_ref() else {
            return false;
        };
        fs::canonicalize(path)
            .map(|c| c.starts_with(root))
            .unwrap_or(false)
    }

    /// Checks whether `path` is a non-symlink directory contained within `root`.
    /// Uses a 1-syscall fast stat on Windows and caches canonical containment so
    /// `fs::canonicalize` is never repeated on warm polls.
    pub fn is_safe_dir(&mut self, path: &Path) -> bool {
        if stat_dir_fast(path).is_none() {
            self.verified_dirs.remove(path);
            return false;
        }
        if self.verified_dirs.contains(path) {
            return true;
        }
        let ok = self.verify_canonical_inside_root(path);
        if ok {
            self.verified_dirs.insert(path.to_path_buf());
        }
        ok
    }

    /// Returns `(mtime, len)` for a verified non-symlink directory inside `root`.
    pub fn safe_dir_sig(&mut self, path: &Path) -> Option<FileSig> {
        let Some(sig) = stat_dir_fast(path) else {
            self.verified_dirs.remove(path);
            return None;
        };
        if !self.verified_dirs.contains(path) {
            if !self.verify_canonical_inside_root(path) {
                return None;
            }
            self.verified_dirs.insert(path.to_path_buf());
        }
        Some(sig)
    }

    /// Returns `true` if `path` has already passed canonical containment verification.
    #[inline]
    pub fn is_verified_file(&self, path: &Path) -> bool {
        self.verified_paths.contains(path)
    }

    /// 1-syscall fast stat for a path ALREADY in `verified_paths` (zero `fs::canonicalize()`).
    /// Returns `None` if `path` is not yet verified, missing, or became a symlink/non-file.
    pub fn stat_verified_file(&mut self, path: &Path) -> Option<FileSig> {
        if !self.verified_paths.contains(path) {
            return None;
        }
        let Some(sig) = stat_regular_file_fast(path) else {
            self.verified_paths.remove(path);
            return None;
        };
        Some(sig)
    }

    /// Zero-extra-syscall stat for an already-verified file discovered via `fs::read_dir` on Windows
    /// (uses `DirEntry::file_type` + `DirEntry::metadata` from `WIN32_FIND_DATAW`), falling back to
    /// full `is_safe_regular_file_checked` verification for newly discovered paths.
    /// Returns `(FileSig, freshly_canonicalized)`.
    pub fn stat_verified_dir_entry_checked(
        &mut self,
        path: &Path,
        entry: &fs::DirEntry,
    ) -> Option<(FileSig, bool)> {
        if self.verified_paths.contains(path) {
            if let Ok(ft) = entry.file_type() {
                if ft.is_symlink() || !ft.is_file() {
                    self.verified_paths.remove(path);
                    return None;
                }
                if let Ok(meta) = entry.metadata() {
                    if !meta.file_type().is_symlink() && meta.is_file() {
                        if let Some(sig) = file_sig_from_meta(&meta) {
                            return Some((sig, false));
                        }
                    } else {
                        self.verified_paths.remove(path);
                        return None;
                    }
                }
            }
            return self.stat_verified_file(path).map(|s| (s, false));
        }
        self.is_safe_regular_file_checked(path)
    }

    pub fn stat_verified_dir_entry(&mut self, path: &Path, entry: &fs::DirEntry) -> Option<FileSig> {
        self.stat_verified_dir_entry_checked(path, entry).map(|(s, _)| s)
    }

    /// Verifies `path` is a non-symlink regular file strictly inside `root` and returns
    /// `(FileSig, freshly_canonicalized)`. On cold discovery `freshly_canonicalized` is `true`
    /// so `open_for_read` can skip a redundant second `fs::canonicalize()` 10ns later.
    pub fn is_safe_regular_file_checked(&mut self, path: &Path) -> Option<(FileSig, bool)> {
        let Some(sig) = stat_regular_file_fast(path) else {
            self.verified_paths.remove(path);
            return None;
        };
        if !self.verified_paths.contains(path) {
            if !self.verify_canonical_inside_root(path) {
                return None;
            }
            self.verified_paths.insert(path.to_path_buf());
            return Some((sig, true));
        }
        Some((sig, false))
    }

    /// Verifies `path` is a non-symlink regular file strictly inside `root` and returns its `FileSig`.
    /// For already-verified paths, skips `fs::canonicalize` (1-syscall stat); new paths run full canonical check.
    pub fn is_safe_regular_file(&mut self, path: &Path) -> Option<FileSig> {
        self.is_safe_regular_file_checked(path).map(|(sig, _)| sig)
    }

    /// Opens a verified non-symlink regular file inside `root` strictly read-only.
    /// Uses single-open handle verification (`GetFinalPathNameByHandleW` on Windows) so opening a
    /// new file never triggers a redundant second `CreateFileW` syscall.
    pub fn open_safe_regular_file(&mut self, path: &Path) -> Option<(FileSig, File)> {
        self.refresh_root();
        let canon_root = self.canon_root.clone()?;
        let Some((sig, fh)) = open_and_verify_file_under_canon_root(path, &canon_root) else {
            self.verified_paths.remove(path);
            return None;
        };
        self.verified_paths.insert(path.to_path_buf());
        Some((sig, fh))
    }

    /// Opens a verified regular file strictly read-only. If `freshly_canonicalized` is `false`
    /// (warm cached path that was stat'd without `canonicalize`), re-verifies symlink status and
    /// canonical root containment on the open handle immediately before returning.
    pub fn open_for_read(&mut self, path: &Path, freshly_canonicalized: bool) -> Option<File> {
        self.open_for_read_with(path, freshly_canonicalized, |fh, root| {
            #[cfg(windows)]
            { verify_handle_inside_canon_root(fh, root) }
            #[cfg(not(windows))]
            {
                let _ = fh;
                freshly_canonicalized || fs::canonicalize(path).is_ok_and(|p| p.starts_with(root))
            }
        })
    }

    fn open_for_read_with(
        &mut self, path: &Path, freshly_canonicalized: bool,
        verify: impl FnOnce(&File, &Path) -> bool,
    ) -> Option<File> {
        if !self.verified_paths.contains(path) {
            return None;
        }
        if !freshly_canonicalized {
            self.refresh_root();
        }
        let result = (|| {
            let root = self.canon_root.as_deref()?;
            if !freshly_canonicalized {
                stat_regular_file_fast(path)?;
            }
            let fh = File::open(path).ok()?;
            verify(&fh, root).then_some(fh)
        })();
        if result.is_none() {
            self.verified_paths.remove(path);
        }
        result
    }

    /// Opens a verified regular file strictly read-only, re-checking symlink status and canonical
    /// containment inside `root` immediately before every actual `File::open` call.
    pub fn open_already_verified(&mut self, path: &Path) -> Option<File> {
        self.open_for_read(path, false)
    }

    /// Reads a verified regular file up to `max_bytes`, avoiding duplicate canonicalize on cold discovery.
    pub fn read_for_read_limited(
        &mut self,
        path: &Path,
        sig: FileSig,
        max_bytes: usize,
        freshly_canonicalized: bool,
    ) -> Option<String> {
        let fh = self.open_for_read(path, freshly_canonicalized)?;
        let mut buf = Vec::with_capacity((sig.len as usize).min(max_bytes));
        fh.take(max_bytes as u64).read_to_end(&mut buf).ok()?;
        Some(String::from_utf8_lossy(&buf).into_owned())
    }

    /// Reads a verified regular file up to `max_bytes`, enforcing canonical containment before opening.
    pub fn read_already_verified_limited(
        &mut self,
        path: &Path,
        sig: FileSig,
        max_bytes: usize,
    ) -> Option<String> {
        self.read_for_read_limited(path, sig, max_bytes, false)
    }

    /// Reads a verified regular file strictly read-only up to `max_bytes`.
    pub fn read_to_string_limited(
        &mut self,
        path: &Path,
        max_bytes: usize,
    ) -> Option<(FileSig, String)> {
        let (sig, fh) = self.open_safe_regular_file(path)?;
        let mut buf = Vec::with_capacity((sig.len as usize).min(max_bytes));
        fh.take(max_bytes as u64).read_to_end(&mut buf).ok()?;
        let text = String::from_utf8_lossy(&buf).into_owned();
        Some((sig, text))
    }

    /// Evicts cached verified file paths that are no longer observed on disk.
    pub fn retain_verified(&mut self, seen: &HashSet<PathBuf>) {
        self.verified_paths.retain(|p| seen.contains(p));
    }

    /// Evicts cached verified directory paths that are no longer observed on disk.
    pub fn retain_verified_dirs(&mut self, seen: &HashSet<PathBuf>) {
        self.verified_dirs.retain(|p| seen.contains(p));
    }

    pub fn shrink_to_fit(&mut self) {
        self.verified_paths.shrink_to_fit();
        self.verified_dirs.shrink_to_fit();
    }

    /// Clears all verified caches (e.g. when source root disappears).
    pub fn clear_verified(&mut self) {
        self.verified_paths.clear();
        self.verified_dirs.clear();
    }
}

/// Compact signature of a session's final turn used for lossless `archive.json` change detection
/// without keeping historical `TurnRecord` arrays in RAM.
pub type LastTurnArchiveSig = (u64, u64, u64, u64, u64, u64, Option<u32>, u64, usize, Option<u16>, Option<u64>, bool);

/// Context-size pricing tier matching all built-in long-context thresholds (`100_000` and `200_000`).
#[inline]
pub fn ctx_tier_for(total_input: u64) -> u8 {
    if total_input > 200_000 {
        2
    } else if total_input > 100_000 {
        1
    } else {
        0
    }
}

/// Representative context value for a `ctx_tier` when resolving tiered pricing rules.
#[inline]
pub fn ctx_sample_for_tier(tier: u8, peak_context: u64) -> u64 {
    match tier {
        0 => peak_context.min(100_000),
        1 => peak_context.clamp(100_001, 200_000),
        _ => peak_context.max(200_001),
    }
}

/// Compact per-`(local_date, raw_model, price_model, ctx_tier)` token bucket for `summary_only`
/// mode. Keeps ~1–3 buckets (~200 B) per session instead of 22K+ `TurnRecord`s while supporting
/// exact daily/weekly/monthly pricing, tiered long-context rules, 1h cache-write pricing, and
/// live `pricing.json` hot-reloads.
#[derive(Debug, Clone)]
pub struct SummaryBucket {
    pub local_date: Option<NaiveDate>,
    pub model: Arc<str>,
    pub price_model: Arc<str>,
    pub ctx_tier: u8,
    pub has_native_cost: bool,
    pub calls: u64,
    pub input_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub cache_write_1h_tokens: u64,
    pub output_tokens: u64,
    pub peak_context: u64,
    pub native_cost_usd: f64,
}

impl SummaryBucket {
    /// Prices this bucket's aggregated tokens under `pricing` using local catalog rates
    /// (equivalent to `CostCalcMode::Calculate`), with bit-for-bit parity against per-turn
    /// `price_turn_record` (including tiered thresholds and 1h ephemeral cache writes).
    pub fn price(&self, pricing: &PricingCatalog) -> CostBreakdown {
        let ctx = ctx_sample_for_tier(self.ctx_tier, self.peak_context);
        let Some(rate) = pricing.resolve_rate(&self.price_model, ctx, self.local_date) else {
            return CostBreakdown {
                unpriced_calls: self.calls,
                ..Default::default()
            };
        };
        let cw_1h = self.cache_write_1h_tokens.min(self.cache_write_tokens);
        let cw_5m = self.cache_write_tokens.saturating_sub(cw_1h);
        let mut cost = rate.calculate(
            self.input_tokens,
            self.cache_read_tokens,
            cw_5m,
            self.output_tokens,
        );
        if cw_1h > 0 {
            cost.cache_write_usd += (cw_1h as f64 / 1_000_000.0) * (rate.input * 2.0);
        }
        cost
    }

    pub fn price_with_mode(&self, pricing: &PricingCatalog, mode: CostCalcMode) -> CostBreakdown {
        match mode {
            CostCalcMode::Calculate => self.price(pricing),
            CostCalcMode::Display => {
                if self.has_native_cost {
                    pricing.breakdown_from_native_usd_with_ctx(
                        &self.price_model,
                        self.input_tokens,
                        self.cache_read_tokens,
                        self.cache_write_tokens,
                        self.cache_write_1h_tokens,
                        self.output_tokens,
                        self.local_date,
                        self.native_cost_usd, ctx_sample_for_tier(self.ctx_tier, self.peak_context),
                    )
                } else {
                    CostBreakdown {
                        unpriced_calls: self.calls,
                        ..Default::default()
                    }
                }
            }
            CostCalcMode::Auto => {
                if self.has_native_cost {
                    pricing.breakdown_from_native_usd_with_ctx(
                        &self.price_model,
                        self.input_tokens,
                        self.cache_read_tokens,
                        self.cache_write_tokens,
                        self.cache_write_1h_tokens,
                        self.output_tokens,
                        self.local_date,
                        self.native_cost_usd, ctx_sample_for_tier(self.ctx_tier, self.peak_context),
                    )
                } else {
                    self.price(pricing)
                }
            }
        }
    }

    pub fn to_token_counts(&self, pricing: &PricingCatalog) -> TokenCounts {
        self.to_token_counts_with_mode(pricing, CostCalcMode::Auto)
    }

    pub fn to_token_counts_with_mode(
        &self,
        pricing: &PricingCatalog,
        mode: CostCalcMode,
    ) -> TokenCounts {
        TokenCounts {
            calls: self.calls,
            input_tokens: self.input_tokens,
            cache_read_tokens: self.cache_read_tokens,
            cache_write_tokens: self.cache_write_tokens,
            output_tokens: self.output_tokens,
            peak_context: self.peak_context,
            cost: self.price_with_mode(pricing, mode),
        }
    }
}

/// Compact summary of a session's turns retained in `summary_only` pill mode.
/// Zero historical `TurnRecord` arrays or `tool_names` heap allocations are held in RAM.
#[derive(Debug, Clone)]
pub struct SessionSummaryData {
    pub turns_count: usize,
    pub buckets: Box<[SummaryBucket]>,
    pub models: Box<[Arc<str>]>,
    pub primary_model: Arc<str>,
    pub first_time_utc: Option<DateTime<Utc>>,
    pub last_time_utc: Option<DateTime<Utc>>,
    pub active_duration_secs: u64,
    pub active_secs_raw: u64,
    pub ts_count: usize,
    pub compaction_count: u32,
    pub thinking_turns: u32,
    pub last_turn_archive_sig: Option<LastTurnArchiveSig>,
}

/// Returns a 1-element `Arc<[TurnRecord]>` containing only the final turn with an empty
/// tool span so `SessionInfo::latest_context()` works unchanged with zero heap allocs.
pub fn retain_latest_turn_for_summary(turns: &[TurnRecord]) -> Arc<[TurnRecord]> {
    let Some(&last) = turns.last() else {
        return Arc::from([]);
    };
    let mut slim = last;
    slim.clear_tools();
    Arc::from([slim])
}

/// Builds a compact `LastTurnArchiveSig` from a `TurnRecord` and its exact tool count.
#[inline]
pub fn last_turn_archive_sig_from(t: &TurnRecord, tools_len: usize) -> LastTurnArchiveSig {
    (
        t.output_tokens(),
        t.input_tokens(),
        t.cache_read_tokens(),
        t.cache_write_tokens(),
        t.cache_write_1h_tokens(),
        t.reasoning_tokens(),
        t.gen_secs(),
        t.thinking_chars(),
        tools_len,
        t.gen_ds(),
        t.native_cost_usd().map(|nc| (nc * 1_000_000.0).round() as u64),
        t.is_stream_decode_tps(),
    )
}

struct PendingEarlyBucketTurn {
    local_date: Option<NaiveDate>,
    model: Arc<str>,
    ctx_tier: u8,
    input_tokens: u64,
    cache_read_tokens: u64,
    cache_write_tokens: u64,
    cache_write_1h_tokens: u64,
    output_tokens: u64,
    peak_context: u64,
    native_cost_usd: Option<f64>,
}

/// Streaming O(1)-memory accumulator that builds `SessionSummaryData` in a single pass without
/// allocating a `Vec<TurnRecord>` or any `tool_names` slices.
#[derive(Default)]
pub struct SummaryAccumulator {
    turns_count: usize,
    buckets: Vec<SummaryBucket>,
    pending_early: Vec<PendingEarlyBucketTurn>,
    model_totals: Vec<(Arc<str>, bool, u64)>, // (model, all_checkpoint, total_tokens)
    last_real_model: Option<Arc<str>>,
    first_time_utc: Option<DateTime<Utc>>,
    last_time_utc: Option<DateTime<Utc>>,
    prev_ts_utc: Option<DateTime<Utc>>,
    ts_count: usize,
    active_secs_raw: u64,
    compaction_count: u32,
    thinking_turns: u32,
}

impl SummaryAccumulator {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn from_existing(existing: &SessionSummaryData) -> Self {
        let mut model_totals: Vec<(Arc<str>, bool, u64)> = Vec::new();
        for b in existing.buckets.iter() {
            let is_cp = is_compaction_model(&b.model);
            let tot = b
                .input_tokens
                .saturating_add(b.cache_read_tokens)
                .saturating_add(b.cache_write_tokens)
                .saturating_add(b.output_tokens);
            if let Some(entry) = model_totals.iter_mut().find(|(m, _, _)| m.as_ref() == b.model.as_ref()) {
                entry.1 &= is_cp;
                entry.2 = entry.2.saturating_add(tot);
            } else {
                model_totals.push((Arc::clone(&b.model), is_cp, tot));
            }
        }
        let last_real_model = existing
            .buckets
            .iter()
            .rev()
            .find(|b| !is_compaction_model(&b.price_model) && b.price_model.as_ref() != "unknown")
            .map(|b| Arc::clone(&b.price_model));
        Self {
            turns_count: existing.turns_count,
            buckets: existing.buckets.to_vec(),
            pending_early: Vec::new(),
            model_totals,
            last_real_model,
            first_time_utc: existing.first_time_utc,
            last_time_utc: existing.last_time_utc,
            prev_ts_utc: existing.last_time_utc,
            ts_count: existing.ts_count,
            active_secs_raw: existing.active_secs_raw,
            compaction_count: existing.compaction_count,
            thinking_turns: existing.thinking_turns,
        }
    }

    #[allow(clippy::too_many_arguments)]
    #[inline]
    fn add_to_bucket(
        buckets: &mut Vec<SummaryBucket>,
        local_date: Option<NaiveDate>,
        model: Arc<str>,
        price_model: Arc<str>,
        ctx_tier: u8,
        input_tokens: u64,
        cache_read_tokens: u64,
        cache_write_tokens: u64,
        cache_write_1h_tokens: u64,
        output_tokens: u64,
        peak_context: u64,
        native_cost_usd: Option<f64>,
    ) {
        let has_native_cost = native_cost_usd.is_some();
        let nc = native_cost_usd.unwrap_or(0.0);
        if let Some(b) = buckets.iter_mut().find(|b| {
            b.local_date == local_date
                && b.ctx_tier == ctx_tier
                && b.has_native_cost == has_native_cost
                && b.model.as_ref() == model.as_ref()
                && b.price_model.as_ref() == price_model.as_ref()
        }) {
            b.calls = b.calls.saturating_add(1);
            b.input_tokens = b.input_tokens.saturating_add(input_tokens);
            b.cache_read_tokens = b.cache_read_tokens.saturating_add(cache_read_tokens);
            b.cache_write_tokens = b.cache_write_tokens.saturating_add(cache_write_tokens);
            b.cache_write_1h_tokens = b.cache_write_1h_tokens.saturating_add(cache_write_1h_tokens);
            b.output_tokens = b.output_tokens.saturating_add(output_tokens);
            b.native_cost_usd += nc;
            if peak_context > b.peak_context {
                b.peak_context = peak_context;
            }
        } else {
            buckets.push(SummaryBucket {
                local_date,
                model,
                price_model,
                ctx_tier,
                has_native_cost,
                calls: 1,
                input_tokens,
                cache_read_tokens,
                cache_write_tokens,
                cache_write_1h_tokens,
                output_tokens,
                peak_context,
                native_cost_usd: nc,
            });
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn push_turn_fields(
        &mut self,
        timestamp_utc: Option<DateTime<Utc>>,
        model: Arc<str>,
        is_checkpoint: bool,
        input_tokens: u64,
        cache_read_tokens: u64,
        cache_write_tokens: u64,
        cache_write_1h_tokens: u64,
        output_tokens: u64,
        reasoning_tokens: u64,
        thinking_chars: u64,
        native_cost_usd: Option<f64>,
        tz_cache: &mut LocalTzCache,
    ) {
        self.turns_count += 1;
        if is_checkpoint {
            self.compaction_count = self.compaction_count.saturating_add(1);
        }
        if thinking_chars > 0 || reasoning_tokens > 0 {
            self.thinking_turns = self.thinking_turns.saturating_add(1);
        }

        let ctx = input_tokens
            .saturating_add(cache_read_tokens)
            .saturating_add(cache_write_tokens);
        let total_tok = ctx.saturating_add(output_tokens);
        if let Some(entry) = self
            .model_totals
            .iter_mut()
            .find(|(m, _, _)| m.as_ref() == model.as_ref())
        {
            entry.1 &= is_checkpoint;
            entry.2 = entry.2.saturating_add(total_tok);
        } else {
            self.model_totals
                .push((Arc::clone(&model), is_checkpoint, total_tok));
        }

        let local_date = timestamp_utc.map(|u| {
            self.ts_count += 1;
            if let Some(p) = self.prev_ts_utc {
                let delta = (u - p).num_seconds();
                if delta > 0 {
                    self.active_secs_raw =
                        self.active_secs_raw.saturating_add((delta as u64).min(600));
                }
            }
            self.prev_ts_utc = Some(u);
            self.first_time_utc = Some(match self.first_time_utc {
                Some(prev) if prev <= u => prev,
                _ => u,
            });
            self.last_time_utc = Some(match self.last_time_utc {
                Some(prev) if prev >= u => prev,
                _ => u,
            });
            tz_cache.to_local(u).date_naive()
        });

        let tier = ctx_tier_for(ctx);
        let cw_1h = cache_write_1h_tokens.min(cache_write_tokens);

        let is_real_named = !is_compaction_model(&model) && model.as_ref() != "unknown";
        if !is_checkpoint && is_real_named {
            self.last_real_model = Some(Arc::clone(&model));
            Self::add_to_bucket(
                &mut self.buckets,
                local_date,
                Arc::clone(&model),
                model,
                tier,
                input_tokens,
                cache_read_tokens,
                cache_write_tokens,
                cw_1h,
                output_tokens,
                ctx,
                native_cost_usd,
            );
        } else if is_real_named {
            Self::add_to_bucket(
                &mut self.buckets,
                local_date,
                Arc::clone(&model),
                model,
                tier,
                input_tokens,
                cache_read_tokens,
                cache_write_tokens,
                cw_1h,
                output_tokens,
                ctx,
                native_cost_usd,
            );
        } else if let Some(prev) = self.last_real_model.as_ref() {
            Self::add_to_bucket(
                &mut self.buckets,
                local_date,
                model,
                Arc::clone(prev),
                tier,
                input_tokens,
                cache_read_tokens,
                cache_write_tokens,
                cw_1h,
                output_tokens,
                ctx,
                native_cost_usd,
            );
        } else {
            self.pending_early.push(PendingEarlyBucketTurn {
                local_date,
                model,
                ctx_tier: tier,
                input_tokens,
                cache_read_tokens,
                cache_write_tokens,
                cache_write_1h_tokens: cw_1h,
                output_tokens,
                peak_context: ctx,
                native_cost_usd,
            });
        }
    }

    pub fn push_turn(&mut self, t: &TurnRecord, tz_cache: &mut LocalTzCache) {
        self.push_turn_fields(
            t.timestamp_utc(),
            t.model_arc(),
            t.is_checkpoint(),
            t.input_tokens(),
            t.cache_read_tokens(),
            t.cache_write_tokens(),
            t.cache_write_1h_tokens(),
            t.output_tokens(),
            t.reasoning_tokens(),
            t.thinking_chars(),
            t.native_cost_usd(),
            tz_cache,
        );
    }

    pub fn finish(mut self, last_turn_archive_sig: Option<LastTurnArchiveSig>) -> SessionSummaryData {
        // Compute dominant real model for any early checkpoint/unknown turns before first real model.
        let fallback_real: Option<Arc<str>> = self
            .model_totals
            .iter()
            .filter(|(m, all_cp, _)| !*all_cp && !is_compaction_model(m) && m.as_ref() != "unknown")
            .max_by(|(na, _, ta), (nb, _, tb)| ta.cmp(tb).then_with(|| na.as_ref().cmp(nb.as_ref())))
            .map(|(m, _, _)| Arc::clone(m));

        for p in self.pending_early.drain(..) {
            let price_model = fallback_real
                .as_ref()
                .map(Arc::clone)
                .unwrap_or_else(|| Arc::clone(&p.model));
            Self::add_to_bucket(
                &mut self.buckets,
                p.local_date,
                p.model,
                price_model,
                p.ctx_tier,
                p.input_tokens,
                p.cache_read_tokens,
                p.cache_write_tokens,
                p.cache_write_1h_tokens,
                p.output_tokens,
                p.peak_context,
                p.native_cost_usd,
            );
        }

        let primary_model = self
            .model_totals
            .iter()
            .max_by(|(na, cp_a, ta), (nb, cp_b, tb)| {
                cp_b.cmp(cp_a)
                    .then_with(|| ta.cmp(tb))
                    .then_with(|| na.as_ref().cmp(nb.as_ref()))
            })
            .map(|(m, _, _)| Arc::clone(m))
            .unwrap_or_else(|| intern_str("-"));

        let mut models: Vec<Arc<str>> = self.model_totals.into_iter().map(|(m, _, _)| m).collect();
        models.sort_unstable_by(|a, b| a.as_ref().cmp(b.as_ref()));

        let active_duration_secs = if self.ts_count == 0 {
            0
        } else if self.ts_count == 1 {
            15
        } else {
            self.active_secs_raw.max(15)
        };

        SessionSummaryData {
            turns_count: self.turns_count,
            buckets: self.buckets.into_boxed_slice(),
            models: models.into_boxed_slice(),
            primary_model,
            first_time_utc: self.first_time_utc,
            last_time_utc: self.last_time_utc,
            active_duration_secs,
            active_secs_raw: self.active_secs_raw,
            ts_count: self.ts_count,
            compaction_count: self.compaction_count,
            thinking_turns: self.thinking_turns,
            last_turn_archive_sig,
        }
    }
}

impl SessionSummaryData {
    /// Compresses a full `TurnRecord` slice into compact `SessionSummaryData` with exact
    /// active-duration handling (even if turn timestamps are out of order).
    pub fn from_turns(turns: &[TurnRecord], tz_cache: &mut LocalTzCache) -> Self {
        let mut acc = SummaryAccumulator::new();
        for t in turns {
            acc.push_turn(t, tz_cache);
        }
        let last_sig = turns
            .last()
            .map(|t| last_turn_archive_sig_from(t, t.tool_count()));
        let mut summary = acc.finish(last_sig);
        summary.active_duration_secs = crate::stats::compute_active_duration_secs(turns);
        summary
    }
}

/// Shared SIMD-accelerated JSON whitespace/string/value byte skippers used by both the AGY
/// byte-level transcript parser and `archive.rs` streaming raw-JSON pass-through merger.
#[inline]
pub(crate) fn skip_json_ws_bytes(b: &[u8], pos: &mut usize) {
    while *pos < b.len() {
        match b[*pos] {
            b' ' | b'\t' | b'\r' | b'\n' => *pos += 1,
            _ => break,
        }
    }
}

#[inline]
pub(crate) fn skip_json_string_bytes(b: &[u8], pos: &mut usize) -> Option<()> {
    if b.get(*pos) != Some(&b'"') {
        return None;
    }
    let mut i = *pos + 1;
    loop {
        let rel = memchr::memchr2(b'"', b'\\', &b[i..])?;
        i += rel;
        if b[i] == b'"' {
            *pos = i + 1;
            return Some(());
        }
        i += 1;
        let esc = *b.get(i)?;
        if esc == b'u' {
            if i + 5 > b.len() {
                return None;
            }
            i += 5;
        } else {
            i += 1;
        }
    }
}

/// Skips any well-balanced JSON value (`object`, `array`, `string`, `number`, `bool`, `null`).
/// Validates nesting up to depth 64 via a bitset stack; deeper or malformed values return `None`.
pub(crate) fn skip_json_value_bytes(b: &[u8], pos: &mut usize) -> Option<()> {
    skip_json_ws_bytes(b, pos);
    let first = *b.get(*pos)?;
    match first {
        b'"' => skip_json_string_bytes(b, pos),
        b'{' | b'[' => {
            let mut open_is_brace: u64 = if first == b'{' { 1 } else { 0 };
            let mut depth: u32 = 1;
            let mut i = *pos + 1;
            while i < b.len() {
                match b[i] {
                    b'"' => {
                        let mut p = i;
                        skip_json_string_bytes(b, &mut p)?;
                        i = p;
                    }
                    b'{' => {
                        if depth >= 64 {
                            return None;
                        }
                        open_is_brace |= 1u64 << depth;
                        depth += 1;
                        i += 1;
                    }
                    b'[' => {
                        if depth >= 64 {
                            return None;
                        }
                        open_is_brace &= !(1u64 << depth);
                        depth += 1;
                        i += 1;
                    }
                    b'}' => {
                        depth -= 1;
                        if ((open_is_brace >> depth) & 1) == 0 {
                            return None;
                        }
                        i += 1;
                        if depth == 0 {
                            *pos = i;
                            return Some(());
                        }
                    }
                    b']' => {
                        depth -= 1;
                        if ((open_is_brace >> depth) & 1) != 0 {
                            return None;
                        }
                        i += 1;
                        if depth == 0 {
                            *pos = i;
                            return Some(());
                        }
                    }
                    _ => i += 1,
                }
            }
            None
        }
        b't' if b[*pos..].starts_with(b"true") => {
            *pos += 4;
            Some(())
        }
        b'f' if b[*pos..].starts_with(b"false") => {
            *pos += 5;
            Some(())
        }
        b'n' if b[*pos..].starts_with(b"null") => {
            *pos += 4;
            Some(())
        }
        b'-' | b'0'..=b'9' => {
            let mut i = *pos + 1;
            while i < b.len()
                && matches!(
                    b[i],
                    b'0'..=b'9' | b'.' | b'e' | b'E' | b'+' | b'-'
                )
            {
                i += 1;
            }
            *pos = i;
            Some(())
        }
        _ => None,
    }
}

/// Unpriced session produced by a `SourceAdapter`. Pricing, cross-session subagent linking,
/// archive sync/backfill, and aggregation are handled centrally in `stats::IncrementalScanner`.
#[derive(Debug, Clone)]
pub struct ParsedSession {
    pub conversation_id: String,
    pub title: String,
    pub workspace: String,
    pub source: SourceKind,
    pub is_subagent: bool,
    pub parent_id: Option<String>,
    pub parent_title: String,
    pub turns: Arc<[TurnRecord]>,
    pub tool_pool: Arc<[StrId]>,
    /// Populated only in `summary_only` pill mode; when `Some`, `turns` contains at most the
    /// single latest turn (with empty tool span) for `latest_context()`.
    pub summary: Option<Arc<SessionSummaryData>>,
    pub last_file_mtime_utc: Option<DateTime<Utc>>,
    pub last_step_running: bool,
    pub is_running_hint: bool,
}

#[derive(Debug, Default)]
pub struct SourceScanResult {
    pub sessions: Vec<ParsedSession>,
    pub skipped_empty: usize,
    pub skipped_lines: usize,
    pub files_cached: usize,
    pub files_reparsed: usize,
    pub found_root: bool,
}

/// Result of polling a `SourceAdapter` for incremental changes.
pub enum AdapterPoll {
    /// Zero files reparsed, zero files added/removed, zero metadata/annotation changes.
    Unchanged {
        found_root: bool,
        files_cached: usize,
        skipped_empty: usize,
        skipped_lines: usize,
    },
    /// Targeted O(1) update for specific hinted sessions under this adapter; all other cached
    /// sessions in `IncrementalScanner` remain untouched.
    Delta {
        updated_sessions: Vec<ParsedSession>,
        removed_cids: Vec<String>,
        files_cached: usize,
        files_reparsed: usize,
        skipped_empty: usize,
        skipped_lines: usize,
    },
    /// At least one file or metadata entry changed (or first poll).
    Changed(SourceScanResult),
}

/// Adapter interface for a single local AI coding agent log root.
/// Implementations own their per-file `(mtime, size)` incremental cache and tail offsets.
pub trait SourceAdapter: Send {
    fn kind(&self) -> SourceKind;
    fn root(&self) -> &Path;
    fn scan(&mut self, scan_now_utc: DateTime<Utc>) -> SourceScanResult;

    /// Fast change check that skips constructing `Vec<ParsedSession>` when nothing on disk changed.
    fn poll_changes(&mut self, scan_now_utc: DateTime<Utc>) -> AdapterPoll {
        AdapterPoll::Changed(self.scan(scan_now_utc))
    }

    /// Targeted fast refresh for specific changed file paths reported by `ReadDirectoryChangesW`.
    /// Returns `Some(poll)` when all hinted paths were handled accurately, or `None` to fall back
    /// cleanly to a full `poll_changes()` sweep.
    fn poll_hinted(&mut self, _paths: &[PathBuf], _scan_now_utc: DateTime<Utc>) -> Option<AdapterPoll> {
        None
    }

    /// Temporarily releases the adapter's reference to `turns` for `cid` so `build_priced_session`
    /// can mutate `Arc<[TurnRecord]>` in place via `Arc::get_mut` with zero cloning.
    /// When this returns `true`, caller MUST subsequently call `restore_priced_turns(cid, priced)`.
    fn release_turns_for_pricing(&mut self, _cid: &str, _turns: &Arc<[TurnRecord]>) -> bool {
        false
    }

    /// Re-attaches the priced `Arc<[TurnRecord]>` after `release_turns_for_pricing` returned `true`.
    fn restore_priced_turns(&mut self, _cid: &str, _priced_turns: &Arc<[TurnRecord]>) {}

    /// Replaces the adapter's cached unpriced `Arc<[TurnRecord]>` with the scanner's priced
    /// `Arc<[TurnRecord]>` so adapter cache, scanner, and snapshot share ONE single allocation
    /// (eliminating dual turn-array retention).
    fn adopt_priced_turns(
        &mut self,
        _cid: &str,
        _old_turns: &Arc<[TurnRecord]>,
        _priced_turns: &Arc<[TurnRecord]>,
    ) {
    }

    /// Optional fallback metadata lookup `(title, workspace)` for a parent session ID that
    /// had zero parsed turns (e.g. Antigravity annotations/metadata cache or index files).
    fn lookup_session_hint(&mut self, _cid: &str) -> Option<(String, String)> {
        None
    }

    /// Enables or disables lightweight `summary_only` pill mode (no historical `TurnRecord`
    /// arrays or `tool_names` retained in RAM). Default `false`.
    fn set_summary_only(&mut self, _enabled: bool) {}

    /// On-demand full-turn loader for a single `cid` used during `archive.json` streaming flush
    /// when `summary_only` mode is active. Must enforce full `SafeFs` verification and MUST NOT
    /// retain historical turns in the adapter's persistent cache.
    fn load_full_session(&mut self, _cid: &str, _scan_now_utc: DateTime<Utc>) -> Option<ParsedSession> {
        None
    }

    /// Whitelisted subdirectories safe to watch with `ReadDirectoryChangesW`
    /// (avoids false wakeups from SQLite WAL/SHM or debug directories).
    fn watched_dirs(&self) -> Vec<PathBuf> {
        Vec::new()
    }

    /// Optional official quota snapshot extracted directly from this adapter's read-only logs
    /// (e.g., OpenAI Codex CLI `rate_limits` inside rollout JSONL files).
    fn latest_quota_snapshot(&self, _now_utc: DateTime<Utc>) -> Option<ProviderQuotaSnapshot> {
        None
    }
}

/// Case-insensitive (on Windows) path equality helper for matching watcher hints.
pub(crate) fn path_eq_platform(a: &Path, b: &Path) -> bool {
    #[cfg(windows)]
    {
        let sa = a.to_string_lossy();
        let sb = b.to_string_lossy();
        let ia = sa.bytes().map(|c| if c == b'/' { b'\\' } else { c.to_ascii_lowercase() });
        let ib = sb.bytes().map(|c| if c == b'/' { b'\\' } else { c.to_ascii_lowercase() });
        ia.eq(ib)
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

/// Strips `root` prefix from `path` (case- and slash-insensitive on Windows), returning the
/// relative component slice strings if `path` lies strictly inside `root`.
pub(crate) fn relative_components_under(root: &Path, path: &Path) -> Option<Vec<String>> {
    let root_comps: Vec<String> = root
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    let path_comps: Vec<String> = path
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    if path_comps.len() <= root_comps.len() {
        return None;
    }
    for (rc, pc) in root_comps.iter().zip(path_comps.iter()) {
        let same = if cfg!(windows) {
            rc.eq_ignore_ascii_case(pc)
        } else {
            rc == pc
        };
        if !same {
            return None;
        }
    }
    Some(path_comps[root_comps.len()..].to_vec())
}

/// Filter selecting which agent families `discover_default_sources` scans.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceDiscoveryFilter {
    All,
    AgyOnly,
    Families(Vec<AgentFamily>),
}

impl SourceDiscoveryFilter {
    pub fn allows(&self, family: AgentFamily) -> bool {
        match self {
            SourceDiscoveryFilter::All => true,
            SourceDiscoveryFilter::AgyOnly => family == AgentFamily::Antigravity,
            SourceDiscoveryFilter::Families(list) => list.contains(&family),
        }
    }

    /// Parses a comma-separated CLI `--agents` spec (`all`, `agy`, `claude`, `codex`, `gemini`).
    pub fn parse_csv(spec: &str) -> Option<Self> {
        let trimmed = spec.trim();
        if trimmed.is_empty() {
            return None;
        }
        if trimmed.eq_ignore_ascii_case("all") {
            return Some(SourceDiscoveryFilter::All);
        }
        let mut families = Vec::new();
        for part in trimmed.split(',') {
            if let Some(f) = AgentFamily::from_str_loose(part) {
                if !families.contains(&f) {
                    families.push(f);
                }
            }
        }
        if families.is_empty() {
            None
        } else {
            Some(SourceDiscoveryFilter::Families(families))
        }
    }
}

fn user_home_dir() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

pub fn default_antigravity_cli_dir() -> PathBuf {
    match user_home_dir() {
        Some(home) => home.join(".gemini").join("antigravity-cli"),
        None => PathBuf::from(".gemini").join("antigravity-cli"),
    }
}

fn push_unique_source(out: &mut Vec<(SourceKind, PathBuf)>, kind: SourceKind, path: PathBuf) {
    let key = path.to_string_lossy().to_ascii_lowercase();
    if !out
        .iter()
        .any(|(k, p)| *k == kind && p.to_string_lossy().to_ascii_lowercase() == key)
    {
        out.push((kind, path));
    }
}

pub(crate) fn non_symlink_dir(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|m| !m.file_type().is_symlink() && m.is_dir())
        .unwrap_or(false)
}

/// Discovers installed local Tier-1 pure-text agent roots (strictly read-only directory checks).
pub fn discover_default_sources(filter: &SourceDiscoveryFilter) -> Vec<(SourceKind, PathBuf)> {
    let mut out = Vec::new();
    let home = user_home_dir();

    // 1. Antigravity family (CLI / 2.0 App / IDE under ~/.gemini/antigravity*)
    if filter.allows(AgentFamily::Antigravity) {
        let gemini_base = home
            .as_ref()
            .map(|h| h.join(".gemini"))
            .unwrap_or_else(|| PathBuf::from(".gemini"));
        let agy_candidates = [
            (SourceKind::Cli, gemini_base.join("antigravity-cli")),
            (SourceKind::App, gemini_base.join("antigravity")),
            (SourceKind::Ide, gemini_base.join("antigravity-ide")),
        ];
        for (kind, dir) in agy_candidates {
            if non_symlink_dir(&dir) && non_symlink_dir(&dir.join("brain")) {
                push_unique_source(&mut out, kind, dir);
            }
        }
    }

    // 2. Claude Code ($CLAUDE_CONFIG_DIR comma-separated, else ~/.claude and ~/.config/claude)
    if filter.allows(AgentFamily::ClaudeCode) {
        let mut candidates = Vec::new();
        if let Ok(raw) = std::env::var("CLAUDE_CONFIG_DIR") {
            for part in raw.split(',') {
                let t = part.trim();
                if !t.is_empty() {
                    candidates.push(PathBuf::from(t));
                }
            }
        }
        if candidates.is_empty() {
            if let Some(h) = &home {
                candidates.push(h.join(".claude"));
                candidates.push(h.join(".config").join("claude"));
            }
        }
        for dir in candidates {
            if non_symlink_dir(&dir) && non_symlink_dir(&dir.join("projects")) {
                push_unique_source(&mut out, SourceKind::ClaudeCode, dir);
            }
        }
    }

    // 3. OpenAI Codex CLI ($CODEX_HOME, else ~/.codex; pure-text rollouts only, never SQLite)
    if filter.allows(AgentFamily::Codex) {
        let codex_root = std::env::var_os("CODEX_HOME")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .or_else(|| home.as_ref().map(|h| h.join(".codex")));
        if let Some(dir) = codex_root {
            if non_symlink_dir(&dir)
                && (non_symlink_dir(&dir.join("sessions"))
                    || non_symlink_dir(&dir.join("archived_sessions")))
            {
                push_unique_source(&mut out, SourceKind::Codex, dir);
            }
        }
    }

    // 4. xAI Grok Build ($GROK_HOME, else ~/.grok; pure-text usage.json/summary.json/events.jsonl only, never SQLite)
    if filter.allows(AgentFamily::GrokBuild) {
        let grok_root = std::env::var_os("GROK_HOME")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .or_else(|| home.as_ref().map(|h| h.join(".grok")));
        if let Some(dir) = grok_root {
            if non_symlink_dir(&dir) && non_symlink_dir(&dir.join("sessions")) {
                push_unique_source(&mut out, SourceKind::GrokBuild, dir);
            }
        }
    }

    // 5. Gemini CLI ($GEMINI_CLI_HOME checking <root>/tmp and <root>/.gemini/tmp, else ~/.gemini; enterprise/API-key/legacy compat)
    if filter.allows(AgentFamily::GeminiCli) {
        let mut candidates = Vec::new();
        if let Some(raw) = std::env::var_os("GEMINI_CLI_HOME").filter(|s| !s.is_empty()) {
            let root = PathBuf::from(raw);
            if non_symlink_dir(&root) && non_symlink_dir(&root.join("tmp")) {
                candidates.push(root);
            } else if non_symlink_dir(&root)
                && non_symlink_dir(&root.join(".gemini"))
                && non_symlink_dir(&root.join(".gemini").join("tmp"))
            {
                candidates.push(root.join(".gemini"));
            }
        } else if let Some(h) = &home {
            let root = h.join(".gemini");
            if non_symlink_dir(&root) && non_symlink_dir(&root.join("tmp")) {
                candidates.push(root);
            }
        }
        for dir in candidates {
            push_unique_source(&mut out, SourceKind::GeminiCli, dir);
        }
    }

    // Preserve legacy empty-host fallback when Antigravity is allowed and no live roots exist yet.
    if out.is_empty() && filter.allows(AgentFamily::Antigravity) {
        out.push((SourceKind::Cli, default_antigravity_cli_dir()));
    }

    out
}

/// Discovers only Antigravity family directories (used by `agy-statusline.exe` for <10ms cold runs).
pub fn discover_antigravity_sources() -> Vec<(SourceKind, PathBuf)> {
    discover_default_sources(&SourceDiscoveryFilter::AgyOnly)
}

/// Instantiates the matching strictly read-only `SourceAdapter` for `(kind, root)`.
pub fn build_adapter(kind: SourceKind, root: PathBuf) -> Box<dyn SourceAdapter> {
    match kind {
        SourceKind::Cli | SourceKind::App | SourceKind::Ide | SourceKind::Custom => {
            Box::new(antigravity::AntigravityAdapter::new(kind, root))
        }
        SourceKind::ClaudeCode => Box::new(claude_code::ClaudeCodeAdapter::new(root)),
        SourceKind::Codex => Box::new(codex::CodexAdapter::new(root)),
        SourceKind::GrokBuild => Box::new(grok_build::GrokBuildAdapter::new(root)),
        SourceKind::GeminiCli => Box::new(gemini_cli::GeminiCliAdapter::new(root)),
    }
}

// ---------- Zero-DOM Serde Deserialization Primitives ----------

/// Zero-allocation JSON object key when deserializing from `&[u8]` / `&str`, falling back to
/// `Cow::Owned` only when a key contains JSON escape sequences or streams from `BufReader`.
pub(crate) struct KeyStr<'de>(pub Cow<'de, str>);

impl<'de> Deserialize<'de> for KeyStr<'de> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = KeyStr<'de>;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a JSON object key")
            }
            fn visit_borrowed_str<E>(self, v: &'de str) -> Result<Self::Value, E> {
                Ok(KeyStr(Cow::Borrowed(v)))
            }
            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
                Ok(KeyStr(Cow::Owned(v.to_string())))
            }
            fn visit_string<E>(self, v: String) -> Result<Self::Value, E> {
                Ok(KeyStr(Cow::Owned(v)))
            }
        }
        deserializer.deserialize_str(V)
    }
}

/// Lossy `u64` deserializer matching `val_to_u64` semantics without allocating a `Value` DOM.
/// Accepts integers, floats, numeric strings, and gracefully ignores null/unexpected JSON types.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct FlexU64(pub u64);

impl<'de> Deserialize<'de> for FlexU64 {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct FlexU64Visitor;
        impl<'de> Visitor<'de> for FlexU64Visitor {
            type Value = FlexU64;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("non-negative number or numeric string")
            }
            fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E> {
                Ok(FlexU64(v))
            }
            fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E> {
                Ok(FlexU64(if v > 0 { v as u64 } else { 0 }))
            }
            fn visit_f64<E>(self, v: f64) -> Result<Self::Value, E> {
                Ok(FlexU64(if v.is_finite() && v > 0.0 { v as u64 } else { 0 }))
            }
            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
                Ok(FlexU64(v.trim().parse::<u64>().unwrap_or(0)))
            }
            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(FlexU64(0))
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(FlexU64(0))
            }
            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(FlexU64(0))
            }
            fn visit_some<D: Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
                FlexU64::deserialize(d)
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(FlexU64(0))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(FlexU64(0))
            }
        }
        deserializer.deserialize_any(FlexU64Visitor)
    }
}

/// Optional `u64` distinguishing `null` from a present non-null value (matches `map.get(k).map(|v| !v.is_null())`).
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct OptFlexU64(pub Option<u64>);

impl<'de> Deserialize<'de> for OptFlexU64 {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct OptFlexU64Visitor;
        impl<'de> Visitor<'de> for OptFlexU64Visitor {
            type Value = OptFlexU64;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("optional non-negative number")
            }
            fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E> {
                Ok(OptFlexU64(Some(v)))
            }
            fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E> {
                Ok(OptFlexU64(Some(if v > 0 { v as u64 } else { 0 })))
            }
            fn visit_f64<E>(self, v: f64) -> Result<Self::Value, E> {
                Ok(OptFlexU64(Some(if v.is_finite() && v > 0.0 {
                    v as u64
                } else {
                    0
                })))
            }
            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
                Ok(OptFlexU64(Some(v.trim().parse::<u64>().unwrap_or(0))))
            }
            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(OptFlexU64(Some(0)))
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(OptFlexU64(None))
            }
            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(OptFlexU64(None))
            }
            fn visit_some<D: Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
                OptFlexU64::deserialize(d)
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(OptFlexU64(Some(0)))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(OptFlexU64(Some(0)))
            }
        }
        deserializer.deserialize_any(OptFlexU64Visitor)
    }
}

/// Lossy `i64` deserializer ignoring null/unexpected types.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct OptFlexI64(pub Option<i64>);

impl<'de> Deserialize<'de> for OptFlexI64 {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = OptFlexI64;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("optional i64")
            }
            fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E> {
                Ok(OptFlexI64(Some(v)))
            }
            fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E> {
                Ok(OptFlexI64(i64::try_from(v).ok()))
            }
            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                Ok(OptFlexI64(None))
            }
            fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
                Ok(OptFlexI64(None))
            }
            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(OptFlexI64(None))
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(OptFlexI64(None))
            }
            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(OptFlexI64(None))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(OptFlexI64(None))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(OptFlexI64(None))
            }
        }
        deserializer.deserialize_any(V)
    }
}

/// Lossy non-negative finite `f64` deserializer ignoring null/negative/NaN/unexpected types.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct OptFlexF64(pub Option<f64>);

impl<'de> Deserialize<'de> for OptFlexF64 {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = OptFlexF64;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("optional non-negative f64")
            }
            fn visit_f64<E>(self, v: f64) -> Result<Self::Value, E> {
                Ok(OptFlexF64((v.is_finite() && v >= 0.0).then_some(v)))
            }
            fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E> {
                Ok(OptFlexF64(Some(v as f64)))
            }
            fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E> {
                Ok(OptFlexF64((v >= 0).then_some(v as f64)))
            }
            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
                let parsed = v
                    .trim()
                    .parse::<f64>()
                    .ok()
                    .filter(|x| x.is_finite() && *x >= 0.0);
                Ok(OptFlexF64(parsed))
            }
            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(OptFlexF64(None))
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(OptFlexF64(None))
            }
            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(OptFlexF64(None))
            }
            fn visit_some<D: Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
                OptFlexF64::deserialize(d)
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(OptFlexF64(None))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(OptFlexF64(None))
            }
        }
        deserializer.deserialize_any(V)
    }
}

/// Lossy `bool` deserializer ignoring non-bool values.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct OptFlexBool(pub Option<bool>);

impl<'de> Deserialize<'de> for OptFlexBool {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = OptFlexBool;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("optional bool")
            }
            fn visit_bool<E>(self, v: bool) -> Result<Self::Value, E> {
                Ok(OptFlexBool(Some(v)))
            }
            fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
                Ok(OptFlexBool(None))
            }
            fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
                Ok(OptFlexBool(None))
            }
            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                Ok(OptFlexBool(None))
            }
            fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
                Ok(OptFlexBool(None))
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(OptFlexBool(None))
            }
            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(OptFlexBool(None))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(OptFlexBool(None))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(OptFlexBool(None))
            }
        }
        deserializer.deserialize_any(V)
    }
}

/// Lossy `String` deserializer returning `None` for non-string JSON values without failing.
#[derive(Debug, Clone, Default)]
pub(crate) struct OptFlexString(pub Option<String>);

impl<'de> Deserialize<'de> for OptFlexString {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = OptFlexString;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("optional string")
            }
            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
                Ok(OptFlexString(Some(v.to_string())))
            }
            fn visit_string<E>(self, v: String) -> Result<Self::Value, E> {
                Ok(OptFlexString(Some(v)))
            }
            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(OptFlexString(None))
            }
            fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
                Ok(OptFlexString(None))
            }
            fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
                Ok(OptFlexString(None))
            }
            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                Ok(OptFlexString(None))
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(OptFlexString(None))
            }
            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(OptFlexString(None))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(OptFlexString(None))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(OptFlexString(None))
            }
        }
        deserializer.deserialize_any(V)
    }
}

/// Zero-allocation character counter for large string fields like `thinking`.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct CharCount(pub u64);

impl<'de> Deserialize<'de> for CharCount {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = CharCount;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("string to count characters")
            }
            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
                Ok(CharCount(v.chars().count() as u64))
            }
            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(CharCount(0))
            }
            fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
                Ok(CharCount(0))
            }
            fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
                Ok(CharCount(0))
            }
            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                Ok(CharCount(0))
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(CharCount(0))
            }
            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(CharCount(0))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(CharCount(0))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(CharCount(0))
            }
        }
        deserializer.deserialize_any(V)
    }
}

/// Lossy UTC timestamp deserializer accepting RFC3339 strings or Unix s/ms numbers without DOM.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct FlexTimestamp(pub Option<DateTime<Utc>>);

impl<'de> Deserialize<'de> for FlexTimestamp {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = FlexTimestamp;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("RFC3339 string or Unix timestamp")
            }
            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
                Ok(FlexTimestamp(parse_rfc3339_utc(v)))
            }
            fn visit_i64<E>(self, i: i64) -> Result<Self::Value, E> {
                let dt = if i.abs() >= 1_000_000_000_000 {
                    DateTime::from_timestamp_millis(i)
                } else {
                    DateTime::from_timestamp(i, 0)
                };
                Ok(FlexTimestamp(dt))
            }
            fn visit_u64<E: de::Error>(self, u: u64) -> Result<Self::Value, E> {
                match i64::try_from(u) {
                    Ok(i) => self.visit_i64(i),
                    Err(_) => Ok(FlexTimestamp(None)),
                }
            }
            fn visit_f64<E>(self, f: f64) -> Result<Self::Value, E> {
                if !f.is_finite() {
                    return Ok(FlexTimestamp(None));
                }
                let secs = if f.abs() >= 1e12 { f / 1000.0 } else { f };
                let whole = secs.floor() as i64;
                let nanos = ((secs - whole as f64) * 1e9).clamp(0.0, 999_999_999.0) as u32;
                Ok(FlexTimestamp(DateTime::from_timestamp(whole, nanos)))
            }
            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(FlexTimestamp(None))
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(FlexTimestamp(None))
            }
            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(FlexTimestamp(None))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(FlexTimestamp(None))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(FlexTimestamp(None))
            }
        }
        deserializer.deserialize_any(V)
    }
}

/// Lossy interned `StrId` deserializer (returns `None` on non-string or empty/whitespace-only).
pub(crate) fn deserialize_trimmed_interned_id<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<StrId>, D::Error> {
    struct V;
    impl<'de> Visitor<'de> for V {
        type Value = Option<StrId>;
        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str("optional string")
        }
        fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
            let t = v.trim();
            if t.is_empty() {
                Ok(None)
            } else {
                Ok(Some(intern_str_id(t)))
            }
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
        fn visit_unit<E>(self) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_none<E>(self) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            while seq.next_element::<IgnoredAny>()?.is_some() {}
            Ok(None)
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
            Ok(None)
        }
    }
    deserializer.deserialize_any(V)
}

/// Wrapper for `de::DeserializeSeed` that borrows `&str` to parse into `Option<StrId>`.
pub(crate) struct InternedStrIdSeed;
impl<'de> de::DeserializeSeed<'de> for InternedStrIdSeed {
    type Value = Option<StrId>;
    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserialize_trimmed_interned_id(deserializer)
    }
}

// ---------- Shared Parsing & Telemetry Helpers ----------

/// Computes a lightweight "active/running" hint from already-read transcript status and file mtime.
/// Never reads additional files outside the strict per-agent whitelist.
pub fn compute_running_hint(
    last_step_running: bool,
    file_mtime_utc: Option<DateTime<Utc>>,
    now_utc: DateTime<Utc>,
) -> bool {
    let Some(mtime) = file_mtime_utc else {
        return false;
    };
    let age = (now_utc - mtime).num_seconds();
    if age < -60 {
        return false;
    }
    let age = age.max(0);
    (last_step_running && age <= RUNNING_STEP_STALE_SECS) || age <= ACTIVE_MTIME_WINDOW_SECS
}

/// Collapses whitespace into single spaces and truncates to `max_chars` with early-exit so
/// multi-kilobyte prompts never allocate more than `max_chars` characters.
pub fn clean_single_line(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let mut out = String::with_capacity(text.len().min(max_chars.saturating_mul(3) + 4));
    let mut prev_space = true;
    let mut char_count = 0usize;
    let mut truncated = false;
    let mut pending_space = false;

    for ch in text.chars() {
        if ch.is_whitespace() {
            if !prev_space {
                pending_space = true;
                prev_space = true;
            }
        } else {
            if pending_space {
                if char_count >= max_chars {
                    truncated = true;
                    break;
                }
                out.push(' ');
                char_count += 1;
                pending_space = false;
            }
            if char_count >= max_chars {
                truncated = true;
                break;
            }
            out.push(ch);
            char_count += 1;
            prev_space = false;
        }
    }

    if truncated {
        let keep = max_chars.saturating_sub(1);
        let mut cut: String = out.chars().take(keep).collect();
        cut.push('…');
        cut
    } else {
        out
    }
}

pub fn val_to_u64(val: Option<&Value>) -> u64 {
    match val {
        Some(Value::Number(n)) => n
            .as_u64()
            .or_else(|| n.as_f64().map(|f| f.max(0.0) as u64))
            .unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse::<u64>().unwrap_or(0),
        _ => 0,
    }
}

#[inline]
fn parse_2_digits(b: &[u8], i: usize) -> Option<u32> {
    let d0 = b[i].wrapping_sub(b'0');
    let d1 = b[i + 1].wrapping_sub(b'0');
    if d0 < 10 && d1 < 10 {
        Some((d0 as u32) * 10 + (d1 as u32))
    } else {
        None
    }
}

#[inline]
fn parse_4_digits(b: &[u8], i: usize) -> Option<i32> {
    let hi = parse_2_digits(b, i)?;
    let lo = parse_2_digits(b, i + 2)?;
    Some((hi * 100 + lo) as i32)
}

/// Fast byte-level RFC3339 parser for standard `YYYY-MM-DDTHH:MM:SS[.frac](Z|±HH:MM)` timestamps,
/// falling back to `chrono::DateTime::parse_from_rfc3339` for any exotic/edge-case syntax.
#[inline]
pub(crate) fn parse_rfc3339_utc_bytes(raw: &[u8]) -> Option<DateTime<Utc>> {
    // Trim leading/trailing ASCII whitespace without allocating.
    let mut start = 0usize;
    let mut end = raw.len();
    while start < end && raw[start].is_ascii_whitespace() {
        start += 1;
    }
    while end > start && raw[end - 1].is_ascii_whitespace() {
        end -= 1;
    }
    let b = &raw[start..end];

    if b.len() >= 20
        && b[4] == b'-'
        && b[7] == b'-'
        && (b[10] == b'T' || b[10] == b't' || b[10] == b' ')
        && b[13] == b':'
        && b[16] == b':'
    {
        if let (Some(y), Some(mo), Some(d), Some(h), Some(mi), Some(se)) = (
            parse_4_digits(b, 0),
            parse_2_digits(b, 5),
            parse_2_digits(b, 8),
            parse_2_digits(b, 11),
            parse_2_digits(b, 14),
            parse_2_digits(b, 17),
        ) {
            // Defer leap-second `se == 60` cleanly to chrono.
            if se < 60 {
                let mut idx = 19usize;
                let mut nanos = 0u32;
                let mut frac_ok = true;
                if idx < b.len() && b[idx] == b'.' {
                    idx += 1;
                    let frac_start = idx;
                    let mut scale = 100_000_000u32;
                    while idx < b.len() && b[idx].is_ascii_digit() {
                        if scale > 0 {
                            nanos += ((b[idx] - b'0') as u32) * scale;
                            scale /= 10;
                        }
                        idx += 1;
                    }
                    // Require at least 1 fractional digit and <= 9 digits on fast path.
                    if idx == frac_start || (idx - frac_start) > 9 {
                        frac_ok = false;
                    }
                }
                if frac_ok {
                    if idx + 1 == b.len() && (b[idx] == b'Z' || b[idx] == b'z') {
                        if let Some(ndt) = NaiveDate::from_ymd_opt(y, mo, d)
                            .and_then(|nd| nd.and_hms_nano_opt(h, mi, se, nanos))
                        {
                            return Some(Utc.from_utc_datetime(&ndt));
                        }
                    } else if idx + 6 == b.len()
                        && (b[idx] == b'+' || b[idx] == b'-')
                        && b[idx + 3] == b':'
                    {
                        if let (Some(oh), Some(om)) =
                            (parse_2_digits(b, idx + 1), parse_2_digits(b, idx + 4))
                        {
                            if oh < 24 && om < 60 {
                                let offset_secs = (oh * 3600 + om * 60) as i32;
                                let signed = if b[idx] == b'-' {
                                    -offset_secs
                                } else {
                                    offset_secs
                                };
                                if let (Some(off), Some(ndt)) = (
                                    FixedOffset::east_opt(signed),
                                    NaiveDate::from_ymd_opt(y, mo, d)
                                        .and_then(|nd| nd.and_hms_nano_opt(h, mi, se, nanos)),
                                ) {
                                    if let Some(dt) = off.from_local_datetime(&ndt).single() {
                                        return Some(dt.with_timezone(&Utc));
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    std::str::from_utf8(b)
        .ok()
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.with_timezone(&Utc))
}

pub fn parse_rfc3339_utc(s: &str) -> Option<DateTime<Utc>> {
    parse_rfc3339_utc_bytes(s.as_bytes())
}

/// Parses an RFC3339 string or numeric Unix timestamp (seconds or milliseconds) into `DateTime<Utc>`.
pub fn parse_timestamp_utc(val: Option<&Value>) -> Option<DateTime<Utc>> {
    match val? {
        Value::String(s) => parse_rfc3339_utc(s),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                if i.abs() >= 1_000_000_000_000 {
                    DateTime::from_timestamp_millis(i)
                } else {
                    DateTime::from_timestamp(i, 0)
                }
            } else if let Some(f) = n.as_f64().filter(|v| v.is_finite()) {
                let secs = if f.abs() >= 1e12 { f / 1000.0 } else { f };
                let whole = secs.floor() as i64;
                let nanos = ((secs - whole as f64) * 1e9).clamp(0.0, 999_999_999.0) as u32;
                DateTime::from_timestamp(whole, nanos)
            } else {
                None
            }
        }
        _ => None,
    }
}

pub fn is_uuid_like(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 36 {
        return false;
    }
    for (i, &ch) in b.iter().enumerate() {
        if matches!(i, 8 | 13 | 18 | 23) {
            if ch != b'-' {
                return false;
            }
        } else if !ch.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

pub fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

pub fn decode_file_uri(uri: &str) -> String {
    let raw = if let Some(rest) = uri.strip_prefix("file:///") {
        rest
    } else if let Some(rest) = uri.strip_prefix("file://") {
        rest
    } else {
        return uri.to_string();
    };
    let bytes = raw.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h1), Some(h2)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                decoded.push((h1 << 4) | h2);
                i += 3;
                continue;
            }
        }
        decoded.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

#[cfg(test)]
mod tests {
    #[test]
    fn rejecting_open_handle_evicts_cold_and_warm_paths() {
        let path = std::env::current_exe().unwrap();
        let mut safe = SafeFs::new(path.parent().unwrap().to_owned());
        for cold in [true, false] {
            safe.is_safe_regular_file(&path).unwrap();
            assert!(safe.open_for_read_with(&path, cold, |_, _| false).is_none());
            assert!(!safe.verified_paths.contains(&path));
        }
    }
    use super::*;
    use serde_json::json;

    #[test]
    fn test_safe_fs_rejects_outside_paths_and_reads_inside_files() {
        let base = std::env::temp_dir().join(format!("agy_gauge_safefs_{}", std::process::id()));
        let outside =
            std::env::temp_dir().join(format!("agy_gauge_outside_{}.txt", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let inside = base.join("ok.txt");
        fs::write(&inside, "hello").unwrap();
        fs::write(&outside, "secret").unwrap();

        let mut sfs = SafeFs::new(base.clone());
        let (sig, text) = sfs.read_to_string_limited(&inside, 64).expect("inside read");
        assert_eq!(text, "hello");
        assert_eq!(sig.len, 5);
        assert!(sfs.is_safe_regular_file(&outside).is_none());
        assert!(sfs.stat_verified_file(&outside).is_none());
        // Verify fast 1-syscall stat_verified_file matches std symlink_metadata bit-for-bit!
        let fast_sig = sfs.stat_verified_file(&inside).expect("verified fast stat");
        let std_meta = fs::symlink_metadata(&inside).unwrap();
        let std_sig = file_sig_from_meta(&std_meta).unwrap();
        assert_eq!(fast_sig, std_sig);
        assert!(sfs.is_safe_dir(&base));
        // Second call hits verified_dirs cache cleanly
        assert!(sfs.is_safe_dir(&base));

        // Eviction when file disappears
        fs::remove_file(&inside).unwrap();
        assert!(sfs.stat_verified_file(&inside).is_none());
        assert!(!sfs.is_verified_file(&inside));

        let _ = fs::remove_dir_all(&base);
        let _ = fs::remove_file(&outside);
    }

    #[test]
    fn test_discovery_filter_parse_csv_and_timestamp_helpers() {
        assert_eq!(
            SourceDiscoveryFilter::parse_csv("all"),
            Some(SourceDiscoveryFilter::All)
        );
        let f = SourceDiscoveryFilter::parse_csv("claude, codex, claude-code").unwrap();
        assert!(f.allows(AgentFamily::ClaudeCode));
        assert!(f.allows(AgentFamily::Codex));
        assert!(!f.allows(AgentFamily::Antigravity));
        assert!(!f.allows(AgentFamily::GeminiCli));
        assert!(SourceDiscoveryFilter::parse_csv("unknown-agent").is_none());

        let t_iso = parse_timestamp_utc(Some(&json!("2026-11-24T10:00:00Z"))).unwrap();
        let t_ms = parse_timestamp_utc(Some(&json!(t_iso.timestamp_millis()))).unwrap();
        assert_eq!(t_iso, t_ms);
        assert!(is_uuid_like("8c1095e2-1558-4a06-bfde-446204f978aa"));
        assert!(!is_uuid_like("not-a-uuid"));
        assert_eq!(clean_single_line("  hello\n\t world  ", 20), "hello world");
        assert_eq!(clean_single_line("abcdef", 4), "abc…");
        assert_eq!(clean_single_line("abc   ", 3), "abc");
    }

    #[test]
    fn test_single_open_handle_verification_and_rfc3339_fast_parity() {
        let base = std::env::temp_dir().join(format!("agy_gauge_handle_ver_{}", std::process::id()));
        let outside = std::env::temp_dir()
            .join(format!("agy_gauge_handle_outside_{}.txt", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("sub")).unwrap();
        let inside = base.join("sub").join("log.jsonl");
        fs::write(&inside, "line1\n").unwrap();
        fs::write(&outside, "secret\n").unwrap();

        let canon_root = fs::canonicalize(&base).unwrap();
        // Regular file inside root passes single-open handle verification.
        let (sig, mut fh) = open_and_verify_file_under_canon_root(&inside, &canon_root)
            .expect("inside file must pass single-open verification");
        assert_eq!(sig.len, 6);
        let mut s = String::new();
        fh.read_to_string(&mut s).unwrap();
        assert_eq!(s, "line1\n");

        // External file, parent traversal, and directory must all be rejected.
        assert!(open_and_verify_file_under_canon_root(&outside, &canon_root).is_none());
        let traversal = base.join("sub").join("..").join("..").join(outside.file_name().unwrap());
        assert!(open_and_verify_file_under_canon_root(&traversal, &canon_root).is_none());
        assert!(open_and_verify_file_under_canon_root(&base.join("sub"), &canon_root).is_none());

        // Fast RFC3339 parser must match chrono::DateTime::parse_from_rfc3339 bit-for-bit.
        let cases = [
            "2026-11-28T12:15:20Z",
            "2026-11-28T12:15:20.5Z",
            "2026-11-28T12:15:20.123456Z",
            "2026-11-28T12:15:20.123456789Z",
            "2026-11-28T12:15:20.123456789123Z",
            "2026-11-28T20:15:20+08:00",
            "2026-11-28T06:45:20.250-05:30",
            "  2026-11-28t12:15:20z  ",
            "2026-02-29T00:00:00Z", // invalid non-leap date
            "not-a-timestamp",
            "",
        ];
        for raw in cases {
            let expected = DateTime::parse_from_rfc3339(raw.trim())
                .ok()
                .map(|dt| dt.with_timezone(&Utc));
            assert_eq!(parse_rfc3339_utc(raw), expected, "mismatch for {raw:?}");
        }

        let _ = fs::remove_dir_all(&base);
        let _ = fs::remove_file(&outside);
    }
}
