//! Win32 window procedure for the resident floating capsule (`GaugePillClass`).

use std::time::{Duration, Instant};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::ClientToScreen;
use windows::Win32::UI::HiDpi::GetDpiForSystem;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    ReleaseCapture, SetCapture, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DefWindowProcW, GetCursorPos, KillTimer, PostQuitMessage, SetCursor, SetWindowPos,
    HWND_NOTOPMOST, HWND_TOPMOST, PBT_APMRESUMEAUTOMATIC, PBT_APMRESUMESUSPEND, PBT_APMSUSPEND,
    PBT_POWERSETTINGCHANGE, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, WINDOWPOS, WM_ACTIVATEAPP,
    WM_CAPTURECHANGED, WM_DESTROY, WM_DPICHANGED, WM_ENDSESSION, WM_ERASEBKGND, WM_LBUTTONDOWN,
    WM_LBUTTONUP, WM_MOUSEMOVE, WM_POWERBROADCAST, WM_RBUTTONUP, WM_SETCURSOR, WM_TIMER,
    WM_WINDOWPOSCHANGING, WM_WTSSESSION_CHANGE, WTS_SESSION_LOCK, WTS_SESSION_UNLOCK,
};

use crate::cli::DashInitialTab;
use crate::commands::{
    TIMER_FILES_DEBOUNCE, TIMER_PILL_SURFACE_IDLE, TIMER_TELEMETRY, TIMER_TOKENS,
    TIMER_TOP_AUTO_HIDE, TIMER_TRAY_HOVER, WM_APP_ACTIVATE_INSTANCE, WM_APP_DASH_STATE,
    WM_APP_FILES_CHANGED, WM_APP_SCAN_DONE, WM_APP_SYNC_META, WM_APP_SYNC_PREFS, WM_APP_TRAY,
};
use crate::telemetry::{
    clamp_pos_to_monitors, clamp_pos_to_work_area, compact_heap_and_trim_working_set,
    get_work_area, guard_topmost_windowpos, invalidate_monitors_cache, load_user_prefs,
    monitor_index_for_point, parse_console_display_state, set_coalesced_timer,
    snap_dragged_pill_pos, unregister_session_notifications, window_dpi_scale, TrayIcon,
};

use super::menus::handle_pill_or_tray_context_menu;
use super::window::{
    ensure_pill_topmost_if_needed, open_dashboard_to_tab_safe, open_or_focus_dashboard_safe,
    set_pill_topmost_safe, toggle_dashboard_safe,
};
use super::{with_app, SPI_SETWORKAREA, WM_DISPLAYCHANGE, WM_MOUSELEAVE, WM_SETTINGCHANGE};

