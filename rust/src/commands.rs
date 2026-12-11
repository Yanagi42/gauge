//! Centralized Win32 window message (`WM_APP_*`), popup menu command (`CMD_*`),
//! child control (`IDC_*`), and timer (`TIMER_*`) ID registry.
//!
//! Keeping every custom ID in a single module guarantees zero accidental collisions
//! across `main`, `pill`, `telemetry`, and dashboard menus/windows, verified by unit tests.

use windows::Win32::UI::WindowsAndMessaging::WM_APP;

// ---------- Custom Application Window Messages (`WM_APP..0xBFFF`) ----------

pub const WM_APP_SYNC_PREFS: u32 = WM_APP + 1;
pub const WM_APP_TRAY: u32 = WM_APP + 2;
pub const WM_APP_SYNC_META: u32 = WM_APP_TRAY + 1; // WM_APP + 3
pub const WM_APP_FILES_CHANGED: u32 = WM_APP_TRAY + 2; // WM_APP + 4
pub const WM_APP_DASH_STATE: u32 = WM_APP_TRAY + 4; // WM_APP + 6
pub const WM_APP_OPEN_SESSIONS_TAB: u32 = WM_APP_TRAY + 5; // WM_APP + 7
pub const WM_APP_OPEN_BUDGET_TAB: u32 = WM_APP_TRAY + 6; // WM_APP + 8
pub const WM_APP_ACTIVATE_INSTANCE: u32 = WM_APP_TRAY + 7; // WM_APP + 9
pub const WM_APP_SCAN_DONE: u32 = WM_APP_TRAY + 8; // WM_APP + 10

// ---------- Pill & Tray Context Menu Commands (`1000..1999`) ----------

pub const CMD_OPEN_DETAIL: u32 = 1001;
pub const CMD_REFRESH: u32 = 1002;
pub const CMD_TOGGLE_PILL_VISIBLE: u32 = 1003;
pub const CMD_TOGGLE_LIGHT: u32 = 1004;
pub const CMD_TOGGLE_TOPMOST: u32 = 1005;
pub const CMD_TOGGLE_HUMAN: u32 = 1006;
pub const CMD_REDOCK: u32 = 1007;
pub const CMD_QUIT: u32 = 1008;
pub const CMD_TOGGLE_PRIVACY: u32 = 1009;
pub const CMD_TOGGLE_NOTIFICATIONS: u32 = 1010;
pub const CMD_TOGGLE_HIDE_FULLSCREEN: u32 = 1011;
pub const CMD_TOGGLE_AUTOSTART: u32 = 1012;
pub const CMD_TOGGLE_TRAY_HOVER: u32 = 1013;
pub const CMD_OPEN_SESSIONS_TAB: u32 = 1014;
pub const CMD_OPEN_CONFIG_DIR: u32 = 1015;
pub const CMD_OPEN_BUDGET_BRIDGE: u32 = 1016;
pub const CMD_TOGGLE_TOP_AUTO_HIDE: u32 = 1017;

pub const CMD_DOCK_ANCHOR_BASE: u32 = 1020; // 1020..1025 -> DockAnchor::ALL
pub const CMD_DOCK_ANCHOR_COUNT: u32 = 5;

pub const CMD_MONITOR_BASE: u32 = 1100; // 1100..1164 -> connected display monitors
pub const CMD_MONITOR_MAX_COUNT: u32 = 64;

pub const CMD_PILL_ITEM_BASE: u32 = 1200; // 1200..1209 -> bit 0..=8
pub const CMD_PILL_ITEM_COUNT: u32 = 9;
pub const CMD_PILL_ITEMS_RESET: u32 = 1210;

pub const CMD_QUICK_RESUME_BASE: u32 = 1300; // 1300..1305 -> top 5 resumable CLI sessions
pub const CMD_QUICK_RESUME_COUNT: u32 = 5;

pub const CMD_TERMINAL_PRESET_BASE: u32 = 1400; // 1400..1408 -> TerminalPreset::ALL
pub const CMD_TERMINAL_PRESET_COUNT: u32 = 8;
pub const CMD_TERMINAL_TOGGLE_NEW_WIN: u32 = 1410;
pub const CMD_TERMINAL_TOGGLE_KEEP_OPEN: u32 = 1411;
pub const CMD_TERMINAL_OPEN_CONFIG: u32 = 1412;
pub const CMD_TERMINAL_WT_PROFILE_AUTO: u32 = 1415;
pub const MAX_TERMINAL_MENU_PROFILES: usize = 16;
pub const CMD_TERMINAL_WT_PROFILE_BASE: u32 = 1420; // 1420..1436 -> discovered WT profiles
pub const CMD_TERMINAL_NAMED_PROFILE_BASE: u32 = 1440; // 1440..1456 -> terminal.json named profiles

