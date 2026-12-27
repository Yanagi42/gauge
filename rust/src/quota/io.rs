//! Atomic file I/O helpers, companion path resolution, and countdown formatting.

use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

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

    let tmp_w: Vec<u16> = tmp
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let dst_w: Vec<u16> = dst
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let ok = unsafe {
        MoveFileExW(
            PCWSTR(tmp_w.as_ptr()),
            PCWSTR(dst_w.as_ptr()),
            MOVEFILE_REPLACE_EXISTING,
        )
    };
    ok.map_err(|e| format!("覆盖保存失败: {e}"))
}

#[cfg(not(windows))]
fn atomic_replace_file(tmp: &Path, dst: &Path) -> Result<(), String> {
    fs::rename(tmp, dst).map_err(|e| e.to_string())
}

/// Streams content into a temp file and atomically replaces `path` (never touches agent dirs).
pub fn atomic_write_file_with<F>(path: &Path, sync: bool, write_fn: F) -> Result<(), String>
where
    F: FnOnce(&mut BufWriter<File>) -> Result<(), String>,
{
    atomic_write_with_hooks(path, sync, write_fn, File::sync_all, atomic_replace_file)
}

fn atomic_write_with_hooks(
    path: &Path,
    sync: bool,
    write_fn: impl FnOnce(&mut BufWriter<File>) -> Result<(), String>,
    sync_file: impl FnOnce(&File) -> std::io::Result<()>,
    replace: impl FnOnce(&Path, &Path) -> Result<(), String>,
) -> Result<(), String> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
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
    let (tmp, file) = loop {
        let mut name = path.file_name().ok_or("missing file name")?.to_owned();
        name.push(format!(".tmp.{}.{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        let tmp = path.with_file_name(name);
        match File::create_new(&tmp) {
            Ok(file) => break (tmp, file),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.to_string()),
        }
    };
    let result = (|| {
        let mut bw = BufWriter::with_capacity(64 * 1024, file);
        write_fn(&mut bw)?;
        let inner = bw.into_inner().map_err(|e| e.to_string())?;
        if sync {
            sync_file(&inner).map_err(|e| e.to_string())?;
        }
        drop(inner);
        replace(&tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}

/// Atomic file write in the application's own directory (never touches `~/.gemini`).
pub fn atomic_write_json(path: &Path, text: &str) -> Result<(), String> {
    atomic_write_file_with(path, true, |w| {
        w.write_all(text.as_bytes())
            .map_err(|e| format!("写入失败: {e}"))
    })
}

fn state_lock_key_hash(path: &Path) -> u64 {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(path)
    } else {
        path.to_path_buf()
    };
    let canonical = match (abs.parent(), abs.file_name()) {
        (Some(parent), Some(name)) if !parent.as_os_str().is_empty() => {
            if let Ok(canon_parent) = fs::canonicalize(parent) {
                canon_parent.join(name)
            } else {
                abs
            }
        }
        _ => abs,
    };
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in canonical.to_string_lossy().to_ascii_lowercase().as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// Serializes cross-process and cross-thread read-merge-save critical sections for a
/// companion state file (e.g. `statusline_state.json`, `claude_statusline_state.json`)
/// without creating extra lock files on disk.
/// Returns `None` without executing `f` if mutex creation or acquisition fails/times out
/// so an unlocked writer never overwrites a newer state snapshot.
#[cfg(windows)]
fn try_with_state_file_lock_timeout<R>(
    path: &Path,
    timeout_ms: u32,
    f: impl FnOnce() -> R,
) -> Option<R> {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_ABANDONED, WAIT_OBJECT_0};
    use windows::Win32::System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject};

    struct MutexGuard {
        handle: HANDLE,
        acquired: bool,
    }
    impl Drop for MutexGuard {
        fn drop(&mut self) {
            if self.acquired {
                // SAFETY: `self.handle` is a valid mutex handle owned by this thread via `WaitForSingleObject`.
                let _ = unsafe { ReleaseMutex(self.handle) };
            }
            // SAFETY: `self.handle` was created by `CreateMutexW` and is closed exactly once on drop.
            let _ = unsafe { CloseHandle(self.handle) };
        }
    }

    let name = format!("Local\\GaugeStateLock_{:016x}", state_lock_key_hash(path));
    let wide: Vec<u16> = std::ffi::OsStr::new(&name)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: `wide` is a NUL-terminated UTF-16 string valid for the synchronous `CreateMutexW` call.
    let handle = unsafe { CreateMutexW(None, false, PCWSTR(wide.as_ptr())) }
        .ok()
        .filter(|h| !h.is_invalid() && !h.0.is_null())?;
    // SAFETY: `handle` is a live mutex returned by `CreateMutexW`; timeout is caller-bounded.
    let wait = unsafe { WaitForSingleObject(handle, timeout_ms) };
    let acquired = wait == WAIT_OBJECT_0 || wait == WAIT_ABANDONED;
    let guard = MutexGuard { handle, acquired };
    if !guard.acquired {
        return None;
    }
    let out = f();
    drop(guard);
    Some(out)
}

#[cfg(windows)]
pub fn try_with_state_file_lock<R>(path: &Path, f: impl FnOnce() -> R) -> Option<R> {
    // Bounded to 250ms so multi-window contention under heavy disk/CPU load never triggers
    // host CLI statusline timeouts; if another writer holds the lock, callers skip persisting
    // while still rendering the fresh statusline cleanly.
    try_with_state_file_lock_timeout(path, 250, f)
}

/// Non-blocking (0 ms) variant for best-effort caches (e.g. `statusline_metrics_cache.json`)
/// where skipping a concurrent write is strictly preferable to blocking or colliding on rename.
#[cfg(windows)]
pub fn try_with_state_file_lock_nonblocking<R>(path: &Path, f: impl FnOnce() -> R) -> Option<R> {
    try_with_state_file_lock_timeout(path, 0, f)
}

#[cfg(not(windows))]
pub fn try_with_state_file_lock<R>(path: &Path, f: impl FnOnce() -> R) -> Option<R> {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex, OnceLock};

    static LOCKS: OnceLock<Mutex<HashMap<u64, Arc<Mutex<()>>>>> = OnceLock::new();
    let key = state_lock_key_hash(path);
    let mu = {
        let map = LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
        let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
        Arc::clone(guard.entry(key).or_insert_with(|| Arc::new(Mutex::new(()))))
    };
    let _lock = mu.lock().unwrap_or_else(|e| e.into_inner());
    Some(f())
}

