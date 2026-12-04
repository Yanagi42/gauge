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