// ---------- Child Edit Control IDs (`5000..5999`) ----------

pub const IDC_PRICING_EDIT_BASE: usize = 5000; // 5000..5005 -> 5 inline editor fields
pub const IDC_PRICING_EDIT_COUNT: usize = 5;
pub const IDC_SEARCH_EDIT: usize = 5100;
pub const IDC_DATE_EDIT_BASE: usize = 5200; // 5200..5202 -> start/end custom date fields
pub const IDC_DATE_EDIT_COUNT: usize = 2;

// ---------- Export Popup Menu Commands (`6100..6199`) ----------

pub const CMD_EXPORT_JSON: u32 = 6101;
pub const CMD_EXPORT_SESSIONS_CSV: u32 = 6102;
pub const CMD_EXPORT_DAILY_CSV: u32 = 6103;
pub const CMD_EXPORT_STATUSLINE_CFG: u32 = 6104;
pub const CMD_EXPORT_STATUSLINE_CMD: u32 = 6105;
pub const CMD_EXPORT_CALLS_CSV: u32 = 6106;

// ---------- Session Context Menu Commands (`6200..6299`) ----------

pub const CMD_SESS_RESUME: u32 = 6201;
pub const CMD_SESS_RESUME_PARENT: u32 = 6202;
pub const CMD_SESS_INSPECT_PARENT: u32 = 6203;
pub const CMD_SESS_COPY_CMD: u32 = 6204;
pub const CMD_SESS_OPEN_WS: u32 = 6205;
pub const CMD_SESS_TOGGLE_PIN: u32 = 6206;
pub const CMD_SESS_SHOW_CALLS: u32 = 6207;
pub const CMD_SESS_COPY_DETAIL: u32 = 6208;
pub const CMD_SESS_COPY_ID: u32 = 6209;
pub const CMD_SESS_SHOW_SUBS: u32 = 6210;

// ---------- Win32 Timer IDs (`1..`) ----------

pub const TIMER_TELEMETRY: usize = 1;
pub const TIMER_TOKENS: usize = 2;
pub const TIMER_TRAY_HOVER: usize = 3;
pub const TIMER_PILL_SURFACE_IDLE: usize = 4;
pub const TIMER_FILES_DEBOUNCE: usize = 5;
pub const TIMER_SEARCH_DEBOUNCE: usize = 7;
pub const TIMER_TOP_AUTO_HIDE: usize = 8;

/// Typed representation of the Dashboard Export popup menu commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportCommand {
    SnapshotJson,
    SessionsCsv,
    DailyCsv,
    CallsCsv,
    CopyStatuslineConfig,
    CopyStatuslineCommand,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportFileSpec {
    pub default_name: String,
    pub filter_label: &'static str,
    pub filter_pattern: &'static str,
    pub ext: &'static str,
}

impl ExportCommand {
    #[cfg(test)]
    pub const ALL: [ExportCommand; 6] = [
        ExportCommand::SnapshotJson,
        ExportCommand::SessionsCsv,
        ExportCommand::DailyCsv,
        ExportCommand::CallsCsv,
        ExportCommand::CopyStatuslineConfig,
        ExportCommand::CopyStatuslineCommand,
    ];

    pub fn from_cmd_id(cmd: u32) -> Option<Self> {
        match cmd {
            CMD_EXPORT_JSON => Some(Self::SnapshotJson),
            CMD_EXPORT_SESSIONS_CSV => Some(Self::SessionsCsv),
            CMD_EXPORT_DAILY_CSV => Some(Self::DailyCsv),
            CMD_EXPORT_CALLS_CSV => Some(Self::CallsCsv),
            CMD_EXPORT_STATUSLINE_CFG => Some(Self::CopyStatuslineConfig),
            CMD_EXPORT_STATUSLINE_CMD => Some(Self::CopyStatuslineCommand),
            _ => None,
        }
    }

