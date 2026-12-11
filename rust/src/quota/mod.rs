//! Multi-provider official quota subsystem, local calibration/projection math,
//! opt-in Antigravity CLI `/statusline` bridge, and local budget threshold evaluation.
//!
//! Safety guarantee:
//!   - Routine scanning is strictly read-only on all agent data (`~/.gemini`, `~/.claude`, `~/.codex`, `~/.grok`).
//!   - Companion state (`statusline_state.json`, `statusline_config.json`, `budget.json`)
//!     is stored ONLY inside the application's own directory.
//!   - `~/.gemini/antigravity-cli/settings.json` is NEVER touched silently; only explicit
//!     user-confirmed GUI clicks or explicit `--install` / `--uninstall` commands edit the
//!     `statusLine` key after backing up the file and guarding third-party entries.

pub mod antigravity;
pub mod bridge;
pub mod budget;
pub mod calibration;
pub mod claude;
pub mod codex;
pub mod io;
pub mod types;

#[cfg(test)]
mod tests;

pub use antigravity::{
    load_statusline_state, parse_statusline_payload, parse_statusline_payload_with_meta,
    parse_statusline_payload_with_width, save_statusline_state, AntigravityQuotaProvider,
    StatuslineReader, StatuslineSnapshot, StatuslineStdinMeta,
};
pub use bridge::{
    default_agy_cli_settings_path, default_statusline_config_path,
    format_statusline_command_value, format_statusline_settings_snippet,
    format_tui_statusline_command, inspect_cli_statusline_at, inspect_default_cli_statusline,
    install_cli_statusline_at, is_gauge_managed_statusline_cmd, load_statusline_config,
    resolve_agy_statusline_exe_path, save_statusline_config, uninstall_cli_statusline_at,
    CliStatuslineInstallOutcome, CliStatuslineStatus, StatuslineConfig, StatuslineStyle,
};
pub use budget::{
    evaluate_alerts, evaluate_alerts_for_providers, parse_budget_json, AlertEvent, AlertSeverity,
    BudgetConfig, BudgetStore,
};
pub use calibration::{merge_statusline_quota, merge_statusline_quota_with_burn};
pub use claude::{
    default_claude_settings_path, format_claude_statusline_command_value,
    format_claude_statusline_settings_snippet, inspect_claude_statusline_at,
    install_claude_statusline_at, is_gauge_managed_claude_statusline_cmd,
    load_claude_statusline_state, merge_claude_statusline_state, parse_claude_statusline_payload,
    save_claude_statusline_state, uninstall_claude_statusline_at, ClaudeCodeQuotaProvider,
    ClaudeRateLimitWindow, ClaudeStatuslineSnapshot,
};
pub use codex::{
    CodexCreditsSnapshot, CodexQuotaProvider, CodexRateLimitWindow, CodexRateLimitsSnapshot,
};
pub(crate) use io::{regular_file_sig, FileSig};
pub use io::{
    atomic_write_file_with, atomic_write_json, default_companion_path, fmt_countdown,
    try_with_state_file_lock_nonblocking, with_state_file_lock,
};
pub use types::{
    friendly_bucket_label, select_primary_provider_bucket, ProviderQuotaSnapshot, QuotaBucket,
    QuotaBurnContext, QuotaFamily, QuotaFamilyBurn, QuotaProvenance, QuotaProvider,
    QuotaProviderKind,
};
