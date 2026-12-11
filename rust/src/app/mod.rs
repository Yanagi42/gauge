//! Desktop runtime subsystems (`AppState`, inline controls, tray/alerts, window lifecycle,
//! popup menus, and Win32 window procedures).

pub(crate) mod controls;
pub(crate) mod dash_wndproc;
pub(crate) mod menus;
pub(crate) mod pill_wndproc;
pub(crate) mod state;
pub(crate) mod tray;
pub(crate) mod window;

use chrono::NaiveDate;
use std::cell::RefCell;
use std::collections::HashSet;
use std::time::Instant;

use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::UI::WindowsAndMessaging::HCURSOR;

use crate::d2d::{D2DFactories, Fonts};
use crate::dashboard::DashboardView;
use crate::launcher;
use crate::pill::PillRenderer;
use crate::quota;
use crate::stats::{DateScope, IncrementalScanner, ScanSnapshot};
use crate::telemetry::{
    ConsoleDisplayPowerGuard, DirWatcher, DockAnchor, FullscreenProbe, SystemTelemetry, TrayIcon,
};

use controls::PricingEditControls;
use state::{AsyncScanWorker, PendingAsyncScan};
use tray::{AppIcons, TrayAlertSig};

pub(crate) const CREATE_NO_WINDOW: u32 = 0x0800_0000;
pub(crate) const RES_ICON_NORMAL: u16 = 1;
pub(crate) const RES_ICON_WARN: u16 = 2;
pub(crate) const RES_ICON_CRIT: u16 = 3;

pub(crate) const WM_SETTINGCHANGE: u32 = 0x001A;
pub(crate) const SPI_SETWORKAREA: usize = 0x002F;
pub(crate) const WM_DISPLAYCHANGE: u32 = 0x007E;
pub(crate) const WM_SYSCOMMAND: u32 = 0x0112;
pub(crate) const SC_MINIMIZE: usize = 0xF020;
pub(crate) const SIZE_MINIMIZED: usize = 1;
pub(crate) const WM_MOUSELEAVE: u32 = 0x02A3;
pub(crate) const WM_PRINTCLIENT: u32 = 0x0318;
pub(crate) const EM_SETSEL: u32 = 0x00B1;
pub(crate) const EM_SETCUEBANNER: u32 = 0x1501;
pub(crate) const EN_SETFOCUS: u16 = 0x0100;
pub(crate) const EN_KILLFOCUS: u16 = 0x0200;
pub(crate) const EN_CHANGE: u16 = 0x0300;

pub(crate) struct AppState {
    /// Direct2D/DirectWrite factories & fonts: strictly `None` in the resident pill process
    /// (zero WARP/DWrite footprint), populated ONLY in `--dashboard-only` processes.
    pub(crate) factories: Option<D2DFactories>,
    pub(crate) fonts: Option<Fonts>,
    pub(crate) icons: AppIcons,
    pub(crate) scanner: Option<IncrementalScanner>,
    pub(crate) scan_worker: Option<AsyncScanWorker>,
    pub(crate) pending_async_scan: Option<PendingAsyncScan>,
    pub(crate) snapshot: ScanSnapshot,
    pub(crate) snapshot_gen: u64,
    pub(crate) telemetry: SystemTelemetry,
    pub(crate) forward_args: Vec<String>,
    pub(crate) last_dash_spawn: Option<Instant>,