    pub const fn to_cmd_id(self) -> u32 {
        match self {
            Self::SnapshotJson => CMD_EXPORT_JSON,
            Self::SessionsCsv => CMD_EXPORT_SESSIONS_CSV,
            Self::DailyCsv => CMD_EXPORT_DAILY_CSV,
            Self::CallsCsv => CMD_EXPORT_CALLS_CSV,
            Self::CopyStatuslineConfig => CMD_EXPORT_STATUSLINE_CFG,
            Self::CopyStatuslineCommand => CMD_EXPORT_STATUSLINE_CMD,
        }
    }

    /// Returns the file save dialog spec for file exports, or `None` for clipboard-only actions.
    pub fn save_file_spec(self, today_str: &str) -> Option<ExportFileSpec> {
        match self {
            Self::SnapshotJson => Some(ExportFileSpec {
                default_name: format!("gauge-usage-{today_str}.json"),
                filter_label: "JSON 文件 (*.json)",
                filter_pattern: "*.json",
                ext: "json",
            }),
            Self::SessionsCsv => Some(ExportFileSpec {
                default_name: format!("gauge-sessions-{today_str}.csv"),
                filter_label: "CSV 文件 (*.csv)",
                filter_pattern: "*.csv",
                ext: "csv",
            }),
            Self::DailyCsv => Some(ExportFileSpec {
                default_name: format!("gauge-daily-{today_str}.csv"),
                filter_label: "CSV 文件 (*.csv)",
                filter_pattern: "*.csv",
                ext: "csv",
            }),
            Self::CallsCsv => Some(ExportFileSpec {
                default_name: format!("gauge-calls-{today_str}.csv"),
                filter_label: "CSV 文件 (*.csv)",
                filter_pattern: "*.csv",
                ext: "csv",
            }),
            Self::CopyStatuslineConfig | Self::CopyStatuslineCommand => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telemetry::DockAnchor;
    use gauge::launcher::TerminalPreset;
    use std::collections::HashMap;

    #[test]
    fn test_wm_app_message_ids_unique_and_in_app_range() {
        let msgs: [(&str, u32); 9] = [
            ("WM_APP_SYNC_PREFS", WM_APP_SYNC_PREFS),
            ("WM_APP_TRAY", WM_APP_TRAY),
            ("WM_APP_SYNC_META", WM_APP_SYNC_META),
            ("WM_APP_FILES_CHANGED", WM_APP_FILES_CHANGED),
            ("WM_APP_DASH_STATE", WM_APP_DASH_STATE),
            ("WM_APP_OPEN_SESSIONS_TAB", WM_APP_OPEN_SESSIONS_TAB),
            ("WM_APP_OPEN_BUDGET_TAB", WM_APP_OPEN_BUDGET_TAB),
            ("WM_APP_ACTIVATE_INSTANCE", WM_APP_ACTIVATE_INSTANCE),
            ("WM_APP_SCAN_DONE", WM_APP_SCAN_DONE),
        ];

        let mut seen: HashMap<u32, &str> = HashMap::new();
        for (name, id) in msgs {
            assert!(
                id >= WM_APP && id < 0xC000,
                "{name} ({id:#x}) must lie within WM_APP..0xC000"
            );
            if let Some(prev) = seen.insert(id, name) {
                panic!("Duplicate WM_APP message ID {id} shared by {prev} and {name}");
            }
        }
        assert_ne!(WM_APP_OPEN_BUDGET_TAB, WM_APP_ACTIVATE_INSTANCE);
    }

    #[test]
    fn test_all_command_ids_and_ranges_unique_and_non_overlapping() {
        // Keep base range spans strictly synchronized with backing enums.
        assert_eq!(DockAnchor::ALL.len(), CMD_DOCK_ANCHOR_COUNT as usize);
        assert_eq!(TerminalPreset::ALL.len(), CMD_TERMINAL_PRESET_COUNT as usize);

        let singles: [(&str, u32); 38] = [
            ("CMD_OPEN_DETAIL", CMD_OPEN_DETAIL),
            ("CMD_REFRESH", CMD_REFRESH),
            ("CMD_TOGGLE_PILL_VISIBLE", CMD_TOGGLE_PILL_VISIBLE),
            ("CMD_TOGGLE_LIGHT", CMD_TOGGLE_LIGHT),
            ("CMD_TOGGLE_TOPMOST", CMD_TOGGLE_TOPMOST),
            ("CMD_TOGGLE_HUMAN", CMD_TOGGLE_HUMAN),
            ("CMD_REDOCK", CMD_REDOCK),
            ("CMD_QUIT", CMD_QUIT),
            ("CMD_TOGGLE_PRIVACY", CMD_TOGGLE_PRIVACY),
            ("CMD_TOGGLE_NOTIFICATIONS", CMD_TOGGLE_NOTIFICATIONS),
            ("CMD_TOGGLE_HIDE_FULLSCREEN", CMD_TOGGLE_HIDE_FULLSCREEN),
            ("CMD_TOGGLE_AUTOSTART", CMD_TOGGLE_AUTOSTART),
            ("CMD_TOGGLE_TRAY_HOVER", CMD_TOGGLE_TRAY_HOVER),
            ("CMD_OPEN_SESSIONS_TAB", CMD_OPEN_SESSIONS_TAB),
            ("CMD_OPEN_CONFIG_DIR", CMD_OPEN_CONFIG_DIR),
            ("CMD_OPEN_BUDGET_BRIDGE", CMD_OPEN_BUDGET_BRIDGE),
            ("CMD_TOGGLE_TOP_AUTO_HIDE", CMD_TOGGLE_TOP_AUTO_HIDE),
            ("CMD_PILL_ITEMS_RESET", CMD_PILL_ITEMS_RESET),
            ("CMD_TERMINAL_TOGGLE_NEW_WIN", CMD_TERMINAL_TOGGLE_NEW_WIN),
            ("CMD_TERMINAL_TOGGLE_KEEP_OPEN", CMD_TERMINAL_TOGGLE_KEEP_OPEN),
            ("CMD_TERMINAL_OPEN_CONFIG", CMD_TERMINAL_OPEN_CONFIG),
            ("CMD_TERMINAL_WT_PROFILE_AUTO", CMD_TERMINAL_WT_PROFILE_AUTO),
            ("CMD_EXPORT_JSON", CMD_EXPORT_JSON),
            ("CMD_EXPORT_SESSIONS_CSV", CMD_EXPORT_SESSIONS_CSV),
            ("CMD_EXPORT_DAILY_CSV", CMD_EXPORT_DAILY_CSV),
            ("CMD_EXPORT_STATUSLINE_CFG", CMD_EXPORT_STATUSLINE_CFG),
            ("CMD_EXPORT_STATUSLINE_CMD", CMD_EXPORT_STATUSLINE_CMD),
            ("CMD_EXPORT_CALLS_CSV", CMD_EXPORT_CALLS_CSV),
            ("CMD_SESS_RESUME", CMD_SESS_RESUME),
            ("CMD_SESS_RESUME_PARENT", CMD_SESS_RESUME_PARENT),
            ("CMD_SESS_INSPECT_PARENT", CMD_SESS_INSPECT_PARENT),
            ("CMD_SESS_COPY_CMD", CMD_SESS_COPY_CMD),
            ("CMD_SESS_OPEN_WS", CMD_SESS_OPEN_WS),
            ("CMD_SESS_TOGGLE_PIN", CMD_SESS_TOGGLE_PIN),
            ("CMD_SESS_SHOW_CALLS", CMD_SESS_SHOW_CALLS),
            ("CMD_SESS_COPY_DETAIL", CMD_SESS_COPY_DETAIL),
            ("CMD_SESS_COPY_ID", CMD_SESS_COPY_ID),
            ("CMD_SESS_SHOW_SUBS", CMD_SESS_SHOW_SUBS),
        ];

        let ranges: [(&str, u32, u32); 7] = [
            ("CMD_DOCK_ANCHOR_BASE", CMD_DOCK_ANCHOR_BASE, CMD_DOCK_ANCHOR_COUNT),
            ("CMD_MONITOR_BASE", CMD_MONITOR_BASE, CMD_MONITOR_MAX_COUNT),
            ("CMD_PILL_ITEM_BASE", CMD_PILL_ITEM_BASE, CMD_PILL_ITEM_COUNT),
            ("CMD_QUICK_RESUME_BASE", CMD_QUICK_RESUME_BASE, CMD_QUICK_RESUME_COUNT),
            ("CMD_TERMINAL_PRESET_BASE", CMD_TERMINAL_PRESET_BASE, CMD_TERMINAL_PRESET_COUNT),
            (
                "CMD_TERMINAL_WT_PROFILE_BASE",
                CMD_TERMINAL_WT_PROFILE_BASE,
                MAX_TERMINAL_MENU_PROFILES as u32,
            ),
            (
                "CMD_TERMINAL_NAMED_PROFILE_BASE",
                CMD_TERMINAL_NAMED_PROFILE_BASE,
                MAX_TERMINAL_MENU_PROFILES as u32,
            ),
        ];

        let mut seen: HashMap<u32, String> = HashMap::new();
        for (name, id) in singles {
            assert!(id > 0, "{name} must be non-zero");
            if let Some(prev) = seen.insert(id, name.to_string()) {
                panic!("Duplicate command ID {id} shared by {prev} and {name}");
            }
        }
        for (name, base, count) in ranges {
            assert!(count > 0, "{name} count must be positive");
            for offset in 0..count {
                let id = base + offset;
                let label = format!("{name}+{offset}");
                if let Some(prev) = seen.insert(id, label.clone()) {
                    panic!("Overlapping command ID {id} shared by {prev} and {label}");
                }
            }
        }
    }

    #[test]
    fn test_child_control_and_timer_ids_unique() {
        let mut ctrl_seen: HashMap<usize, String> = HashMap::new();
        for i in 0..IDC_PRICING_EDIT_COUNT {
            let id = IDC_PRICING_EDIT_BASE + i;
            assert!(ctrl_seen.insert(id, format!("IDC_PRICING_EDIT_BASE+{i}")).is_none());
        }
        assert!(ctrl_seen.insert(IDC_SEARCH_EDIT, "IDC_SEARCH_EDIT".into()).is_none());
        for i in 0..IDC_DATE_EDIT_COUNT {
            let id = IDC_DATE_EDIT_BASE + i;
            assert!(ctrl_seen.insert(id, format!("IDC_DATE_EDIT_BASE+{i}")).is_none());
        }

        let timers: [(&str, usize); 7] = [
            ("TIMER_TELEMETRY", TIMER_TELEMETRY),
            ("TIMER_TOKENS", TIMER_TOKENS),
            ("TIMER_TRAY_HOVER", TIMER_TRAY_HOVER),
            ("TIMER_PILL_SURFACE_IDLE", TIMER_PILL_SURFACE_IDLE),
            ("TIMER_FILES_DEBOUNCE", TIMER_FILES_DEBOUNCE),
            ("TIMER_SEARCH_DEBOUNCE", TIMER_SEARCH_DEBOUNCE),
            ("TIMER_TOP_AUTO_HIDE", TIMER_TOP_AUTO_HIDE),
        ];
        let mut timer_seen: HashMap<usize, &str> = HashMap::new();
        for (name, id) in timers {
            assert!(id > 0, "{name} must be non-zero");
            if let Some(prev) = timer_seen.insert(id, name) {
                panic!("Duplicate timer ID {id} shared by {prev} and {name}");
            }
        }
    }

    #[test]
    fn test_export_command_dispatch_calls_csv_not_statusline() {
        assert_ne!(CMD_EXPORT_CALLS_CSV, CMD_EXPORT_STATUSLINE_CMD);

        // Regression test: CMD_EXPORT_CALLS_CSV must dispatch to CSV file export,
        // never to the /statusline clipboard command.
        let calls_cmd = ExportCommand::from_cmd_id(CMD_EXPORT_CALLS_CSV)
            .expect("CMD_EXPORT_CALLS_CSV must resolve");
        assert_eq!(calls_cmd, ExportCommand::CallsCsv);
        let calls_spec = calls_cmd
            .save_file_spec("20261204")
            .expect("CallsCsv must produce a CSV save file spec");
        assert_eq!(calls_spec.default_name, "gauge-calls-20261204.csv");
        assert_eq!(calls_spec.ext, "csv");
        assert_eq!(calls_spec.filter_pattern, "*.csv");

        let sl_cmd = ExportCommand::from_cmd_id(CMD_EXPORT_STATUSLINE_CMD)
            .expect("CMD_EXPORT_STATUSLINE_CMD must resolve");
        assert_eq!(sl_cmd, ExportCommand::CopyStatuslineCommand);
        assert!(sl_cmd.save_file_spec("20261204").is_none());

        // Verify full round-trip uniqueness across every ExportCommand variant.
        let mut seen_ids = std::collections::HashSet::new();
        for variant in ExportCommand::ALL {
            let id = variant.to_cmd_id();
            assert!(seen_ids.insert(id), "Duplicate ExportCommand ID {id}");
            assert_eq!(ExportCommand::from_cmd_id(id), Some(variant));
        }
        assert_eq!(ExportCommand::from_cmd_id(0), None);
        assert_eq!(ExportCommand::from_cmd_id(CMD_OPEN_DETAIL), None);
    }
}
