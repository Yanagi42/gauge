//! Dashboard process spawn/IPC, local window creation/teardown, single-instance handoff,
//! and floating pill topmost z-order guard.

use std::os::windows::process::CommandExt;
use std::process::Command;
use std::time::{Duration, Instant};

use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::Graphics::Gdi::{InvalidateRect, UpdateWindow};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, FindWindowW, IsIconic, IsWindowVisible, PostMessageW,
    PostQuitMessage, SetForegroundWindow, ShowWindow, SW_RESTORE, SW_SHOW, WM_CLOSE,
    WS_CLIPCHILDREN, WS_EX_TOOLWINDOW, WS_OVERLAPPEDWINDOW, WS_POPUP,
};

use crate::cli::{CliOpts, DashInitialTab};
use crate::commands::{
    WM_APP_ACTIVATE_INSTANCE, WM_APP_DASH_STATE, WM_APP_OPEN_BUDGET_TAB,
    WM_APP_OPEN_SESSIONS_TAB, WM_APP_SYNC_META,
};
use crate::d2d::theme_for;
use crate::dashboard::DashboardView;
use crate::telemetry::{
    apply_pill_topmost, apply_win11_frame, dpi_for_point, get_work_area,
    inspect_pill_topmost_health, save_user_prefs, window_dpi_scale, SingleInstanceGuard,
    TopmostHealth,
};

use super::{with_app, CREATE_NO_WINDOW};

pub(crate) fn broadcast_meta_sync(exclude: HWND) {
    unsafe {
        for cls in [w!("GaugePillClass"), w!("GaugeDashboardClass")] {
            if let Ok(target) = FindWindowW(cls, None) {
                if !target.0.is_null() && target != exclude {
                    let _ = PostMessageW(target, WM_APP_SYNC_META, WPARAM(0), LPARAM(0));
                }
            }
        }
    }
}

pub(crate) fn dashboard_rect_for_monitor(monitor_index: usize, pill_hwnd: HWND) -> (i32, i32, i32, i32) {
    let work = get_work_area(monitor_index);
    let scale = if !pill_hwnd.0.is_null() {
        window_dpi_scale(pill_hwnd)
    } else {
        dpi_for_point(
            (work.left + work.right) / 2,
            (work.top + work.bottom) / 2,
        ) / 96.0
    };
    let avail_w = work.right - work.left;
    let avail_h = work.bottom - work.top;
    let ww = ((1060.0 * scale).round() as i32).min((avail_w as f32 * 0.90) as i32);
    let wh = ((710.0 * scale).round() as i32).min((avail_h as f32 * 0.88) as i32);
    let wx = work.left + (avail_w - ww) / 2;
    let wy = work.top + (avail_h - wh) / 2;
    (wx, wy, ww, wh)
}

pub(crate) fn notify_pill_dash_state(open: bool) {
    unsafe {
        if let Ok(pill) = FindWindowW(w!("GaugePillClass"), None) {
            if !pill.0.is_null() {
                let _ = PostMessageW(
                    pill,
                    WM_APP_DASH_STATE,
                    WPARAM(usize::from(open)),
                    LPARAM(0),
                );
            }
        }
    }
}

pub(crate) fn spawn_dashboard_process(initial_tab: DashInitialTab) -> bool {
    let params = with_app(|app| {
        if app
            .last_dash_spawn
            .is_some_and(|t| t.elapsed() < Duration::from_millis(350))
        {
            return None;
        }
        app.last_dash_spawn = Some(Instant::now());
        if !app.self_test_mode && !app.demo_mode {
            save_user_prefs(&app.to_prefs());
        }
        Some((app.monitor_index, app.forward_args.clone()))
    })
    .flatten();
    let Some((mon_idx, forward_args)) = params else {
        return false;
    };
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let mut cmd = Command::new(exe);
    cmd.arg("--dashboard-only")
        .arg("--monitor")
        .arg(mon_idx.to_string())
        .args(&forward_args)
        .creation_flags(CREATE_NO_WINDOW);
    match initial_tab {
        DashInitialTab::Default => {}
        DashInitialTab::Sessions => {
            cmd.arg("--tab").arg("sessions");
        }
        DashInitialTab::Budget => {
            cmd.arg("--tab").arg("budget");
        }
    }
    cmd.spawn().is_ok()
}