#[cfg(not(windows))]
pub fn try_with_state_file_lock_nonblocking<R>(path: &Path, f: impl FnOnce() -> R) -> Option<R> {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex, OnceLock, TryLockError};

    static LOCKS: OnceLock<Mutex<HashMap<u64, Arc<Mutex<()>>>>> = OnceLock::new();
    let key = state_lock_key_hash(path);
    let mu = {
        let map = LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
        let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
        Arc::clone(guard.entry(key).or_insert_with(|| Arc::new(Mutex::new(()))))
    };
    let _lock = match mu.try_lock() {
        Ok(g) => g,
        Err(TryLockError::Poisoned(p)) => p.into_inner(),
        Err(TryLockError::WouldBlock) => return None,
    };
    Some(f())
}

pub fn with_state_file_lock<R>(path: &Path, f: impl FnOnce() -> R) -> Option<R> {
    try_with_state_file_lock(path, f)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_sync_or_replace_preserves_destination() {
        let path = std::env::temp_dir().join(format!("gauge_io_failure_{}", std::process::id()));
        fs::write(&path, b"original").unwrap();
        for fail_sync in [true, false] {
            let result = atomic_write_with_hooks(&path, true,
                |w| w.write_all(b"new").map_err(|e| e.to_string()),
                |_| if fail_sync { Err(std::io::Error::other("sync")) } else { Ok(()) },
                |_, _| { assert!(!fail_sync); Err("replace".into()) });
            assert!(result.is_err());
            assert_eq!(fs::read(&path).unwrap(), b"original");
        }
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn state_lock_key_hash_matches_bare_relative_and_absolute_path() {
        let cwd = std::env::current_dir().unwrap();
        let rel = Path::new("gauge_lock_hash_probe.json");
        let abs = cwd.join(rel);
        assert_eq!(state_lock_key_hash(rel), state_lock_key_hash(&abs));
    }
}