    pub(crate) pill_hwnd: HWND,
    pub(crate) pill_renderer: PillRenderer,
    pub(crate) pill_dpi: f32,
    pub(crate) tray_hover_dpi: f32,
    pub(crate) pill_pos: (i32, i32),
    pub(crate) custom_pos: Option<(i32, i32)>,
    pub(crate) drag_down: bool,
    pub(crate) dragging: bool,
    pub(crate) drag_start_cursor: (i32, i32),
    pub(crate) drag_start_win: (i32, i32),
    pub(crate) pill_hovered: bool,
    pub(crate) pill_tracking: bool,
    pub(crate) pill_menu_open: bool,
    pub(crate) topmost_unyielding_blocker: Option<isize>,
    pub(crate) light_theme: bool,
    pub(crate) topmost: bool,
    pub(crate) human: bool,
    pub(crate) cost_mode: bool,
    pub(crate) group_subagents: bool,
    pub(crate) privacy_mode: bool,
    pub(crate) pill_visible: bool,
    pub(crate) tray_hover_mode: bool,
    pub(crate) tray_hover_shown: bool,
    pub(crate) tray_hover_icon_rect: Option<RECT>,
    pub(crate) tray_hover_leave_since: Option<Instant>,
    pub(crate) tray_hover_suppress_until: Option<Instant>,
    pub(crate) tray_pin_retries: u8,
    pub(crate) dock_anchor: DockAnchor,
    pub(crate) top_auto_hide: bool,
    pub(crate) top_peek_expanded: bool,
    pub(crate) top_peek_leave_since: Option<Instant>,
    pub(crate) fullscreen_hidden: bool,
    pub(crate) notifications_enabled: bool,
    pub(crate) hide_on_fullscreen: bool,
    pub(crate) fresh_only: bool,
    pub(crate) date_scope: DateScope,
    pub(crate) pill_items: u32,
    pub(crate) monitor_index: usize,
    pub(crate) terminal_preset: launcher::TerminalPreset,
    pub(crate) terminal_new_window: bool,
    pub(crate) terminal_keep_open: bool,
    pub(crate) terminal_wt_profile: String,
    pub(crate) last_total_tokens: u64,
    pub(crate) recent_activity_until: Option<Instant>,
    pub(crate) tray: Option<TrayIcon>,
    pub(crate) taskbar_created_msg: u32,
    pub(crate) fired_alerts: HashSet<String>,
    pub(crate) last_tray_tip: String,
    pub(crate) self_test_mode: bool,
    pub(crate) demo_mode: bool,

    pub(crate) cursor_arrow: HCURSOR,
    pub(crate) cursor_hand: HCURSOR,
    pub(crate) cached_today_date: NaiveDate,
    pub(crate) cached_today_key: String,
    pub(crate) cached_alert_severity: quota::AlertSeverity,
    pub(crate) has_running_session: bool,
    pub(crate) next_midnight_check: Instant,
    pub(crate) last_running_expire_check: Instant,
    pub(crate) last_tray_alert_sig: Option<TrayAlertSig>,
    pub(crate) last_quota_minute: i64,
    pub(crate) fullscreen_probe: FullscreenProbe,
    pub(crate) last_topmost_check: Instant,
    pub(crate) tray_hover_last_rect_refresh: Instant,
    pub(crate) telemetry_timer_ms: u32,
    pub(crate) tokens_timer_ms: u32,
    pub(crate) session_locked: bool,
    pub(crate) display_off: bool,
    pub(crate) files_debounce_armed: bool,
    pub(crate) search_debounce_armed: bool,
    pub(crate) last_scan_at: Instant,
    pub(crate) dir_watcher: Option<DirWatcher>,
    pub(crate) wts_registered_hwnd: HWND,
    pub(crate) power_guard: Option<ConsoleDisplayPowerGuard>,

    pub(crate) dash_owner_hwnd: Option<HWND>,
    pub(crate) dash_hwnd: Option<HWND>,
    pub(crate) dash_view: Option<DashboardView>,
    pub(crate) pricing_edits: PricingEditControls,
    pub(crate) dash_visible: bool,
    pub(crate) dash_tracking: bool,
    pub(crate) dash_monitor_index: usize,
    pub(crate) dash_frame_dark: Option<bool>,
    pub(crate) dashboard_only: bool,
}

thread_local! {
    static APP: RefCell<Option<AppState>> = const { RefCell::new(None) };
}

pub(crate) fn with_app<R>(f: impl FnOnce(&mut AppState) -> R) -> Option<R> {
    APP.with(|cell| {
        let Ok(mut borrow) = cell.try_borrow_mut() else {
            return None;
        };
        borrow.as_mut().map(f)
    })
}

pub(crate) fn init_app(state: AppState) {
    APP.with(|cell| *cell.borrow_mut() = Some(state));
}

pub(crate) fn clear_app() {
    APP.with(|cell| *cell.borrow_mut() = None);
}