pub(crate) unsafe extern "system" fn pill_wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_WINDOWPOSCHANGING => {
            let guard_on = with_app(|app| app.is_pill_effectively_topmost() && !app.pill_menu_open)
                .unwrap_or(false);
            if guard_on && lparam.0 != 0 {
                let wp = &mut *(lparam.0 as *mut WINDOWPOS);
                guard_topmost_windowpos(wp, true);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_ACTIVATEAPP => {
            // Re-verify pill topmost whenever the app loses foreground activation (e.g. clicking another window).
            if wparam.0 == 0 {
                ensure_pill_topmost_if_needed(false);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_SETCURSOR => {
            if let Some(hand) = with_app(|app| app.cursor_hand) {
                if !hand.0.is_null() {
                    SetCursor(hand);
                }
            }
            LRESULT(1)
        }
        WM_LBUTTONDOWN => {
            let mut pt = POINT {
                x: (lparam.0 & 0xFFFF) as i16 as i32,
                y: ((lparam.0 >> 16) & 0xFFFF) as i16 as i32,
            };
            let _ = ClientToScreen(hwnd, &mut pt);
            let allow_drag = with_app(|app| {
                if app.tray_hover_mode {
                    app.drag_down = false;
                    app.dragging = false;
                    return false;
                }
                if app.is_top_peek_collapsed() {
                    app.expand_top_peek();
                    app.drag_down = false;
                    app.dragging = false;
                    return false;
                }
                app.drag_down = true;
                app.dragging = false;
                app.drag_start_cursor = (pt.x, pt.y);
                app.drag_start_win = app.pill_pos;
                true
            })
            .unwrap_or(false);
            if allow_drag {
                let _ = SetCapture(hwnd);
            }
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let mut move_target: Option<(i32, i32)> = None;
            with_app(|app| {
                if app.drag_down {
                    let mut pt = POINT {
                        x: (lparam.0 & 0xFFFF) as i16 as i32,
                        y: ((lparam.0 >> 16) & 0xFFFF) as i16 as i32,
                    };
                    let _ = ClientToScreen(hwnd, &mut pt);
                    let dx = pt.x - app.drag_start_cursor.0;
                    let dy = pt.y - app.drag_start_cursor.1;
                    if !app.dragging && (dx.abs() >= 4 || dy.abs() >= 4) {
                        app.dragging = true;
                    }
                    if app.dragging {
                        let (pw, ph) = app.pill_renderer.size_px();
                        let sh = app.pill_renderer.shadow_px();
                        let (nx, ny) = clamp_pos_to_monitors(
                            app.drag_start_win.0 + dx,
                            app.drag_start_win.1 + dy,
                            pw,
                            ph,
                            sh,
                        );
                        app.pill_pos = (nx, ny);
                        app.custom_pos = Some((nx, ny));
                        move_target = Some((nx, ny));
                    }
                    return;
                }
                if app.is_top_peek_collapsed() {
                    app.expand_top_peek();
                } else if app.is_top_auto_hide_active() && app.top_peek_expanded {
                    app.top_peek_leave_since = None;
                }
                if !app.pill_tracking {
                    let mut tme = TRACKMOUSEEVENT {
                        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    let _ = TrackMouseEvent(&mut tme);
                    app.pill_tracking = true;
                }
                if !app.pill_hovered {
                    app.pill_hovered = true;
                    app.redraw_pill();
                }
            });
            if let Some((nx, ny)) = move_target {
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    nx,
                    ny,
                    0,
                    0,
                    SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            with_app(|app| {
                app.pill_tracking = false;
                if app.pill_hovered && !app.dragging {
                    app.pill_hovered = false;
                    app.redraw_pill();
                }
            });
            LRESULT(0)
        }
        WM_CAPTURECHANGED => {
            let keep_top = with_app(|app| {
                if app.dragging {
                    let (pw, ph) = app.pill_renderer.size_px();
                    let sh = app.pill_renderer.shadow_px();
                    let settled = clamp_pos_to_work_area(app.pill_pos.0, app.pill_pos.1, pw, ph, sh);
                    if let Some(mon) = monitor_index_for_point(settled.0 + pw / 2, settled.1 + ph / 2) {
                        app.monitor_index = mon;
                    }
                    let scale = (app.pill_dpi / 96.0).max(0.5);
                    let work = get_work_area(app.monitor_index);
                    let (snapped_anchor, snapped_custom) =
                        snap_dragged_pill_pos(work, settled, pw, ph, sh, scale);
                    if let Some(anchor) = snapped_anchor {
                        app.dock_anchor = anchor;
                    }
                    app.custom_pos = snapped_custom;
                    app.pill_renderer.invalidate_position();
                    app.redraw_pill();
                }
                app.drag_down = false;
                app.dragging = false;
                app.topmost
            })
            .unwrap_or(false);
            if keep_top {
                ensure_pill_topmost_if_needed(true);
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let (was_dragging, settled_pos, keep_topmost) = with_app(|app| {
                let was = app.dragging;
                app.drag_down = false;
                app.dragging = false;
                let mut moved = None;
                if was {
                    let (pw, ph) = app.pill_renderer.size_px();
                    let sh = app.pill_renderer.shadow_px();
                    let settled = clamp_pos_to_work_area(app.pill_pos.0, app.pill_pos.1, pw, ph, sh);
                    if let Some(mon) = monitor_index_for_point(settled.0 + pw / 2, settled.1 + ph / 2) {
                        app.monitor_index = mon;
                    }
                    let scale = (app.pill_dpi / 96.0).max(0.5);
                    let work = get_work_area(app.monitor_index);
                    let (snapped_anchor, snapped_custom) =
                        snap_dragged_pill_pos(work, settled, pw, ph, sh, scale);
                    if let Some(anchor) = snapped_anchor {
                        app.dock_anchor = anchor;
                    }
                    app.custom_pos = snapped_custom;
                    app.pill_renderer.invalidate_position();
                    if app.is_top_auto_hide_active() {
                        app.top_peek_expanded = true;
                        app.top_peek_leave_since = None;
                        if !app.pill_hwnd.0.is_null() {
                            set_coalesced_timer(app.pill_hwnd, TIMER_TOP_AUTO_HIDE, 125, 25);
                        }
                    } else {
                        app.top_peek_expanded = false;
                        app.top_peek_leave_since = None;
                        if !app.pill_hwnd.0.is_null() {
                            unsafe {
                                let _ = KillTimer(app.pill_hwnd, TIMER_TOP_AUTO_HIDE);
                            }
                        }
                    }
                    app.redraw_pill();
                    app.persist_and_sync(hwnd);
                    moved = Some(app.pill_pos);
                }
                (was, moved, app.topmost)
            })
            .unwrap_or((false, None, true));
            let _ = ReleaseCapture();
            if let Some((sx, sy)) = settled_pos {
                let _ = SetWindowPos(
                    hwnd,
                    if keep_topmost { HWND_TOPMOST } else { HWND_NOTOPMOST },
                    sx,
                    sy,
                    0,
                    0,
                    SWP_NOSIZE | SWP_NOACTIVATE,
                );
                let new_dpi = window_dpi_scale(hwnd) * 96.0;
                with_app(|app| {
                    app.pill_dpi = new_dpi;
                    app.redraw_pill();
                });
            }
            if !was_dragging {
                with_app(|app| {
                    if app.tray_hover_mode {
                        app.hide_tray_hover_flyout();
                    }
                });
                toggle_dashboard_safe();
            }
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            with_app(|app| {
                if app.tray_hover_mode {
                    app.hide_tray_hover_flyout();
                }
            });
            handle_pill_or_tray_context_menu(hwnd);
            LRESULT(0)
        }
        WM_APP_TRAY => {
            let ev = (lparam.0 & 0xFFFF) as u32;
            match ev {
                WM_MOUSEMOVE => {
                    with_app(|app| {
                        if !app.tray_hover_mode || app.pill_menu_open || app.self_test_mode {
                            return;
                        }
                        if app
                            .tray_hover_suppress_until
                            .map(|t| Instant::now() < t)
                            .unwrap_or(false)
                        {
                            return;
                        }
                        // Avoid cross-process Shell_NotifyIconGetRect RPC on every mousemove while
                        // the hover flyout is already visible.
                        if app.tray_hover_shown {
                            app.tray_hover_leave_since = None;
                            return;
                        }
                        let icon_rect = app
                            .tray
                            .as_ref()
                            .and_then(TrayIcon::get_rect)
                            .unwrap_or_else(|| {
                                let mut pt = POINT::default();
                                let _ = GetCursorPos(&mut pt);
                                RECT {
                                    left: pt.x - 12,
                                    top: pt.y - 12,
                                    right: pt.x + 12,
                                    bottom: pt.y + 12,
                                }
                            });
                        app.show_tray_hover_flyout(icon_rect);
                    });
                }
                WM_LBUTTONUP => {
                    with_app(|app| {
                        app.tray_hover_suppress_until = Some(Instant::now() + Duration::from_millis(600));
                        app.hide_tray_hover_flyout();
                    });
                    toggle_dashboard_safe();
                }
                WM_RBUTTONUP => {
                    with_app(|app| {
                        app.tray_hover_suppress_until = Some(Instant::now() + Duration::from_millis(600));
                        app.hide_tray_hover_flyout();
                    });
                    handle_pill_or_tray_context_menu(hwnd);
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_APP_SYNC_PREFS => {
            let p = load_user_prefs();
            let top = p.topmost;
            with_app(|app| {
                app.apply_synced_prefs(p);
                if app.tray_pin_retries > 0 {
                    app.sync_tray_taskbar_pin();
                }
                let redrew = app.apply_pill_visibility();
                app.sync_tray_and_alerts();
                if !redrew {
                    app.redraw_pill();
                }
                app.sync_timers();
            });
            set_pill_topmost_safe(top, false);
            LRESULT(0)
        }
        WM_APP_SYNC_META => {
            with_app(|app| {
                app.refresh_tokens_with_meta_reload();
            });
            LRESULT(0)
        }
        WM_APP_FILES_CHANGED => {
            with_app(|app| app.schedule_watcher_refresh(hwnd));
            LRESULT(0)
        }
        WM_APP_SCAN_DONE => {
            with_app(|app| app.on_async_scan_done());
            LRESULT(0)
        }
        WM_APP_DASH_STATE => {
            let open = wparam.0 != 0;
            with_app(|app| {
                if app.dash_visible != open {
                    app.dash_visible = open;
                    app.redraw_pill();
                    app.sync_timers();
                }
            });
            LRESULT(0)
        }
        WM_APP_ACTIVATE_INSTANCE => {
            match DashInitialTab::from_wparam(wparam.0) {
                DashInitialTab::Default => open_or_focus_dashboard_safe(),
                tab => open_dashboard_to_tab_safe(tab),
            }
            LRESULT(0)
        }
        WM_WTSSESSION_CHANGE => {
            let ev = wparam.0 as u32;
            with_app(|app| {
                if ev == WTS_SESSION_LOCK {
                    app.session_locked = true;
                    app.sync_timers();
                } else if ev == WTS_SESSION_UNLOCK {
                    app.session_locked = false;
                    app.next_midnight_check = Instant::now();
                    app.telemetry.reset_cpu_baseline();
                    app.fullscreen_probe.invalidate();
                    app.sync_timers();
                    app.refresh_tokens(false);
                }
            });
            LRESULT(0)
        }
        WM_POWERBROADCAST => {
            let ev = wparam.0 as u32;
            with_app(|app| match ev {
                PBT_APMSUSPEND => {
                    app.display_off = true;
                    app.flush_archive_blocking();
                    app.sync_timers();
                }
                PBT_APMRESUMEAUTOMATIC | PBT_APMRESUMESUSPEND => {
                    app.display_off = false;
                    app.next_midnight_check = Instant::now();
                    app.telemetry.reset_cpu_baseline();
                    app.fullscreen_probe.invalidate();
                    app.sync_timers();
                    app.refresh_tokens(false);
                }
                PBT_POWERSETTINGCHANGE => {
                    // SAFETY: Windows supplies the POWERBROADCAST_SETTING for this notification.
                    if let Some(state) = unsafe { parse_console_display_state(lparam) } {
                        if state == 0 {
                            app.display_off = true;
                            app.sync_timers();
                        } else if app.display_off {
                            app.display_off = false;
                            app.next_midnight_check = Instant::now();
                            app.telemetry.reset_cpu_baseline();
                            app.fullscreen_probe.invalidate();
                            app.sync_timers();
                            app.refresh_tokens(false);
                        }
                    }
                }
                _ => {}
            });
            LRESULT(1)
        }
        WM_ENDSESSION => {
            if wparam.0 != 0 {
                with_app(|app| app.flush_archive_blocking());
            }
            LRESULT(0)
        }
        WM_TIMER => {
            match wparam.0 {
                TIMER_TELEMETRY => {
                    let check_topmost = with_app(|app| app.on_telemetry_tick()).unwrap_or(false);
                    if check_topmost {
                        ensure_pill_topmost_if_needed(false);
                    }
                }
                TIMER_TOKENS => {
                    with_app(|app| {
                        app.refresh_tokens(false);
                    });
                }
                TIMER_TRAY_HOVER => {
                    with_app(|app| {
                        app.tick_tray_hover_guard();
                    });
                }
                TIMER_TOP_AUTO_HIDE => {
                    with_app(|app| {
                        app.tick_top_auto_hide_guard();
                    });
                }
                TIMER_PILL_SURFACE_IDLE => {
                    let _ = KillTimer(hwnd, TIMER_PILL_SURFACE_IDLE);
                    let released = with_app(|app| {
                        if !app.should_pill_be_visible() {
                            app.pill_renderer.release_surface()
                        } else {
                            false
                        }
                    })
                    .unwrap_or(false);
                    if released {
                        compact_heap_and_trim_working_set();
                    }
                }
                TIMER_FILES_DEBOUNCE => {
                    let _ = KillTimer(hwnd, TIMER_FILES_DEBOUNCE);
                    with_app(|app| app.on_files_debounce_timer(hwnd));
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_DPICHANGED | WM_DISPLAYCHANGE => {
            invalidate_monitors_cache();
            let sys_dpi = GetDpiForSystem().max(96);
            let new_pill_dpi = window_dpi_scale(hwnd) * 96.0;
            let keep_top = with_app(|app| {
                app.pill_dpi = new_pill_dpi;
                if app.icons.reload_tray_for_dpi(sys_dpi) {
                    app.last_tray_alert_sig = None;
                    app.sync_tray_and_alerts();
                }
                app.pill_renderer.invalidate_position();
                app.pill_renderer.invalidate_render();
                app.redraw_pill();
                app.topmost
            })
            .unwrap_or(false);
            if keep_top {
                set_pill_topmost_safe(true, false);
            }
            LRESULT(0)
        }
        WM_SETTINGCHANGE if wparam.0 == SPI_SETWORKAREA => {
            invalidate_monitors_cache();
            let keep_top = with_app(|app| {
                app.pill_renderer.invalidate_position();
                app.redraw_pill();
                app.topmost
            })
            .unwrap_or(false);
            if keep_top {
                set_pill_topmost_safe(true, false);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            with_app(|app| {
                app.dir_watcher.take();
                app.shutdown_scanner_and_flush();
                app.power_guard.take();
                if !app.wts_registered_hwnd.0.is_null() {
                    unregister_session_notifications(app.wts_registered_hwnd);
                    app.wts_registered_hwnd = HWND::default();
                }
                if let Some(tray) = &mut app.tray {
                    tray.remove();
                }
            });
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => {
            let readd = with_app(|app| app.taskbar_created_msg != 0 && msg == app.taskbar_created_msg)
                .unwrap_or(false);
            if readd {
                with_app(|app| {
                    let tip = app.build_tray_tooltip();
                    if let Some(tray) = &mut app.tray {
                        tray.add(&tip);
                    }
                    app.tray_pin_retries = 6;
                    app.sync_tray_taskbar_pin();
                });
                return LRESULT(0);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
    }
}
