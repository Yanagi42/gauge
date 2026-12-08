//! App-local `/statusline` display preferences (`statusline_config.json`) and opt-in
//! Antigravity CLI `/statusline` installer/uninstaller (backup + third-party protection).

use serde_json::{json, Map, Value};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use super::io::{atomic_write_file_with, atomic_write_json, default_companion_path};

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

    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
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
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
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
    let clean = raw_full
        .strip_prefix(r"\\?\")
        .unwrap_or(&raw_full)
        .to_string();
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
        matches!(
            self,
            Self::ManagedCurrent { .. } | Self::ManagedOtherPath { .. }
        )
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
        _ => {
            return CliStatuslineStatus::ThirdParty {
                command: "(非标准配置)".into(),
            }
        }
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