pub(crate) fn toggle_dashboard_safe() {
    let dash_only = with_app(|app| app.dashboard_only).unwrap_or(false);
    if dash_only {
        hide_dashboard_safe();
        return;
    }
    unsafe {
        if let Ok(existing) = FindWindowW(w!("GaugeDashboardClass"), None) {
            if !existing.0.is_null() {
                if IsWindowVisible(existing).as_bool() && !IsIconic(existing).as_bool() {
                    let _ = PostMessageW(existing, WM_CLOSE, WPARAM(0), LPARAM(0));
                    with_app(|app| {
                        app.dash_visible = false;
                        app.redraw_pill();
                        app.sync_timers();
                    });
                    return;
                }
                let _ = ShowWindow(existing, SW_RESTORE);
                let _ = SetForegroundWindow(existing);
                let _ = InvalidateRect(existing, None, false);
                with_app(|app| {
                    app.dash_visible = true;
                    app.redraw_pill();
                    app.sync_timers();
                });
                return;
            }
        }
    }
    let _ = spawn_dashboard_process(DashInitialTab::Default);
}

pub(crate) fn open_or_focus_dashboard_safe() {
    let dash_only = with_app(|app| app.dashboard_only).unwrap_or(false);
    if dash_only {
        create_dashboard_window_local(DashInitialTab::Default);
        return;
    }
    unsafe {
        if let Ok(existing) = FindWindowW(w!("GaugeDashboardClass"), None) {
            if !existing.0.is_null() {
                let _ = ShowWindow(existing, SW_RESTORE);
                let _ = SetForegroundWindow(existing);
                let _ = InvalidateRect(existing, None, false);
                with_app(|app| {
                    app.dash_visible = true;
                    app.redraw_pill();
                    app.sync_timers();
                });
                return;
            }
        }
    }
    let _ = spawn_dashboard_process(DashInitialTab::Default);
}

pub(crate) fn create_dashboard_window_local(initial_tab: DashInitialTab) {
    let existing = with_app(|app| {
        app.dash_hwnd
            .map(|h| (h, app.take_pending_win11_frame(), app.self_test_mode))
    })
    .flatten();
    if let Some((hwnd, pending_frame, self_test)) = existing {
        let win_dpi = (window_dpi_scale(hwnd) * 96.0).round() as u32;
        with_app(|app| {
            app.icons.apply_dashboard_icons_for_dpi(hwnd, win_dpi);
            app.dash_visible = true;
            match initial_tab {
                DashInitialTab::Default => {}
                DashInitialTab::Sessions => {
                    if let Some(view) = &mut app.dash_view {
                        view.open_sessions_tab();
                    }
                    app.pricing_edits.hide_five_edits(hwnd);
                }
                DashInitialTab::Budget => {
                    if let Some(view) = &mut app.dash_view {
                        view.open_budget_bridge_tab();
                    }
                    app.pricing_edits.hide_five_edits(hwnd);
                }
            }
        });
        unsafe {
            if let Some((is_dark, caption_colorref)) = pending_frame {
                apply_win11_frame(hwnd, is_dark, caption_colorref);
            }
            let cmd = if IsIconic(hwnd).as_bool() { SW_RESTORE } else { SW_SHOW };
            let _ = ShowWindow(hwnd, cmd);
            let _ = SetForegroundWindow(hwnd);
            let _ = InvalidateRect(hwnd, None, false);
            let _ = UpdateWindow(hwnd);
        }
        if !self_test {
            notify_pill_dash_state(true);
        }
        return;
    }

    let Some((wx, wy, ww, wh, light, mon_idx, self_test)) = with_app(|app| {
        let (wx, wy, ww, wh) = dashboard_rect_for_monitor(app.monitor_index, app.pill_hwnd);
        (
            wx,
            wy,
            ww,
            wh,
            app.light_theme,
            app.monitor_index,
            app.self_test_mode,
        )
    }) else {
        return;
    };

    unsafe {
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        // Use a hidden WS_EX_TOOLWINDOW owner so the dashboard keeps its full native Win11
        // rounded titlebar & controls while NEVER adding a button to the Windows taskbar!
        let owner_hwnd = with_app(|app| app.dash_owner_hwnd).flatten().or_else(|| {
            let h = CreateWindowExW(
                WS_EX_TOOLWINDOW,
                w!("GaugeOwnerClass"),
                w!(""),
                WS_POPUP,
                0,
                0,
                0,
                0,
                None,
                None,
                hinst,
                None,
            )
            .ok();
            if let Some(oh) = h {
                with_app(|app| app.dash_owner_hwnd = Some(oh));
            }
            h
        });

        if let Ok(hwnd) = CreateWindowExW(
            Default::default(),
            w!("GaugeDashboardClass"),
            w!("Gauge"),
            WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
            wx,
            wy,
            ww,
            wh,
            owner_hwnd.unwrap_or_default(),
            None,
            hinst,
            None,
        ) {
            let th = theme_for(light);
            apply_win11_frame(hwnd, th.is_dark, th.caption_colorref);
            let win_dpi = (window_dpi_scale(hwnd) * 96.0).round() as u32;
            with_app(|app| {
                app.dash_frame_dark = Some(th.is_dark);
                app.icons.apply_dashboard_icons_for_dpi(hwnd, win_dpi);
                app.dash_hwnd = Some(hwnd);
                let mut view = DashboardView::new(
                    app.fresh_only,
                    app.date_scope,
                    app.cost_mode,
                    app.group_subagents,
                    app.privacy_mode,
                );
                match initial_tab {
                    DashInitialTab::Default => {}
                    DashInitialTab::Sessions => view.open_sessions_tab(),
                    DashInitialTab::Budget => view.open_budget_bridge_tab(),
                }
                app.dash_view = Some(view);
                app.dash_visible = true;
                app.dash_monitor_index = mon_idx;
                if app.telemetry_timer_ms == 0 {
                    app.telemetry.sample();
                }
                app.sync_timers();
            });
            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = SetForegroundWindow(hwnd);
            let _ = InvalidateRect(hwnd, None, false);
            let _ = UpdateWindow(hwnd);
            if !self_test {
                notify_pill_dash_state(true);
            }
        }
    }
}

