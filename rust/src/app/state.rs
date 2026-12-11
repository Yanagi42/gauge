//! `AppState` core orchestration: prefs sync, coalesced timers, top auto-hide, scanner &
//! telemetry ticks, session actions, and pricing/budget/date inline editor workflows.

use chrono::{Local, NaiveDate, Timelike, Utc};
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::InvalidateRect;
use windows::Win32::UI::Input::KeyboardAndMouse::SetFocus;
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowW, GetCursorPos, IsWindowVisible, KillTimer, PostMessageW, ShowWindow, SW_HIDE,
    SW_SHOWNOACTIVATE,
};

use crate::commands::{
    TIMER_FILES_DEBOUNCE, TIMER_PILL_SURFACE_IDLE, TIMER_SEARCH_DEBOUNCE, TIMER_TELEMETRY,
    TIMER_TOKENS, TIMER_TOP_AUTO_HIDE, TIMER_TRAY_HOVER, WM_APP_SCAN_DONE,
};
use crate::d2d::theme_for;
use crate::dashboard::{DashboardView, Tab, TelemetryRepaintMode};
use crate::launcher;
use crate::pricing::ModelRate;
use crate::quota;
use crate::stats::{self, DateScope, IncrementalScanner, ScanDelta, ScanHints, ScanPatch, ScanSnapshot};
use crate::telemetry::{
    apply_pill_topmost, broadcast_prefs_sync, compact_heap_and_trim_working_set,
    copy_text_to_clipboard, get_work_area, is_cursor_in_top_auto_hide_zone, is_pill_top_docked,
    monitor_index_for_point, save_user_prefs, set_coalesced_timer, window_dpi_scale, DirWatcher,
    UserPrefs, WatcherHints, PILL_ITEM_CPU, PILL_ITEM_QUOTA, PILL_ITEM_RAM,
};

use super::window::broadcast_meta_sync;
use super::AppState;

const ASYNC_PENDING_HINT_CAP: usize = 64;

pub(crate) enum PendingAsyncScan {
    Hints {
        hints: ScanHints,
        date_rolled: bool,
    },
    Full {
        force: bool,
        reload_session_meta: bool,
        date_rolled: bool,
    },
}

impl PendingAsyncScan {
    fn merge(&mut self, incoming: PendingAsyncScan) {
        match (self, incoming) {
            (
                PendingAsyncScan::Full {
                    force: f1,
                    reload_session_meta: r1,
                    date_rolled: d1,
                },
                PendingAsyncScan::Full {
                    force: f2,
                    reload_session_meta: r2,
                    date_rolled: d2,
                },
            ) => {
                *f1 |= f2;
                *r1 |= r2;
                *d1 |= d2;
            }
            (
                PendingAsyncScan::Full {
                    date_rolled: d1, ..
                },
                PendingAsyncScan::Hints {
                    date_rolled: d2, ..
                },
            ) => {
                *d1 |= d2;
            }
            (
                slot @ PendingAsyncScan::Hints { .. },
                PendingAsyncScan::Full {
                    force,
                    reload_session_meta,
                    date_rolled,
                },
            ) => {
                let prev_dr = match slot {
                    PendingAsyncScan::Hints { date_rolled: d, .. } => *d,
                    PendingAsyncScan::Full { date_rolled: d, .. } => *d,
                };
                *slot = PendingAsyncScan::Full {
                    force,
                    reload_session_meta,
                    date_rolled: prev_dr | date_rolled,
                };
            }
            (
                PendingAsyncScan::Hints {
                    hints: h1,
                    date_rolled: d1,
                },
                PendingAsyncScan::Hints {
                    hints: h2,
                    date_rolled: d2,
                },
            ) => {
                *d1 |= d2;
                h1.has_companion_change |= h2.has_companion_change;
                if h1.overflow || h2.overflow {
                    h1.overflow = true;
                    h1.paths.clear();
                } else {
                    for p in h2.paths {
                        if !h1.paths.iter().any(|e| e == &p) {
                            if h1.paths.len() >= ASYNC_PENDING_HINT_CAP {
                                h1.overflow = true;
                                h1.paths.clear();
                                break;
                            }
                            h1.paths.push(p);
                        }
                    }
                }
            }
        }
    }
}

enum AsyncScanJob {
    Hints(ScanHints),
    Full { reload_session_meta: bool },
}

struct AsyncScanRequest {
    scanner: IncrementalScanner,
    job: AsyncScanJob,
    force: bool,
    date_rolled: bool,
}

struct AsyncScanResponse {
    scanner: IncrementalScanner,
    delta: ScanDelta,
    patch: ScanPatch,
    force: bool,
    date_rolled: bool,
}

/// Single persistent background scanner thread so periodic scans and debounced monthly archive
/// persistence never block the Win32 UI message pump (`GetMessageW` / `WndProc`).
pub(crate) struct AsyncScanWorker {
    req_tx: Option<mpsc::Sender<Box<AsyncScanRequest>>>,
    resp_rx: mpsc::Receiver<Box<AsyncScanResponse>>,
    join: Option<JoinHandle<()>>,
}

impl AsyncScanWorker {
    fn start(notify_hwnd: HWND) -> Option<Self> {
        if notify_hwnd.0.is_null() {
            return None;
        }
        let (req_tx, req_rx) = mpsc::channel::<Box<AsyncScanRequest>>();
        let (resp_tx, resp_rx) = mpsc::channel::<Box<AsyncScanResponse>>();
        let hwnd_raw = notify_hwnd.0 as isize;
        let join = std::thread::Builder::new()
            .name("gauge-scan".to_string())
            .stack_size(512 * 1024)
            .spawn(move || {
                let target_hwnd = HWND(hwnd_raw as *mut core::ffi::c_void);
                while let Ok(req) = req_rx.recv() {
                    let AsyncScanRequest {
                        mut scanner,
                        job,
                        force,
                        date_rolled,
                    } = *req;
                    let (delta, patch) = match std::panic::catch_unwind(
                        std::panic::AssertUnwindSafe(|| match job {
                            AsyncScanJob::Hints(hints) => {
                                scanner.scan_with_hints_detached(&hints)
                            }
                            AsyncScanJob::Full { reload_session_meta } => {
                                if reload_session_meta {
                                    scanner.reload_session_meta();
                                }
                                scanner.scan_if_changed_detached()
                            }
                        }),
                    ) {
                        Ok(res) => res,
                        Err(_) => (
                            ScanDelta::default(),
                            ScanPatch::Idle {
                                expired_running: Vec::new(),
                                scan_ms: 0.0,
                            },
                        ),
                    };
                    let send_ok = resp_tx
                        .send(Box::new(AsyncScanResponse {
                            scanner,
                            delta,
                            patch,
                            force,
                            date_rolled,
                        }))
                        .is_ok();
                    if send_ok {
                        // SAFETY:
                        // Operation: `PostMessageW` posts custom pointer-free `WM_APP_SCAN_DONE`
                        // (`WPARAM(0)`, `LPARAM(0)`) to the UI thread window.
                        // Contract (Win32 `PostMessageW`): thread-safe across threads; `target_hwnd`
                        // is verified non-null on worker creation and `AsyncScanWorker::drop` joins
                        // this thread before `WM_DESTROY` finishes (even if racing, Win32 safely
                        // rejects invalid HWNDs with an error without UB).
                        unsafe {
                            let _ = PostMessageW(
                                target_hwnd,
                                WM_APP_SCAN_DONE,
                                WPARAM(0),
                                LPARAM(0),
                            );
                        }
                    }
                }
            })
            .ok()?;
        Some(Self {
            req_tx: Some(req_tx),
            resp_rx,
            join: Some(join),
        })
    }

    fn send(&self, req: Box<AsyncScanRequest>) -> std::result::Result<(), Box<AsyncScanRequest>> {
        if let Some(tx) = &self.req_tx {
            tx.send(req).map_err(|e| e.0)
        } else {
            Err(req)
        }
    }

    fn try_recv(&self) -> Option<Box<AsyncScanResponse>> {
        self.resp_rx.try_recv().ok()
    }

    fn recv_blocking(&self) -> Option<Box<AsyncScanResponse>> {
        self.resp_rx.recv().ok()
    }
}