pub(crate) fn open_dashboard_to_tab_safe(initial_tab: DashInitialTab) {
    let dash_only = with_app(|app| app.dashboard_only).unwrap_or(false);
    if dash_only {
        create_dashboard_window_local(initial_tab);
        return;
    }
    unsafe {
        if let Ok(existing) = FindWindowW(w!("GaugeDashboardClass"), None) {
            if !existing.0.is_null() {
                let _ = ShowWindow(existing, SW_RESTORE);
                let _ = SetForegroundWindow(existing);
                match initial_tab {
                    DashInitialTab::Default => {
                        let _ = InvalidateRect(existing, None, false);
                    }
                    DashInitialTab::Sessions => {
                        let _ = PostMessageW(existing, WM_APP_OPEN_SESSIONS_TAB, WPARAM(0), LPARAM(0));
                    }
                    DashInitialTab::Budget => {
                        let _ = PostMessageW(existing, WM_APP_OPEN_BUDGET_TAB, WPARAM(0), LPARAM(0));
                    }
                }
                with_app(|app| {
                    app.dash_visible = true;
                    app.redraw_pill();
                    app.sync_timers();
                });
                return;
            }
        }
    }
    let _ = spawn_dashboard_process(initial_tab);
}

pub(crate) fn hide_dashboard_safe() {
    destroy_dashboard_safe();
}

pub(crate) fn destroy_dashboard_safe() {
    let (hwnd, owner_hwnd, dash_only, self_test) = with_app(|app| {
        app.dash_visible = false;
        if let Some(dh) = app.dash_hwnd {
            app.cancel_search_debounce(dh);
            app.pricing_edits.destroy_all_edits(dh);
        }
        app.dash_frame_dark = None;
        if let Some(fonts) = &mut app.fonts {
            fonts.release_dashboard_fonts();
        }
        app.dash_view = None;
        app.pricing_edits.reset_handles();
        app.pricing_edits.release_gdi();
        app.icons.clear_dashboard_icons();
        if let Some(factories) = &app.factories {
            factories.clear_measure_cache();
        }
        app.sync_timers();
        (
            app.dash_hwnd.take(),
            app.dash_owner_hwnd.take(),
            app.dashboard_only,
            app.self_test_mode,
        )
    })
    .unwrap_or((None, None, false, false));
    if let Some(h) = hwnd {
        unsafe {
            let _ = DestroyWindow(h);
        }
    } else if !dash_only {
        unsafe {
            if let Ok(ext) = FindWindowW(w!("GaugeDashboardClass"), None) {
                if !ext.0.is_null() {
                    let _ = PostMessageW(ext, WM_CLOSE, WPARAM(0), LPARAM(0));
                }
            }
        }
    }
    if let Some(oh) = owner_hwnd {
        unsafe {
            let _ = DestroyWindow(oh);
        }
    }
    if dash_only {
        if !self_test {
            notify_pill_dash_state(false);
        }
        unsafe {
            PostQuitMessage(0);
        }
    }
}

pub(crate) fn set_pill_topmost_safe(top: bool, persist: bool) {
    let hwnd = with_app(|app| {
        app.topmost = top;
        app.topmost_unyielding_blocker = None;
        app.sync_timers();
        if persist {
            app.persist_and_sync(app.pill_hwnd);
        }
        app.pill_hwnd
    });
    if let Some(h) = hwnd {
        // Use hard_reset when explicitly enabling topmost so any ghost-topmost Z-order desync is broken.
        apply_pill_topmost(h, top, top);
    }
}