impl Drop for AsyncScanWorker {
    fn drop(&mut self) {
        self.req_tx.take();
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

impl AppState {
    pub(crate) fn to_prefs(&self) -> UserPrefs {
        UserPrefs {
            light_theme: self.light_theme,
            mini: (self.pill_items & (PILL_ITEM_CPU | PILL_ITEM_RAM)) == 0,
            topmost: self.topmost,
            human: self.human,
            cost_mode: self.dash_view.as_ref().map(|v| v.cost_mode).unwrap_or(self.cost_mode),
            group_subagents: self
                .dash_view
                .as_ref()
                .map(|v| v.group_subagents)
                .unwrap_or(self.group_subagents),
            privacy_mode: self
                .dash_view
                .as_ref()
                .map(|v| v.privacy_mode)
                .unwrap_or(self.privacy_mode),
            pill_visible: self.pill_visible,
            tray_hover_mode: self.tray_hover_mode,
            dock_anchor: self.dock_anchor,
            top_auto_hide: self.top_auto_hide,
            notifications_enabled: self.notifications_enabled,
            hide_on_fullscreen: self.hide_on_fullscreen,
            monitor_index: self.monitor_index,
            fresh_only: self.dash_view.as_ref().map(|v| v.fresh_only).unwrap_or(self.fresh_only),
            date_scope: self.dash_view.as_ref().map(|v| v.scope).unwrap_or(self.date_scope).to_u8(),
            pill_metric: 0,
            pill_items: self.pill_items,
            custom_pos: self.custom_pos,
            terminal_preset: self.terminal_preset.to_u8(),
            terminal_new_window: self.terminal_new_window,
            terminal_keep_open: self.terminal_keep_open,
            terminal_wt_profile: self.terminal_wt_profile.clone(),
        }
    }

    pub(crate) fn persist_and_sync(&mut self, sender: HWND) {
        let p = self.to_prefs();
        self.cost_mode = p.cost_mode;
        self.group_subagents = p.group_subagents;
        self.privacy_mode = p.privacy_mode;
        self.fresh_only = p.fresh_only;
        self.date_scope = DateScope::from_u8(p.date_scope);
        self.pill_items = p.pill_items;
        if self.demo_mode || self.self_test_mode {
            return;
        }
        save_user_prefs(&p);
        broadcast_prefs_sync(sender);
    }

    pub(crate) fn apply_synced_prefs(&mut self, p: UserPrefs) {
        self.light_theme = p.light_theme;
        self.topmost = p.topmost;
        self.human = p.human;
        self.cost_mode = p.cost_mode;
        self.group_subagents = p.group_subagents;
        self.privacy_mode = p.privacy_mode;
        self.pill_visible = p.pill_visible;
        if self.tray_hover_mode != p.tray_hover_mode {
            self.tray_hover_mode = p.tray_hover_mode;
            self.tray_hover_shown = false;
            self.tray_hover_leave_since = None;
            self.tray_pin_retries = 6;
            if !self.pill_hwnd.0.is_null() {
                unsafe {
                    let _ = KillTimer(self.pill_hwnd, TIMER_TRAY_HOVER);
                }
            }
        }
        if self.dock_anchor != p.dock_anchor || self.top_auto_hide != p.top_auto_hide {
            self.dock_anchor = p.dock_anchor;
            self.top_auto_hide = p.top_auto_hide;
            self.top_peek_expanded = false;
            self.top_peek_leave_since = None;
            self.pill_renderer.invalidate_position();
            if !self.pill_hwnd.0.is_null() {
                unsafe {
                    let _ = KillTimer(self.pill_hwnd, TIMER_TOP_AUTO_HIDE);
                }
            }
        }
        self.notifications_enabled = p.notifications_enabled;
        self.hide_on_fullscreen = p.hide_on_fullscreen;
        self.monitor_index = p.monitor_index;
        self.fresh_only = p.fresh_only;
        self.date_scope = DateScope::from_u8(p.date_scope);
        self.pill_items = p.pill_items;
        self.custom_pos = p.custom_pos;
        self.terminal_preset = launcher::TerminalPreset::from_u8(p.terminal_preset);
        self.terminal_new_window = p.terminal_new_window;
        self.terminal_keep_open = p.terminal_keep_open;
        self.terminal_wt_profile = p.terminal_wt_profile;
        if let Some(view) = &mut self.dash_view {
            view.cost_mode = p.cost_mode;
            view.group_subagents = p.group_subagents;
            view.privacy_mode = p.privacy_mode;
            view.fresh_only = p.fresh_only;
            if view.scope != self.date_scope {
                view.scope = self.date_scope;
                view.mark_data_dirty();
            }
        }
    }

    pub(crate) fn should_pill_be_visible(&self) -> bool {
        if self.dashboard_only {
            return false;
        }
        if self.tray_hover_mode {
            self.tray_hover_shown
        } else {
            self.pill_visible && !self.fullscreen_hidden
        }
    }

    pub(crate) fn is_pill_effectively_topmost(&self) -> bool {
        self.topmost || (self.tray_hover_mode && self.tray_hover_shown)
    }

    pub(crate) fn timer_owner_hwnd(&self) -> HWND {
        if self.dashboard_only {
            self.dash_hwnd.unwrap_or_default()
        } else {
            self.pill_hwnd
        }
    }

    pub(crate) fn cancel_search_debounce(&mut self, hwnd: HWND) {
        if self.search_debounce_armed {
            self.search_debounce_armed = false;
            if !hwnd.0.is_null() {
                unsafe {
                    let _ = KillTimer(hwnd, TIMER_SEARCH_DEBOUNCE);
                }
            }
        }
    }

    pub(crate) fn flush_search_debounce(&mut self, hwnd: HWND) {
        if !self.search_debounce_armed {
            return;
        }
        self.cancel_search_debounce(hwnd);
        if self.pricing_edits.suppress_search_change {
            return;
        }
        let q = self.pricing_edits.read_search_text();
        if let Some(view) = &mut self.dash_view {
            if view.search_query != q {
                view.search_query = q;
                view.scroll_rows = 0;
                self.invalidate_dashboard();
            }
        }
    }

    pub(crate) fn take_pending_win11_frame(&mut self) -> Option<(bool, u32)> {
        let th = theme_for(self.light_theme);
        if self.dash_frame_dark == Some(th.is_dark) {
            None
        } else {
            self.dash_frame_dark = Some(th.is_dark);
            Some((th.is_dark, th.caption_colorref))
        }
    }

    #[inline]
    pub(crate) fn alert_level_u8(&self) -> u8 {
        match self.cached_alert_severity {
            quota::AlertSeverity::Normal => 0,
            quota::AlertSeverity::Warn => 1,
            quota::AlertSeverity::Critical => 2,
        }
    }

    pub(crate) fn scan_has_running_session(snapshot: &ScanSnapshot) -> bool {
        snapshot
            .sessions
            .iter()
            .any(|s| s.is_running_hint && !s.is_archived)
    }

    pub(crate) fn refresh_running_session_cache(&mut self) {
        self.has_running_session = Self::scan_has_running_session(&self.snapshot);
    }

    #[inline]
    pub(crate) fn has_active_running_session(&self) -> bool {
        self.has_running_session
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn compute_timer_intervals(
        paused_power: bool,
        dash_visible: bool,
        pill_vis: bool,
        pill_needs_cpu: bool,
        pill_needs_ram: bool,
        fullscreen_hidden: bool,
        tray_hover_mode: bool,
        pill_visible: bool,
        hide_on_fullscreen: bool,
        pill_eff_topmost: bool,
        tray_pin_retries: u8,
        recent_active: bool,
        has_running: bool,
        watcher_healthy: bool,
    ) -> (u32, u32) {
        if paused_power {
            // Zero periodic wakeups while screen is locked or monitor is powered off;
            // unlock/resume triggers an immediate refresh.
            return (0, 0);
        }
        let pill_needs_sys = pill_needs_cpu || pill_needs_ram;
        let desired_tel_ms: u32 = if dash_visible {
            1000
        } else if pill_vis && pill_needs_cpu {
            1000
        } else if pill_vis && pill_needs_ram {
            2000
        } else if fullscreen_hidden && !tray_hover_mode && pill_visible && hide_on_fullscreen {
            // Lightweight guard so exiting fullscreen restores the pill promptly without sampling telemetry.
            2000
        } else if pill_vis && !pill_needs_sys {
            if hide_on_fullscreen
                || pill_eff_topmost
                || tray_pin_retries > 0
                || recent_active
                || has_running
            {
                3000
            } else {
                0
            }
        } else if tray_pin_retries > 0 {
            1000
        } else {
            0
        };

        // Health-aware safety fallback polling alongside instant `DirWatcher` targeted hints:
        // Healthy watcher: 30s active / 60s idle (running hints expire every 10s with 0 syscalls).
        // Unhealthy/unavailable watcher: 3s active / 15s idle / 30s hidden.
        let desired_tok_ms: u32 = if watcher_healthy {
            if dash_visible || has_running || recent_active {
                30_000
            } else {
                60_000
            }
        } else if dash_visible || has_running || recent_active {
            3_000
        } else if !pill_vis {
            30_000
        } else {
            15_000
        };

        (desired_tel_ms, desired_tok_ms)
    }

    pub(crate) fn compute_next_midnight_check(now_inst: Instant, now_local: chrono::DateTime<Local>) -> Instant {
        let secs_since_midnight =
            now_local.hour() * 3600 + now_local.minute() * 60 + now_local.second();
        let secs_until_midnight = 86_400u32.saturating_sub(secs_since_midnight);
        let step = if secs_until_midnight <= 35 {
            1
        } else {
            30.min(secs_until_midnight.saturating_sub(30).max(1))
        };
        now_inst + Duration::from_secs(step as u64)
    }

    pub(crate) fn ensure_today_key(&mut self) -> bool {
        let now_inst = Instant::now();
        if now_inst < self.next_midnight_check {
            return false;
        }
        let now_local = Local::now();
        self.next_midnight_check = Self::compute_next_midnight_check(now_inst, now_local);
        let today = now_local.date_naive();
        if today != self.cached_today_date {
            self.cached_today_date = today;
            self.cached_today_key = today.format("%Y-%m-%d").to_string();
            self.snapshot_gen = self.snapshot_gen.wrapping_add(1);
            let wk = stats::iso_week_key(today);
            let tk = self.cached_today_key.clone();
            self.fired_alerts
                .retain(|k| k.contains(&tk) || k.contains(&wk));
            return true;
        }
        false
    }

    /// Reconciles `TIMER_TELEMETRY` and `TIMER_TOKENS` intervals against current visibility,
    /// pill display items, session activity, lock state, and monitor power state using Windows
    /// coalescable timers (`SetCoalescableTimer`).
    pub(crate) fn sync_timers(&mut self) {
        if self.self_test_mode {
            return;
        }
        let hwnd = self.timer_owner_hwnd();
        if hwnd.0.is_null() {
            return;
        }

        let paused_power = self.session_locked || self.display_off;
        let pill_vis = self.should_pill_be_visible();
        let peek_collapsed = self.is_top_peek_collapsed();
        let pill_needs_cpu = !peek_collapsed && (self.pill_items & PILL_ITEM_CPU) != 0;
        let pill_needs_ram = !peek_collapsed && (self.pill_items & PILL_ITEM_RAM) != 0;
        let recent_active = self
            .recent_activity_until
            .is_some_and(|t| Instant::now() < t);
        let has_running = self.has_active_running_session();
        let watcher_healthy = self.dir_watcher.as_ref().is_some_and(DirWatcher::is_healthy);

        let local_dash_vis = self.dashboard_only && self.dash_visible;
        let (desired_tel_ms, desired_tok_ms) = Self::compute_timer_intervals(
            paused_power,
            local_dash_vis,
            pill_vis,
            pill_needs_cpu,
            pill_needs_ram,
            self.fullscreen_hidden,
            self.tray_hover_mode,
            self.pill_visible,
            self.hide_on_fullscreen,
            self.is_pill_effectively_topmost(),
            self.tray_pin_retries,
            recent_active,
            has_running,
            watcher_healthy,
        );

        if desired_tel_ms != self.telemetry_timer_ms {
            if desired_tel_ms == 0 {
                unsafe {
                    let _ = KillTimer(hwnd, TIMER_TELEMETRY);
                }
            } else {
                let tol = match desired_tel_ms {
                    0..=1000 => 250,
                    1001..=2000 => 500,
                    _ => 1000,
                };
                set_coalesced_timer(hwnd, TIMER_TELEMETRY, desired_tel_ms, tol);
            }
            self.telemetry_timer_ms = desired_tel_ms;
        }

        if desired_tok_ms != self.tokens_timer_ms {
            if desired_tok_ms == 0 {
                unsafe {
                    let _ = KillTimer(hwnd, TIMER_TOKENS);
                }
            } else {
                let tol = match desired_tok_ms {
                    0..=3000 => 500,
                    3001..=15000 => 2000,
                    15001..=30000 => 5000,
                    _ => 10_000,
                };
                set_coalesced_timer(hwnd, TIMER_TOKENS, desired_tok_ms, tol);
            }
            self.tokens_timer_ms = desired_tok_ms;
        }
    }

    pub(crate) fn is_top_auto_hide_active(&self) -> bool {
        if self.dashboard_only || self.self_test_mode || self.tray_hover_mode || !self.top_auto_hide
        {
            return false;
        }
        let scale = (self.pill_dpi / 96.0).max(0.5);
        let sh = self.pill_renderer.shadow_px();
        let work = get_work_area(self.monitor_index);
        is_pill_top_docked(work, self.dock_anchor, self.custom_pos, sh, scale)
    }

    pub(crate) fn is_top_peek_collapsed(&self) -> bool {
        self.is_top_auto_hide_active()
            && !self.top_peek_expanded
            && !self.dragging
            && !self.pill_menu_open
    }

    pub(crate) fn expand_top_peek(&mut self) {
        if !self.is_top_auto_hide_active() || self.pill_hwnd.0.is_null() {
            return;
        }
        self.top_peek_leave_since = None;
        if !self.top_peek_expanded {
            self.top_peek_expanded = true;
            if self.telemetry_timer_ms == 0
                && (self.pill_items & (PILL_ITEM_CPU | PILL_ITEM_RAM)) != 0
            {
                self.telemetry.sample();
            }
            self.redraw_pill();
            if self.topmost {
                apply_pill_topmost(self.pill_hwnd, true, false);
            }
            set_coalesced_timer(self.pill_hwnd, TIMER_TOP_AUTO_HIDE, 125, 25);
            self.sync_timers();
        }
    }

    pub(crate) fn collapse_top_peek(&mut self) {
        self.top_peek_expanded = false;
        self.top_peek_leave_since = None;
        self.pill_hovered = false;
        if !self.pill_hwnd.0.is_null() {
            unsafe {
                let _ = KillTimer(self.pill_hwnd, TIMER_TOP_AUTO_HIDE);
            }
        }
        self.redraw_pill();
        self.sync_timers();
    }

    pub(crate) fn tick_top_auto_hide_guard(&mut self) {
        if !self.is_top_auto_hide_active() || !self.top_peek_expanded || self.pill_hwnd.0.is_null() {
            if !self.pill_hwnd.0.is_null() {
                unsafe {
                    let _ = KillTimer(self.pill_hwnd, TIMER_TOP_AUTO_HIDE);
                }
            }
            return;
        }
        if self.pill_menu_open || self.dragging {
            self.top_peek_leave_since = None;
            return;
        }
        let mut pt = POINT::default();
        unsafe {
            if GetCursorPos(&mut pt).is_err() {
                return;
            }
        }
        let (pw, ph) = self.pill_renderer.size_px();
        let sh = self.pill_renderer.shadow_px();
        let scale = (self.pill_dpi / 96.0).max(0.5);
        let mon_idx = monitor_index_for_point(self.pill_pos.0 + pw / 2, self.pill_pos.1 + ph / 2)
            .unwrap_or(self.monitor_index);
        let work = get_work_area(mon_idx);
        if is_cursor_in_top_auto_hide_zone((pt.x, pt.y), work.top, self.pill_pos, pw, ph, sh, scale)
        {
            self.top_peek_leave_since = None;
        } else {
            match self.top_peek_leave_since {
                None => self.top_peek_leave_since = Some(Instant::now()),
                Some(t0) if t0.elapsed() >= Duration::from_millis(320) => {
                    self.collapse_top_peek();
                }
                _ => {}
            }
        }
    }

    pub(crate) fn redraw_pill(&mut self) {
        if self.pill_hwnd.0.is_null() || !self.should_pill_be_visible() {
            return;
        }
        let flyout_anchor = if self.tray_hover_mode {
            self.tray_hover_icon_rect
        } else {
            None
        };
        let dpi = if flyout_anchor.is_some() {
            self.tray_hover_dpi
        } else {
            self.pill_dpi
        };
        let recent = self
            .recent_activity_until
            .map(|t| Instant::now() < t)
            .unwrap_or(false);
        let top_peek_collapsed = self.is_top_peek_collapsed();
        if let Ok(pos) = self.pill_renderer.render(
            self.pill_hwnd,
            dpi,
            self.monitor_index,
            self.dock_anchor,
            self.custom_pos,
            flyout_anchor,
            top_peek_collapsed,
            self.light_theme,
            self.pill_hovered,
            self.dash_visible,
            recent,
            self.pill_items,
            &self.cached_today_key,
            self.cached_alert_severity,
            self.snapshot_gen,
            &self.snapshot,
            &self.telemetry,
        ) {
            self.pill_pos = pos;
        }
    }

    /// Returns `true` if `redraw_pill()` was already performed during a hidden -> visible transition.
    pub(crate) fn apply_pill_visibility(&mut self) -> bool {
        if self.dashboard_only || self.pill_hwnd.0.is_null() {
            return false;
        }
        let should_show = self.should_pill_be_visible();
        let mut redrew = false;
        unsafe {
            let currently_visible = IsWindowVisible(self.pill_hwnd).as_bool();
            if should_show && !currently_visible {
                let _ = KillTimer(self.pill_hwnd, TIMER_PILL_SURFACE_IDLE);
                if self.telemetry_timer_ms == 0
                    && (self.pill_items & (PILL_ITEM_CPU | PILL_ITEM_RAM)) != 0
                {
                    self.telemetry.sample();
                }
                self.redraw_pill();
                redrew = true;
                let _ = ShowWindow(self.pill_hwnd, SW_SHOWNOACTIVATE);
                if self.is_pill_effectively_topmost() {
                    apply_pill_topmost(self.pill_hwnd, true, true);
                }
            } else if !should_show && currently_visible {
                let _ = ShowWindow(self.pill_hwnd, SW_HIDE);
                if !self.tray_hover_mode {
                    let _ = KillTimer(self.pill_hwnd, TIMER_PILL_SURFACE_IDLE);
                    if self.pill_renderer.release_surface() {
                        compact_heap_and_trim_working_set();
                    }
                }
            }
        }
        self.sync_timers();
        redrew
    }

    pub(crate) fn check_fullscreen_guard(&mut self) {
        if self.dashboard_only || self.self_test_mode || self.tray_hover_mode || !self.pill_visible {
            return;
        }
        let want_hidden =
            self.hide_on_fullscreen && self.fullscreen_probe.check(Instant::now());
        if want_hidden != self.fullscreen_hidden {
            self.fullscreen_hidden = want_hidden;
            self.apply_pill_visibility();
        }
    }

    pub(crate) fn invalidate_dashboard(&self) {
        if self.dash_visible {
            if let Some(hwnd) = self.dash_hwnd {
                unsafe {
                    let _ = InvalidateRect(hwnd, None, false);
                }
            }
        }
    }

    pub(crate) fn on_telemetry_tick(&mut self) -> bool {
        if self.session_locked || self.display_off {
            self.sync_timers();
            return false;
        }
        let now = Instant::now();
        let date_rolled = self.ensure_today_key();
        if date_rolled {
            if let Some(view) = &mut self.dash_view {
                view.mark_data_dirty();
            }
            self.sync_tray_and_alerts();
        }
        let pill_vis = self.should_pill_be_visible();
        let pill_needs_sys = (self.pill_items & (PILL_ITEM_CPU | PILL_ITEM_RAM)) != 0;
        let local_dash_vis = self.dashboard_only && self.dash_visible;
        let sampled = local_dash_vis || (pill_vis && pill_needs_sys);
        if sampled {
            self.telemetry.sample();
        }

        let mut need_pill_redraw = (sampled && pill_needs_sys) || date_rolled;

        // If the out-of-process dashboard died externally (e.g. Task Manager), clear the pill rim glow.
        if !self.dashboard_only && self.dash_visible {
            let still_open = unsafe {
                FindWindowW(w!("GaugeDashboardClass"), None)
                    .map(|h| !h.0.is_null() && IsWindowVisible(h).as_bool())
                    .unwrap_or(false)
            };
            if !still_open {
                self.dash_visible = false;
                need_pill_redraw = true;
            }
        }

        // Zero-syscall O(active) expiry of stale running badges every 10s so TIMER_TOKENS can
        // safely stay at 30s/60s when DirWatcher is healthy.
        if now.duration_since(self.last_running_expire_check) >= Duration::from_secs(10) {
            self.last_running_expire_check = now;
            if let Some(scanner) = self.scanner.as_mut() {
                if scanner.expire_running_hints_only(&mut self.snapshot) {
                    self.refresh_running_session_cache();
                    self.snapshot_gen = self.snapshot_gen.wrapping_add(1);
                    if let Some(view) = &mut self.dash_view {
                        view.mark_data_dirty();
                    }
                    self.invalidate_dashboard();
                    need_pill_redraw = true;
                }
            }
        }

        // Keep quota staleness fresh on minute rollover even if CPU/RAM telemetry is disabled.
        if pill_vis
            && (self.pill_items & PILL_ITEM_QUOTA) != 0
            && (self.snapshot.statusline.is_some() || !self.snapshot.quota_providers.is_empty())
        {
            let minute = Utc::now().timestamp() / 60;
            if minute != self.last_quota_minute {
                self.last_quota_minute = minute;
                need_pill_redraw = true;
            }
        }

        // Expire recent_activity_until cleanly so idle timer backoff & pill dot settle.
        if self.recent_activity_until.is_some_and(|t| now >= t) {
            self.recent_activity_until = None;
            need_pill_redraw = true;
        }

        if self.tray_pin_retries > 0 {
            self.sync_tray_taskbar_pin();
        }
        self.check_fullscreen_guard();
        if need_pill_redraw && self.should_pill_be_visible() {
            self.redraw_pill();
        }
        if self.dash_visible {
            if let (Some(hwnd), Some(view)) = (self.dash_hwnd, &mut self.dash_view) {
                if view.active_tab == Tab::System {
                    self.telemetry.refresh_self_private_mb();
                }
                match view.on_telemetry_tick(&self.telemetry) {
                    TelemetryRepaintMode::Skip => {}
                    TelemetryRepaintMode::PartialHero => {
                        let dpi = window_dpi_scale(hwnd) * 96.0;
                        let ok = if let (Some(factories), Some(fonts)) = (&self.factories, &self.fonts) {
                            view.repaint_hero_telemetry_only(
                                factories,
                                fonts,
                                hwnd,
                                dpi,
                                &self.telemetry,
                                self.light_theme,
                            )
                        } else {
                            Err(windows::core::Error::empty())
                        };
                        if ok.is_err() {
                            unsafe {
                                let _ = InvalidateRect(hwnd, None, false);
                            }
                        }
                    }
                    TelemetryRepaintMode::Full => {
                        unsafe {
                            let _ = InvalidateRect(hwnd, None, false);
                        }
                    }
                }
            }
        }
        self.sync_timers();

        // Throttle periodic Z-order health scan from 5s -> 15s (event-driven checks stay immediate).
        if !self.dashboard_only
            && self.is_pill_effectively_topmost()
            && self.should_pill_be_visible()
            && now.duration_since(self.last_topmost_check) >= Duration::from_secs(15)
        {
            self.last_topmost_check = now;
            true
        } else {
            false
        }
    }

    pub(crate) fn schedule_watcher_refresh(&mut self, hwnd: HWND) {
        if self.files_debounce_armed || self.self_test_mode || hwnd.0.is_null() {
            return;
        }
        let debounce_ms: u32 = if self.dash_visible { 1_500 } else { 2_500 };
        let elapsed_ms = self.last_scan_at.elapsed().as_millis().min(u32::MAX as u128) as u32;
        let cooldown_rem_ms = 2_000u32.saturating_sub(elapsed_ms);
        let delay_ms = debounce_ms.max(cooldown_rem_ms);
        self.files_debounce_armed = true;
        set_coalesced_timer(hwnd, TIMER_FILES_DEBOUNCE, delay_ms, 250);
    }

    pub(crate) fn apply_scan_delta(&mut self, delta: ScanDelta, force: bool, date_rolled: bool) {
        self.last_scan_at = Instant::now();
        let changed = force || date_rolled || delta.changed || delta.running_changed;
        if changed {
            self.refresh_running_session_cache();
            self.snapshot_gen = self.snapshot_gen.wrapping_add(1);
            let cur_tot = self.snapshot.agg.total.total_tokens();
            if cur_tot != self.last_total_tokens {
                self.last_total_tokens = cur_tot;
                self.recent_activity_until = Some(Instant::now() + Duration::from_secs(8));
            }
            if let Some(view) = &mut self.dash_view {
                view.mark_data_dirty();
            }
            self.sync_tray_and_alerts();
            self.redraw_pill();
            self.invalidate_dashboard();
        }
        self.sync_timers();
    }

    /// Reclaims `self.scanner` if a background scan is currently in-flight.
    /// When `apply_ui` is true, dispatches full UI/tray/timer side effects via `apply_scan_delta`
    /// (set `apply_ui = false` on shutdown/suspend or when an immediate sync scan will follow).
    fn reclaim_scanner_blocking(&mut self, apply_ui: bool) {
        if self.scanner.is_some() {
            return;
        }
        let resp = self
            .scan_worker
            .as_ref()
            .and_then(AsyncScanWorker::recv_blocking);
        if let Some(resp) = resp {
            self.scanner = Some(resp.scanner);
            resp.patch.apply_to(&mut self.snapshot);
            if apply_ui {
                self.apply_scan_delta(resp.delta, resp.force, resp.date_rolled);
            } else {
                self.last_scan_at = Instant::now();
                if resp.delta.changed || resp.delta.running_changed {
                    self.refresh_running_session_cache();
                    self.snapshot_gen = self.snapshot_gen.wrapping_add(1);
                    if let Some(view) = &mut self.dash_view {
                        view.mark_data_dirty();
                    }
                }
            }
        }
    }

    /// Ensures `self.scanner` is back on the UI thread without panicking inside `WndProc`.
    pub(crate) fn try_scanner_mut_blocking(
        &mut self,
        apply_ui: bool,
    ) -> Option<&mut IncrementalScanner> {
        self.reclaim_scanner_blocking(apply_ui);
        self.scanner.as_mut()
    }

    /// Flushes debounced archive changes safely (reclaiming the scanner if a background scan is
    /// in flight). Use on suspend/endsession/shutdown.
    pub(crate) fn flush_archive_blocking(&mut self) {
        if let Some(sc) = self.try_scanner_mut_blocking(false) {
            sc.flush_archive();
        }
    }

    /// Stops the background scan worker thread cleanly and flushes any pending archive writes.
    pub(crate) fn shutdown_scanner_and_flush(&mut self) {
        self.pending_async_scan = None;
        self.flush_archive_blocking();
        self.scan_worker.take();
    }

    /// Non-blocking drain of a completed background scan response.
    /// Recovers cleanly even if a `WM_APP_SCAN_DONE` wakeup was dropped or skipped during a
    /// re-entrant `with_app` borrow, preventing `self.scanner` from stalling at `None`.
    fn try_reclaim_finished_async_scan(&mut self) -> bool {
        let Some(resp) = self.scan_worker.as_ref().and_then(AsyncScanWorker::try_recv) else {
            return false;
        };
        self.scanner = Some(resp.scanner);
        resp.patch.apply_to(&mut self.snapshot);
        self.apply_scan_delta(resp.delta, resp.force, resp.date_rolled);
        true
    }

    fn dispatch_or_queue_async_scan(&mut self, mut pending: PendingAsyncScan) {
        if self.self_test_mode {
            self.execute_pending_sync(pending);
            return;
        }
        let owner = self.timer_owner_hwnd();
        if owner.0.is_null() {
            self.execute_pending_sync(pending);
            return;
        }
        if self.scanner.is_none() {
            let _ = self.try_reclaim_finished_async_scan();
        }
        if self.scanner.is_none() {
            if let Some(existing) = &mut self.pending_async_scan {
                existing.merge(pending);
            } else {
                self.pending_async_scan = Some(pending);
            }
            return;
        }
        if let Some(queued) = self.pending_async_scan.take() {
            pending.merge(queued);
        }
        if self.scan_worker.is_none() {
            self.scan_worker = AsyncScanWorker::start(owner);
        }
        if self.scan_worker.is_none() {
            self.execute_pending_sync(pending);
            return;
        }
        let Some(scanner) = self.scanner.take() else {
            return;
        };
        let (job, force, date_rolled) = match pending {
            PendingAsyncScan::Hints { hints, date_rolled } => {
                (AsyncScanJob::Hints(hints), false, date_rolled)
            }
            PendingAsyncScan::Full {
                force,
                reload_session_meta,
                date_rolled,
            } => (
                AsyncScanJob::Full {
                    reload_session_meta,
                },
                force,
                date_rolled,
            ),
        };
        let req = Box::new(AsyncScanRequest {
            scanner,
            job,
            force,
            date_rolled,
        });
        if let Err(returned) = self.scan_worker.as_ref().unwrap().send(req) {
            // Worker channel closed unexpectedly: restore scanner and fall back synchronously.
            self.scanner = Some(returned.scanner);
            self.scan_worker = None;
            let fallback = match returned.job {
                AsyncScanJob::Hints(hints) => PendingAsyncScan::Hints {
                    hints,
                    date_rolled: returned.date_rolled,
                },
                AsyncScanJob::Full {
                    reload_session_meta,
                } => PendingAsyncScan::Full {
                    force: returned.force,
                    reload_session_meta,
                    date_rolled: returned.date_rolled,
                },
            };
            self.execute_pending_sync(fallback);
        }
    }

    fn execute_pending_sync(&mut self, mut pending: PendingAsyncScan) {
        // Reclaim any in-flight scan and fold any queued async scan so nothing is stranded or lost.
        self.reclaim_scanner_blocking(false);
        if let Some(queued) = self.pending_async_scan.take() {
            pending.merge(queued);
        }
        let Some(sc) = self.scanner.as_mut() else {
            return;
        };
        match pending {
            PendingAsyncScan::Hints { hints, date_rolled } => {
                let (delta, patch) = sc.scan_with_hints_detached(&hints);
                patch.apply_to(&mut self.snapshot);
                self.apply_scan_delta(delta, false, date_rolled);
            }
            PendingAsyncScan::Full {
                force,
                reload_session_meta,
                date_rolled,
            } => {
                if reload_session_meta {
                    sc.reload_session_meta();
                }
                let (delta, patch) = sc.scan_if_changed_detached();
                patch.apply_to(&mut self.snapshot);
                self.apply_scan_delta(delta, force, date_rolled);
            }
        }
    }

    pub(crate) fn on_async_scan_done(&mut self) {
        let _ = self.try_reclaim_finished_async_scan();
        // Even if a synchronous reclaim already drained `resp_rx` before `WM_APP_SCAN_DONE`
        // arrived, still drain any coalesced `pending_async_scan` while `self.scanner` is idle.
        if self.scanner.is_some() {
            if let Some(next) = self.pending_async_scan.take() {
                self.dispatch_or_queue_async_scan(next);
            }
        }
    }

    pub(crate) fn on_files_debounce_timer(&mut self, hwnd: HWND) {
        self.files_debounce_armed = false;
        if self.demo_mode {
            return;
        }
        let elapsed_ms = self.last_scan_at.elapsed().as_millis().min(u32::MAX as u128) as u32;
        if elapsed_ms < 2_000 {
            let rem = (2_000 - elapsed_ms).max(100);
            self.files_debounce_armed = true;
            set_coalesced_timer(hwnd, TIMER_FILES_DEBOUNCE, rem, 150);
            return;
        }
        let watcher_hints = self
            .dir_watcher
            .as_ref()
            .map(DirWatcher::drain_hints)
            .unwrap_or(WatcherHints {
                paths: Vec::new(),
                overflow: true,
                has_companion_change: false,
            });
        if watcher_hints.is_empty() {
            return;
        }
        let scan_hints = ScanHints {
            paths: watcher_hints.paths,
            overflow: watcher_hints.overflow,
            has_companion_change: watcher_hints.has_companion_change,
        };
        let date_rolled = self.ensure_today_key();
        self.dispatch_or_queue_async_scan(PendingAsyncScan::Hints {
            hints: scan_hints,
            date_rolled,
        });
    }

    pub(crate) fn refresh_tokens(&mut self, force: bool) {
        self.refresh_tokens_impl(force, false, false);
    }

    pub(crate) fn refresh_tokens_with_meta_reload(&mut self) {
        self.refresh_tokens_impl(true, true, false);
    }

    pub(crate) fn refresh_tokens_sync(&mut self, force: bool) {
        self.refresh_tokens_impl(force, false, true);
    }

    fn refresh_tokens_impl(&mut self, force: bool, reload_session_meta: bool, sync_now: bool) {
        if self.demo_mode {
            if force {
                self.redraw_pill();
                self.invalidate_dashboard();
            }
            return;
        }
        if self.files_debounce_armed {
            let owner = self.timer_owner_hwnd();
            if !owner.0.is_null() {
                unsafe {
                    let _ = KillTimer(owner, TIMER_FILES_DEBOUNCE);
                }
            }
            self.files_debounce_armed = false;
        }
        // Drain queued watcher hints BEFORE scanning so any file modified while scanning
        // transitions the queue empty -> non-empty and posts a fresh wakeup.
        if let Some(w) = &self.dir_watcher {
            let _ = w.drain_hints();
        }
        let date_rolled = self.ensure_today_key();
        let job = PendingAsyncScan::Full {
            force,
            reload_session_meta,
            date_rolled,
        };
        if sync_now {
            self.execute_pending_sync(job);
        } else {
            self.dispatch_or_queue_async_scan(job);
        }
    }

    pub(crate) fn lookup_session(&self, cid: &str) -> Option<stats::SessionInfo> {
        self.snapshot
            .sessions
            .iter()
            .find(|s| s.conversation_id == cid)
            .cloned()
    }

    pub(crate) fn notify_banner(&mut self, msg: impl Into<String>, is_err: bool) {
        let text = msg.into();
        if let Some(view) = &mut self.dash_view {
            view.set_banner_status(text, is_err);
        }
        self.invalidate_dashboard();
    }

    pub(crate) fn handle_toggle_pin(&mut self, sender: HWND, cid: &str) {
        if self.demo_mode {
            self.notify_banner("演示模式不写入磁盘", false);
            return;
        }
        let Some(sc) = self.try_scanner_mut_blocking(true) else {
            return;
        };
        match sc.toggle_session_pin(cid) {
            Ok(now_pinned) => {
                self.refresh_tokens_sync(true);
                broadcast_meta_sync(sender);
                self.notify_banner(
                    if now_pinned { "已置顶该会话" } else { "已取消置顶" },
                    false,
                );
            }
            Err(err) => {
                self.notify_banner(err, true);
            }
        }
    }

    pub(crate) fn handle_copy_resume_cmd(&mut self, hwnd: HWND, cid: &str) {
        if self.privacy_mode {
            self.notify_banner("脱敏模式已拦截，按 P 关闭后重试", true);
            return;
        }
        let Some(s) = self.lookup_session(cid) else {
            self.notify_banner("未找到该会话", true);
            return;
        };
        let cap = launcher::classify_resume_capability(&s, &self.snapshot.sessions);
        if !cap.is_direct_resumable() {
            let reason = cap
                .disabled_reason_cn()
                .or_else(|| cap.blocked_reason().map(launcher::BlockedReason::message_cn))
                .unwrap_or("该会话不支持终端恢复");
            self.notify_banner(reason, true);
            return;
        }
        match launcher::format_resume_command_for_session(&s) {
            Ok(cmd) => {
                if copy_text_to_clipboard(hwnd, &cmd) {
                    if let Some(view) = &mut self.dash_view {
                        view.resume_cmd_copied_until =
                            Some(Instant::now() + Duration::from_millis(1600));
                    }
                    let cli_name = launcher::cli_binary_name_for_source(s.source).unwrap_or("终端");
                    self.notify_banner(
                        format!("已复制 {cli_name} 恢复命令，粘贴至终端即可继续"),
                        false,
                    );
                } else {
                    self.notify_banner("写入剪贴板失败", true);
                }
            }
            Err(err) => self.notify_banner(err, true),
        }
    }

    pub(crate) fn handle_open_workspace(&mut self, hwnd: HWND, cid: &str) {
        if self.privacy_mode {
            self.notify_banner("脱敏模式已拦截，按 P 关闭后重试", true);
            return;
        }
        let Some(s) = self.lookup_session(cid) else {
            self.notify_banner("未找到该会话", true);
            return;
        };
        match launcher::open_workspace_folder(hwnd, &s.workspace) {
            Ok(_) => self.notify_banner("已在资源管理器打开工作区目录", false),
            Err(err) => self.notify_banner(err, true),
        }
    }

    pub(crate) fn handle_copy_full_session_id(&mut self, hwnd: HWND, cid: &str) {
        if self.privacy_mode {
            self.notify_banner("脱敏模式已拦截，按 P 关闭后重试", true);
            return;
        }
        if copy_text_to_clipboard(hwnd, cid) {
            self.notify_banner("已复制完整会话 ID", false);
        } else {
            self.notify_banner("写入剪贴板失败", true);
        }
    }

    pub(crate) fn effective_terminal_config(&self) -> launcher::TerminalConfig {
        let wt_profile = {
            let trimmed = self.terminal_wt_profile.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        };
        let base = launcher::TerminalConfig {
            preset: self.terminal_preset,
            wt_profile,
            wt_settings_path: None,
            wt_new_window: self.terminal_new_window,
            keep_shell_open: self.terminal_keep_open,
            shell_exe: None,
            custom: None,
            active_profile: None,
            profiles: Vec::new(),
        };
        launcher::load_effective_terminal_config(base)
    }

    pub(crate) fn sync_terminal_prefs_to_file_if_exists(&self, active_profile: Option<&str>) {
        if let Some(path) = launcher::default_terminal_config_path() {
            let wt_prof = {
                let trimmed = self.terminal_wt_profile.trim();
                if trimmed.is_empty() { None } else { Some(trimmed) }
            };
            let _ = launcher::sync_ui_prefs_to_terminal_json_if_exists(
                &path,
                self.terminal_preset,
                wt_prof,
                self.terminal_new_window,
                self.terminal_keep_open,
                active_profile,
            );
        }
    }

    /// Launches a terminal to resume `cid`. Returns `true` when invoked from the dashboard and
    /// launch succeeds so the dashboard auto-hides (stays open on privacy block or launch error
    /// so the error toast remains visible; emits a quiet tray balloon on workspace fallback).
    pub(crate) fn handle_resume_session(&mut self, hwnd: HWND, cid: &str, from_dashboard: bool) -> bool {
        if self.privacy_mode {
            if from_dashboard {
                self.notify_banner("脱敏模式已拦截，按 P 关闭后重试", true);
            } else if self.notifications_enabled {
                if let Some(tray) = &self.tray {
                    tray.show_balloon("Gauge", "脱敏模式已拦截，请先关闭脱敏模式", false, true);
                }
            }
            return false;
        }
        let Some(s) = self.lookup_session(cid) else {
            self.notify_banner("未找到该会话", true);
            return false;
        };
        let cap = launcher::classify_resume_capability(&s, &self.snapshot.sessions);
        if !cap.is_direct_resumable() {
            let reason = cap
                .disabled_reason_cn()
                .or_else(|| cap.blocked_reason().map(launcher::BlockedReason::message_cn))
                .unwrap_or("该会话不支持终端恢复");
            self.notify_banner(reason, true);
            return false;
        }
        let had_ws_spec = launcher::normalize_workspace_path_str(&s.workspace).is_some();
        let term_cfg = self.effective_terminal_config();
        match launcher::launch_resume_for_session_with_config(&s, &term_cfg) {
            Ok(outcome) => {
                if outcome.workspace_fallback && had_ws_spec {
                    let msg = format!(
                        "原工作区目录不存在，已通过 {} 在用户主目录恢复会话",
                        outcome.backend.label()
                    );
                    if from_dashboard {
                        self.notify_banner(msg, false);
                    } else if self.notifications_enabled {
                        if let Some(tray) = &self.tray {
                            tray.show_balloon("Gauge", &msg, false, false);
                        }
                    }
                    // Auto-hide dashboard on launch; also emit quiet balloon if enabled so user sees fallback notice.
                    if from_dashboard && self.notifications_enabled {
                        if let Some(tray) = &self.tray {
                            tray.show_balloon(
                                "Gauge",
                                "原工作区目录不存在，已在用户主目录恢复会话",
                                false,
                                false,
                            );
                        }
                    }
                    from_dashboard
                } else {
                    if from_dashboard {
                        self.notify_banner(
                            format!("已通过 {} 打开会话", outcome.backend.label()),
                            false,
                        );
                    }
                    from_dashboard
                }
            }
            Err(err) => {
                if err.starts_with("未找到 ") {
                    if let Ok(cmd) = launcher::format_resume_command_for_session(&s) {
                        if copy_text_to_clipboard(hwnd, &cmd) {
                            let cli_name =
                                launcher::cli_binary_name_for_source(s.source).unwrap_or("CLI");
                            let msg = format!("未找到 {cli_name} 命令，已自动复制恢复命令到剪贴板");
                            if from_dashboard {
                                self.notify_banner(msg, true);
                            } else if self.notifications_enabled {
                                if let Some(tray) = &self.tray {
                                    tray.show_balloon("Gauge", &msg, false, true);
                                }
                            }
                            return false;
                        }
                    }
                }
                if from_dashboard {
                    self.notify_banner(err, true);
                } else if self.notifications_enabled {
                    if let Some(tray) = &self.tray {
                        tray.show_balloon("Gauge", &err, false, true);
                    }
                }
                false
            }
        }
    }

    pub(crate) fn load_pricing_row_into_editor(&mut self, idx: usize, focus_price: bool) {
        let Some(row) = self.snapshot.pricing_rows.get(idx).cloned() else {
            return;
        };
        let fields = DashboardView::format_row_fields(&row);
        if let Some(dh) = self.dash_hwnd {
            let dpi = window_dpi_scale(dh) * 96.0;
            self.pricing_edits.ensure_created(dh, dpi, self.light_theme);
        }
        self.pricing_edits.editor_mode = 1;
        self.pricing_edits.set_values(&fields);
        if let Some(view) = &mut self.dash_view {
            view.pricing_selected_model = Some(row.model.clone());
            view.pricing_editing_custom_key = row.custom_key.clone();
        }
        if focus_price {
            self.pricing_edits.focus_field(1);
        }
    }

    pub(crate) fn clear_pricing_editor_for_new(&mut self) {
        if let Some(dh) = self.dash_hwnd {
            let dpi = window_dpi_scale(dh) * 96.0;
            self.pricing_edits.ensure_created(dh, dpi, self.light_theme);
        }
        self.pricing_edits.editor_mode = 1;
        self.pricing_edits
            .set_values(&[String::new(), String::new(), "0.00".into(), String::new(), String::new()]);
        if let Some(view) = &mut self.dash_view {
            view.pricing_selected_model = None;
            view.pricing_editing_custom_key = None;
            view.set_pricing_status("输入模型名（或前缀）与单价，按 Enter 或点保存生效", false);
        }
        self.pricing_edits.focus_field(0);
    }

    pub(crate) fn save_pricing_from_editor(&mut self) {
        if self.demo_mode {
            if let Some(view) = &mut self.dash_view {
                view.set_pricing_status("演示模式不写入 pricing.json", false);
            }
            self.invalidate_dashboard();
            return;
        }
        let vals = self.pricing_edits.read_values();
        let model = vals[0].trim().to_string();
        if model.is_empty() {
            if let Some(view) = &mut self.dash_view {
                view.set_pricing_status("请输入模型名或前缀（如 gemini-4-neon）", true);
            }
            self.pricing_edits.focus_field(0);
            self.invalidate_dashboard();
            return;
        }
        let parse_price = |raw: &str| -> std::result::Result<f64, ()> {
            let cleaned = raw.trim().trim_start_matches('$').trim();
            let v: f64 = cleaned.parse().map_err(|_| ())?;
            if v.is_finite() && v >= 0.0 {
                Ok(v)
            } else {
                Err(())
            }
        };
        let Ok(input) = parse_price(&vals[1]) else {
            if let Some(view) = &mut self.dash_view {
                view.set_pricing_status("「输入 $/1M」格式无效，请输入非负数字", true);
            }
            self.pricing_edits.focus_field(1);
            self.invalidate_dashboard();
            return;
        };
        let cache_read = if vals[2].trim().is_empty() {
            0.0
        } else {
            match parse_price(&vals[2]) {
                Ok(v) => v,
                Err(_) => {
                    if let Some(view) = &mut self.dash_view {
                        view.set_pricing_status("「缓存读 $/1M」格式无效，请输入非负数字", true);
                    }
                    self.pricing_edits.focus_field(2);
                    self.invalidate_dashboard();
                    return;
                }
            }
        };
        let cache_write = if vals[3].trim().is_empty() {
            input
        } else {
            match parse_price(&vals[3]) {
                Ok(v) => v,
                Err(_) => {
                    if let Some(view) = &mut self.dash_view {
                        view.set_pricing_status("「缓存写 $/1M」格式无效，请输入非负数字或留空", true);
                    }
                    self.pricing_edits.focus_field(3);
                    self.invalidate_dashboard();
                    return;
                }
            }
        };
        let Ok(output) = parse_price(&vals[4]) else {
            if let Some(view) = &mut self.dash_view {
                view.set_pricing_status("「输出 $/1M」格式无效，请输入非负数字", true);
            }
            self.pricing_edits.focus_field(4);
            self.invalidate_dashboard();
            return;
        };

        let rate = ModelRate::new(input, cache_read, cache_write, output);
        let Some(sc) = self.try_scanner_mut_blocking(true) else {
            return;
        };
        match sc.upsert_pricing_rule(&model, rate) {
            Ok(()) => {
                self.refresh_tokens_sync(true);
                let matched_idx = self
                    .snapshot
                    .pricing_rows
                    .iter()
                    .position(|r| r.model.eq_ignore_ascii_case(&model));
                if let Some(idx) = matched_idx {
                    self.load_pricing_row_into_editor(idx, false);
                } else if let Some(view) = &mut self.dash_view {
                    view.pricing_selected_model = Some(model.clone());
                    view.pricing_editing_custom_key = Some(model.clone());
                }
                if let Some(view) = &mut self.dash_view {
                    view.set_pricing_status(format!("已保存 {model}，全盘费用已实时重算"), false);
                }
                if let Some(dh) = self.dash_hwnd {
                    broadcast_meta_sync(dh);
                }
                self.invalidate_dashboard();
            }
            Err(err) => {
                if let Some(view) = &mut self.dash_view {
                    view.set_pricing_status(err, true);
                }
                self.invalidate_dashboard();
            }
        }
    }

    pub(crate) fn reset_pricing_from_editor(&mut self) {
        if self.demo_mode {
            if let Some(view) = &mut self.dash_view {
                view.set_pricing_status("演示模式不写入 pricing.json", false);
            }
            self.invalidate_dashboard();
            return;
        }
        let target = self
            .dash_view
            .as_ref()
            .and_then(|v| v.pricing_editing_custom_key.clone())
            .or_else(|| {
                let m = self.pricing_edits.read_values()[0].trim().to_string();
                if m.is_empty() { None } else { Some(m) }
            });
        let Some(key) = target else {
            return;
        };
        let Some(sc) = self.try_scanner_mut_blocking(true) else {
            return;
        };
        match sc.remove_pricing_rule(&key) {
            Ok(true) => {
                let prev_sel = self
                    .dash_view
                    .as_ref()
                    .and_then(|v| v.pricing_selected_model.clone());
                self.refresh_tokens_sync(true);
                let next_idx = prev_sel
                    .as_deref()
                    .and_then(|s| {
                        self.snapshot
                            .pricing_rows
                            .iter()
                            .position(|r| r.model.eq_ignore_ascii_case(s))
                    })
                    .or_else(|| if self.snapshot.pricing_rows.is_empty() { None } else { Some(0) });
                if let Some(idx) = next_idx {
                    self.load_pricing_row_into_editor(idx, false);
                } else {
                    self.clear_pricing_editor_for_new();
                }
                if let Some(view) = &mut self.dash_view {
                    view.set_pricing_status(format!("已移除自定义规则 {key}，恢复默认单价"), false);
                }
                if let Some(dh) = self.dash_hwnd {
                    broadcast_meta_sync(dh);
                }
                self.invalidate_dashboard();
            }
            Ok(false) => {
                if let Some(view) = &mut self.dash_view {
                    view.set_pricing_status("当前模型使用内置单价，无需重置", false);
                }
                self.invalidate_dashboard();
            }
            Err(err) => {
                if let Some(view) = &mut self.dash_view {
                    view.set_pricing_status(err, true);
                }
                self.invalidate_dashboard();
            }
        }
    }

    pub(crate) fn load_budget_into_editor(&mut self) {
        let fields = DashboardView::format_budget_fields(&self.snapshot.budget);
        if let Some(dh) = self.dash_hwnd {
            let dpi = window_dpi_scale(dh) * 96.0;
            self.pricing_edits.ensure_created(dh, dpi, self.light_theme);
        }
        self.pricing_edits.editor_mode = 2;
        self.pricing_edits.set_budget_values(&fields);
    }

    pub(crate) fn save_budget_from_editor(&mut self) {
        if self.demo_mode {
            if let Some(view) = &mut self.dash_view {
                view.set_pricing_status("演示模式不写入 budget.json", false);
            }
            self.invalidate_dashboard();
            return;
        }
        let vals = self.pricing_edits.read_values();
        let parse_usd = |raw: &str| -> std::result::Result<f64, ()> {
            let t = raw.trim().trim_start_matches('$').trim();
            if t.is_empty() {
                return Ok(0.0);
            }
            let v: f64 = t.parse().map_err(|_| ())?;
            if v.is_finite() && v >= 0.0 {
                Ok(v)
            } else {
                Err(())
            }
        };
        let parse_pct = |raw: &str, default_val: f64| -> std::result::Result<f64, ()> {
            let t = raw.trim().trim_end_matches('%').trim();
            if t.is_empty() {
                return Ok(default_val);
            }
            let v: f64 = t.parse().map_err(|_| ())?;
            if v.is_finite() && (1.0..=500.0).contains(&v) {
                Ok(v)
            } else {
                Err(())
            }
        };

        let Ok(daily_usd) = parse_usd(&vals[0]) else {
            if let Some(view) = &mut self.dash_view {
                view.set_pricing_status("「每日预算 ($)」格式无效，请输入非负数字或留空", true);
            }
            self.pricing_edits.focus_field(0);
            self.invalidate_dashboard();
            return;
        };
        let Ok(weekly_usd) = parse_usd(&vals[1]) else {
            if let Some(view) = &mut self.dash_view {
                view.set_pricing_status("「每周预算 ($)」格式无效，请输入非负数字或留空", true);
            }
            self.pricing_edits.focus_field(1);
            self.invalidate_dashboard();
            return;
        };
        let Ok(warn_pct) = parse_pct(&vals[2], 80.0) else {
            if let Some(view) = &mut self.dash_view {
                view.set_pricing_status("「预警比例 (%)」需在 1 到 500 之间", true);
            }
            self.pricing_edits.focus_field(2);
            self.invalidate_dashboard();
            return;
        };
        let Ok(critical_pct) = parse_pct(&vals[3], 100.0) else {
            if let Some(view) = &mut self.dash_view {
                view.set_pricing_status("「临界比例 (%)」需在 1 到 500 之间", true);
            }
            self.pricing_edits.focus_field(3);
            self.invalidate_dashboard();
            return;
        };
        if critical_pct < warn_pct {
            if let Some(view) = &mut self.dash_view {
                view.set_pricing_status("临界比例不能低于预警比例", true);
            }
            self.pricing_edits.focus_field(3);
            self.invalidate_dashboard();
            return;
        }

        let cfg = quota::BudgetConfig {
            daily_usd,
            weekly_usd,
            warn_pct,
            critical_pct,
            quota_warn_rem_pct: self.snapshot.budget.quota_warn_rem_pct,
            quota_crit_rem_pct: self.snapshot.budget.quota_crit_rem_pct,
        };
        let Some(sc) = self.try_scanner_mut_blocking(true) else {
            return;
        };
        match sc.save_budget(cfg) {
            Ok(()) => {
                self.fired_alerts.clear();
                self.last_tray_alert_sig = None;
                self.refresh_tokens_sync(true);
                self.load_budget_into_editor();
                if let Some(view) = &mut self.dash_view {
                    view.set_pricing_status("已保存预算阈值至本地 budget.json，胶囊与提醒已生效", false);
                }
                if let Some(dh) = self.dash_hwnd {
                    broadcast_meta_sync(dh);
                }
                self.invalidate_dashboard();
            }
            Err(err) => {
                if let Some(view) = &mut self.dash_view {
                    view.set_pricing_status(err, true);
                }
                self.invalidate_dashboard();
            }
        }
    }

    pub(crate) fn clear_budget_from_editor(&mut self) {
        if self.demo_mode {
            if let Some(view) = &mut self.dash_view {
                view.set_pricing_status("演示模式不写入 budget.json", false);
            }
            self.invalidate_dashboard();
            return;
        }
        let cfg = quota::BudgetConfig::default();
        let Some(sc) = self.try_scanner_mut_blocking(true) else {
            return;
        };
        match sc.save_budget(cfg) {
            Ok(()) => {
                self.fired_alerts.clear();
                self.last_tray_alert_sig = None;
                self.refresh_tokens_sync(true);
                self.load_budget_into_editor();
                if let Some(view) = &mut self.dash_view {
                    view.set_pricing_status("已清空预算限制（配额低余量提醒仍保持默认）", false);
                }
                if let Some(dh) = self.dash_hwnd {
                    broadcast_meta_sync(dh);
                }
                self.invalidate_dashboard();
            }
            Err(err) => {
                if let Some(view) = &mut self.dash_view {
                    view.set_pricing_status(err, true);
                }
                self.invalidate_dashboard();
            }
        }
    }

    pub(crate) fn apply_custom_dates_from_editor(&mut self) {
        let [raw_since, raw_until] = self.pricing_edits.read_date_texts();
        let parse_d = |raw: &str| -> std::result::Result<Option<NaiveDate>, ()> {
            let t = raw.trim();
            if t.is_empty() {
                return Ok(None);
            }
            NaiveDate::parse_from_str(t, "%Y-%m-%d").map(Some).map_err(|_| ())
        };
        let Ok(since) = parse_d(&raw_since) else {
            if let Some(view) = &mut self.dash_view {
                view.set_banner_status("开始日期格式错误，请输入 YYYY-MM-DD", true);
            }
            self.pricing_edits.focus_date(0);
            self.invalidate_dashboard();
            return;
        };
        let Ok(until) = parse_d(&raw_until) else {
            if let Some(view) = &mut self.dash_view {
                view.set_banner_status("结束日期格式错误，请输入 YYYY-MM-DD", true);
            }
            self.pricing_edits.focus_date(1);
            self.invalidate_dashboard();
            return;
        };
        if let (Some(a), Some(b)) = (since, until) {
            if a > b {
                if let Some(view) = &mut self.dash_view {
                    view.set_banner_status("开始日期不能晚于结束日期", true);
                }
                self.pricing_edits.focus_date(0);
                self.invalidate_dashboard();
                return;
            }
        }
        if let Some(view) = &mut self.dash_view {
            view.custom_since = since;
            view.custom_until = until;
            view.mark_data_dirty();
            let s_lbl = since.map(|d| d.format("%Y-%m-%d").to_string()).unwrap_or_else(|| "不限".into());
            let u_lbl = until.map(|d| d.format("%Y-%m-%d").to_string()).unwrap_or_else(|| "不限".into());
            view.set_banner_status(format!("已应用自定义范围：{s_lbl} 至 {u_lbl}"), false);
        }
        if let Some(dh) = self.dash_hwnd {
            unsafe {
                let _ = SetFocus(dh);
            }
        }
        self.invalidate_dashboard();
    }

    pub(crate) fn sync_inline_controls(&mut self, hwnd: HWND) {
        if !self.dash_visible {
            self.pricing_edits.hide_all(hwnd);
            return;
        }
        let dpi = window_dpi_scale(hwnd) * 96.0;
        let need_search_restore = self.pricing_edits.search_edit.0.is_null();
        let need_date_init = !self.pricing_edits.date_initialized;
        let (is_pricing, is_budget, p_rects, b_rects, search_rect, search_restore, date_rects, date_vals) =
            match &self.dash_view {
                Some(v) => {
                    let dr = if v.is_custom_date_active() { v.custom_date_rects } else { None };
                    let dv = if dr.is_some() && need_date_init {
                        Some(v.format_custom_date_fields())
                    } else {
                        None
                    };
                    (
                        v.is_pricing_editor_active(),
                        v.is_budget_editor_active(),
                        v.pricing_field_rects,
                        v.budget_field_rects,
                        if v.is_search_active() { v.search_field_rect } else { None },
                        if need_search_restore && v.is_search_active() && !v.search_query.is_empty() {
                            Some(v.search_query.clone())
                        } else {
                            None
                        },
                        dr,
                        dv,
                    )
                }
                None => {
                    self.pricing_edits.hide_all(hwnd);
                    return;
                }
            };

        if is_pricing {
            if self.pricing_edits.editor_mode != 1 {
                self.pricing_edits.editor_mode = 1;
                self.pricing_edits.initialized_values = false;
            }
            self.pricing_edits
                .sync_layout(hwnd, dpi, self.light_theme, p_rects.as_ref().map(|r| r.as_slice()));
            if !self.pricing_edits.initialized_values && !self.snapshot.pricing_rows.is_empty() {
                self.load_pricing_row_into_editor(0, false);
            }
        } else if is_budget {
            if self.pricing_edits.editor_mode != 2 {
                self.pricing_edits.editor_mode = 2;
                self.pricing_edits.initialized_values = false;
            }
            self.pricing_edits
                .sync_layout(hwnd, dpi, self.light_theme, b_rects.as_ref().map(|r| r.as_slice()));
            if !self.pricing_edits.initialized_values {
                self.load_budget_into_editor();
            }
        } else {
            self.pricing_edits.hide_five_edits(hwnd);
        }

        self.pricing_edits.sync_search_layout(
            hwnd,
            dpi,
            self.light_theme,
            search_rect,
            search_restore.as_deref().unwrap_or(""),
        );
        self.pricing_edits
            .sync_date_layout(hwnd, dpi, self.light_theme, date_rects);
        if let Some(vals) = date_vals.as_ref() {
            if !self.pricing_edits.date_initialized {
                self.pricing_edits.set_date_texts(vals);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn test_pending_async_scan_merge_coalescing_upgrade_and_cap() {
        // 1) Hints + Hints: deduplicates paths, ORs companion/date_rolled, and overflows past cap.
        let mut p = PendingAsyncScan::Hints {
            hints: ScanHints {
                paths: vec![PathBuf::from("a.jsonl"), PathBuf::from("b.jsonl")],
                overflow: false,
                has_companion_change: false,
            },
            date_rolled: false,
        };
        p.merge(PendingAsyncScan::Hints {
            hints: ScanHints {
                paths: vec![PathBuf::from("b.jsonl"), PathBuf::from("c.jsonl")],
                overflow: false,
                has_companion_change: true,
            },
            date_rolled: true,
        });
        match &p {
            PendingAsyncScan::Hints { hints, date_rolled } => {
                assert_eq!(hints.paths.len(), 3);
                assert!(!hints.overflow);
                assert!(hints.has_companion_change);
                assert!(*date_rolled);
            }
            _ => panic!("expected Hints variant"),
        }

        // Adding enough unique paths to exceed ASYNC_PENDING_HINT_CAP sets overflow & clears paths.
        let many: Vec<PathBuf> = (0..ASYNC_PENDING_HINT_CAP)
            .map(|i| PathBuf::from(format!("f{i}.jsonl")))
            .collect();
        p.merge(PendingAsyncScan::Hints {
            hints: ScanHints {
                paths: many,
                overflow: false,
                has_companion_change: false,
            },
            date_rolled: false,
        });
        match &p {
            PendingAsyncScan::Hints { hints, date_rolled } => {
                assert!(hints.overflow);
                assert!(hints.paths.is_empty());
                assert!(hints.has_companion_change);
                assert!(*date_rolled);
            }
            _ => panic!("expected overflowed Hints variant"),
        }

        // 2) Hints -> Full upgrade preserves prior `date_rolled`.
        p.merge(PendingAsyncScan::Full {
            force: false,
            reload_session_meta: true,
            date_rolled: false,
        });
        match &p {
            PendingAsyncScan::Full {
                force,
                reload_session_meta,
                date_rolled,
            } => {
                assert!(!*force);
                assert!(*reload_session_meta);
                assert!(*date_rolled);
            }
            _ => panic!("expected upgraded Full variant"),
        }

        // 3) Full + Hints stays Full and ORs `date_rolled`.
        let mut f = PendingAsyncScan::Full {
            force: false,
            reload_session_meta: false,
            date_rolled: false,
        };
        f.merge(PendingAsyncScan::Hints {
            hints: ScanHints {
                paths: vec![PathBuf::from("x.jsonl")],
                overflow: false,
                has_companion_change: true,
            },
            date_rolled: true,
        });
        match &f {
            PendingAsyncScan::Full {
                force,
                reload_session_meta,
                date_rolled,
            } => {
                assert!(!*force);
                assert!(!*reload_session_meta);
                assert!(*date_rolled);
            }
            _ => panic!("expected Full variant"),
        }

        // 4) Full + Full ORs all flags.
        f.merge(PendingAsyncScan::Full {
            force: true,
            reload_session_meta: true,
            date_rolled: false,
        });
        match f {
            PendingAsyncScan::Full {
                force,
                reload_session_meta,
                date_rolled,
            } => {
                assert!(force);
                assert!(reload_session_meta);
                assert!(date_rolled);
            }
            _ => panic!("expected Full variant"),
        }
    }
}