pub(crate) fn ensure_pill_topmost_if_needed(force_raise: bool) {
    let info = with_app(|app| {
        if app.dashboard_only
            || !app.is_pill_effectively_topmost()
            || !app.should_pill_be_visible()
            || app.pill_menu_open
            || app.drag_down
        {
            None
        } else {
            Some((app.pill_hwnd, app.topmost_unyielding_blocker))
        }
    })
    .flatten();
    let Some((hwnd, unyielding)) = info else {
        return;
    };
    if hwnd.0.is_null() {
        return;
    }
    let health = inspect_pill_topmost_health(hwnd);
    match health {
        TopmostHealth::Healthy => {
            if unyielding.is_some() {
                with_app(|app| app.topmost_unyielding_blocker = None);
            }
            if force_raise {
                apply_pill_topmost(hwnd, true, false);
            }
        }
        TopmostHealth::NeedHardReset(blocker) => {
            if !force_raise && blocker != 0 && unyielding == Some(blocker) {
                return;
            }
            apply_pill_topmost(hwnd, true, true);
            // Verify recovery: if the exact same elevated/exclusive-fullscreen window still sits above,
            // pause retries for that blocker until it leaves or foreground changes.
            let after = inspect_pill_topmost_health(hwnd);
            let still_blocked = match after {
                TopmostHealth::NeedHardReset(b) | TopmostHealth::NeedRaise(b) if b != 0 && b == blocker => Some(b),
                _ => None,
            };
            with_app(|app| app.topmost_unyielding_blocker = still_blocked);
        }
        TopmostHealth::NeedRaise(blocker) => {
            if !force_raise && blocker != 0 && unyielding == Some(blocker) {
                return;
            }
            apply_pill_topmost(hwnd, true, false);
            let after = inspect_pill_topmost_health(hwnd);
            let still_blocked = match after {
                TopmostHealth::NeedRaise(b) | TopmostHealth::NeedHardReset(b) if b != 0 && b == blocker => Some(b),
                _ => None,
            };
            with_app(|app| app.topmost_unyielding_blocker = still_blocked);
        }
    }
}

/// Acquires the single-instance mutex (pill or `--dashboard-only`).
///
/// Returns `None` when another instance is already running and was activated via IPC
/// (caller should exit immediately), or `Some(guard_opt)` to continue startup.
pub(crate) fn acquire_or_activate_single_instance(
    opts: &CliOpts,
    self_test_any: bool,
) -> Option<Option<SingleInstanceGuard>> {
    if opts.allow_multiple || opts.demo_mode || self_test_any {
        return Some(None);
    }
    if opts.dashboard_only {
        match SingleInstanceGuard::acquire_dashboard() {
            Some(g) => Some(Some(g)),
            None => {
                unsafe {
                    if let Ok(existing) = FindWindowW(w!("GaugeDashboardClass"), None) {
                        if !existing.0.is_null() {
                            let _ = ShowWindow(existing, SW_RESTORE);
                            let _ = SetForegroundWindow(existing);
                            match opts.start_tab {
                                DashInitialTab::Sessions => {
                                    let _ = PostMessageW(
                                        existing,
                                        WM_APP_OPEN_SESSIONS_TAB,
                                        WPARAM(0),
                                        LPARAM(0),
                                    );
                                }
                                DashInitialTab::Budget => {
                                    let _ = PostMessageW(
                                        existing,
                                        WM_APP_OPEN_BUDGET_TAB,
                                        WPARAM(0),
                                        LPARAM(0),
                                    );
                                }
                                DashInitialTab::Default => {
                                    let _ = InvalidateRect(existing, None, false);
                                }
                            }
                        }
                    }
                }
                None
            }
        }
    } else {
        match SingleInstanceGuard::acquire() {
            Some(g) => Some(Some(g)),
            None => {
                // Re-launching Gauge while already running activates/opens the dashboard instead of silently exiting.
                unsafe {
                    if let Ok(pill) = FindWindowW(w!("GaugePillClass"), None) {
                        if !pill.0.is_null() {
                            let _ = PostMessageW(
                                pill,
                                WM_APP_ACTIVATE_INSTANCE,
                                WPARAM(opts.start_tab.to_wparam()),
                                LPARAM(0),
                            );
                        }
                    } else if let Ok(dash) = FindWindowW(w!("GaugeDashboardClass"), None) {
                        if !dash.0.is_null() {
                            let _ = ShowWindow(dash, SW_RESTORE);
                            let _ = SetForegroundWindow(dash);
                        }
                    }
                }
                None
            }
        }
    }
}
