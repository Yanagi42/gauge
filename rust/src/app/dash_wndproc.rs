//! Win32 window procedure for the Direct2D analytics dashboard (`GaugeDashboardClass`).

use std::time::Instant;
use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, ClientToScreen, EndPaint, InvalidateRect, UpdateWindow, HDC, PAINTSTRUCT,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, ReleaseCapture, SetCapture, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT, VK_BACK,
    VK_CONTROL, VK_DOWN, VK_ESCAPE, VK_F5, VK_MENU, VK_RETURN, VK_SHIFT, VK_UP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DefWindowProcW, FindWindowW, KillTimer, PostQuitMessage, SetCursor, SetWindowPos, MINMAXINFO,
    PBT_APMRESUMEAUTOMATIC, PBT_APMRESUMESUSPEND, PBT_APMSUSPEND, PBT_POWERSETTINGCHANGE,
    SWP_NOACTIVATE, SWP_NOZORDER, WM_ACTIVATEAPP, WM_CAPTURECHANGED, WM_CLOSE, WM_COMMAND,
    WM_CTLCOLOREDIT, WM_DESTROY, WM_DPICHANGED, WM_ENDSESSION, WM_ERASEBKGND, WM_GETMINMAXINFO,
    WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_PAINT,
    WM_POWERBROADCAST, WM_RBUTTONUP, WM_SETCURSOR, WM_SIZE, WM_TIMER, WM_WTSSESSION_CHANGE,
    WTS_SESSION_LOCK, WTS_SESSION_UNLOCK,
};

use crate::commands::{
    TIMER_FILES_DEBOUNCE, TIMER_SEARCH_DEBOUNCE, TIMER_TELEMETRY, TIMER_TOKENS,
    WM_APP_FILES_CHANGED, WM_APP_OPEN_BUDGET_TAB, WM_APP_OPEN_SESSIONS_TAB, WM_APP_SCAN_DONE,
    WM_APP_SYNC_META, WM_APP_SYNC_PREFS,
};
use crate::dashboard::{ClickAction, DashboardView, Tab};
use crate::telemetry::{
    apply_win11_frame, invalidate_monitors_cache, load_user_prefs, parse_console_display_state,
    set_coalesced_timer, unregister_session_notifications, window_dpi_scale,
};

use super::controls::search_debounce_delay_ms;
use super::menus::{
    handle_install_statusline_bridge_safe, handle_uninstall_statusline_bridge_safe,
    show_export_menu_safe, show_session_context_menu_safe,
};
use super::window::{ensure_pill_topmost_if_needed, hide_dashboard_safe, notify_pill_dash_state};
use super::{
    with_app, EN_CHANGE, EN_KILLFOCUS, EN_SETFOCUS, SC_MINIMIZE, SIZE_MINIMIZED, WM_MOUSELEAVE,
    WM_PRINTCLIENT, WM_SYSCOMMAND,
};

pub(crate) unsafe extern "system" fn dash_wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_GETMINMAXINFO if lparam.0 != 0 => {
            let mmi = &mut *(lparam.0 as *mut MINMAXINFO);
            let scale = window_dpi_scale(hwnd);
            mmi.ptMinTrackSize.x = (840.0 * scale).round() as i32;
            mmi.ptMinTrackSize.y = (560.0 * scale).round() as i32;
            LRESULT(0)
        }
        WM_SYSCOMMAND if (wparam.0 & 0xFFF0) == SC_MINIMIZE => {
            // Tool-owned taskbar-less windows minimize to an ugly bottom-left titlebar stub on Windows.
            // When the floating pill is alive, close cleanly back into it (reclaiming 100% of RAM);
            // otherwise let standalone `--dashboard-only` minimize normally.
            let pill_alive = FindWindowW(w!("GaugePillClass"), None)
                .map(|h| !h.0.is_null())
                .unwrap_or(false);
            if pill_alive {
                hide_dashboard_safe();
                LRESULT(0)
            } else {
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
        }
        WM_SIZE if wparam.0 == SIZE_MINIMIZED => {
            let pill_alive = FindWindowW(w!("GaugePillClass"), None)
                .map(|h| !h.0.is_null())
                .unwrap_or(false);
            if pill_alive {
                hide_dashboard_safe();
            }
            LRESULT(0)
        }
        WM_SIZE => {
            with_app(|app| {
                if let Some(view) = &mut app.dash_view {
                    view.on_resize_or_dpi_change();
                }
            });
            let _ = InvalidateRect(hwnd, None, false);
            LRESULT(0)
        }
        WM_DPICHANGED => {
            invalidate_monitors_cache();
            let wp_dpi = (wparam.0 & 0xFFFF) as u32;
            let new_dpi = if wp_dpi >= 96 {
                wp_dpi
            } else {
                (window_dpi_scale(hwnd) * 96.0).round() as u32
            };
            if lparam.0 != 0 {
                let suggested = *(lparam.0 as *const RECT);
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    suggested.left,
                    suggested.top,
                    (suggested.right - suggested.left).max(320),
                    (suggested.bottom - suggested.top).max(240),
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            with_app(|app| {
                app.icons.apply_dashboard_icons_for_dpi(hwnd, new_dpi);
                if let Some(view) = &mut app.dash_view {
                    view.on_resize_or_dpi_change();
                }
            });
            let _ = InvalidateRect(hwnd, None, false);
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            let x_px = (lparam.0 & 0xFFFF) as i16 as f32;
            let y_px = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
            let scale = window_dpi_scale(hwnd);
            let hit_cid = with_app(|app| {
                app.dash_view
                    .as_ref()
                    .and_then(|v| v.hit_test_session_row(x_px / scale, y_px / scale))
            })
            .flatten();
            if let Some(cid) = hit_cid {
                show_session_context_menu_safe(hwnd, cid, None);
            }
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let x_px = (lparam.0 & 0xFFFF) as i16 as f32;
            let y_px = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
            let scale = window_dpi_scale(hwnd);
            let (need_track, need_paint) = with_app(|app| {
                let need = !app.dash_tracking;
                if need {
                    app.dash_tracking = true;
                }
                let paint = app
                    .dash_view
                    .as_mut()
                    .map(|v| v.on_mouse_move(x_px / scale, y_px / scale))
                    .unwrap_or(false);
                (need, paint)
            })
            .unwrap_or((false, false));
            if need_track {
                let mut tme = TRACKMOUSEEVENT {
                    cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                let _ = TrackMouseEvent(&mut tme);
            }
            if need_paint {
                let _ = InvalidateRect(hwnd, None, false);
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            let need_paint = with_app(|app| {
                app.dash_tracking = false;
                app.dash_view.as_mut().map(|v| v.on_mouse_leave()).unwrap_or(false)
            })
            .unwrap_or(false);
            if need_paint {
                let _ = InvalidateRect(hwnd, None, false);
            }
            LRESULT(0)
        }
        WM_SETCURSOR => {
            if (lparam.0 & 0xFFFF) as u32 == 1 {
                let cur = with_app(|app| {
                    let hovering = app
                        .dash_view
                        .as_ref()
                        .map(|v| v.is_hovering_interactive())
                        .unwrap_or(false);
                    if hovering {
                        app.cursor_hand
                    } else {
                        app.cursor_arrow
                    }
                })
                .unwrap_or_default();
                if !cur.0.is_null() {
                    SetCursor(cur);
                    return LRESULT(1);
                }
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_LBUTTONDOWN => {
            let x_px = (lparam.0 & 0xFFFF) as i16 as f32;
            let y_px = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
            let scale = window_dpi_scale(hwnd);
            let grabbed = with_app(|app| {
                app.dash_view
                    .as_mut()
                    .is_some_and(|v| v.on_mouse_down(x_px / scale, y_px / scale))
            })
            .unwrap_or(false);
            if grabbed {
                let _ = SetCapture(hwnd);
                let _ = InvalidateRect(hwnd, None, false);
                return LRESULT(0);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_CAPTURECHANGED => {
            let changed = with_app(|app| {
                app.dash_view
                    .as_mut()
                    .is_some_and(DashboardView::on_capture_changed)
            })
            .unwrap_or(false);
            if changed {
                let _ = InvalidateRect(hwnd, None, false);
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let ended_sb = with_app(|app| {
                app.dash_view
                    .as_mut()
                    .is_some_and(DashboardView::on_mouse_up_scrollbar)
            })
            .unwrap_or(false);
            if ended_sb {
                let _ = ReleaseCapture();
                let _ = InvalidateRect(hwnd, None, false);
                return LRESULT(0);
            }
            let x_px = (lparam.0 & 0xFFFF) as i16 as f32;
            let y_px = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
            let scale = window_dpi_scale(hwnd);
            let action = with_app(|app| {
                app.dash_view
                    .as_ref()
                    .and_then(|v| v.hit_test_click(x_px / scale, y_px / scale))
            })
            .flatten();
            if let Some(act) = action {
                if matches!(act, ClickAction::ExportMenu) {
                    show_export_menu_safe(hwnd);
                    return LRESULT(0);
                }
                if matches!(act, ClickAction::InstallStatuslineBridge) {
                    handle_install_statusline_bridge_safe(hwnd);
                    return LRESULT(0);
                }
                if matches!(act, ClickAction::UninstallStatuslineBridge) {
                    handle_uninstall_statusline_bridge_safe(hwnd);
                    return LRESULT(0);
                }
                if let ClickAction::SessionMoreMenu(cid) = act {
                    let anchor = with_app(|app| {
                        app.dash_view
                            .as_ref()
                            .and_then(|v| v.detail_more_btn_rect)
                            .map(|r| {
                                let sc = window_dpi_scale(hwnd);
                                let mut p = POINT {
                                    x: (r.left * sc).round() as i32,
                                    y: ((r.bottom + 4.0) * sc).round() as i32,
                                };
                                let _ = ClientToScreen(hwnd, &mut p);
                                p
                            })
                    })
                    .flatten();
                    show_session_context_menu_safe(hwnd, cid, anchor);
                    return LRESULT(0);
                }
                let mut auto_hide = false;
                with_app(|app| {
                    match act {
                        ClickAction::PickPricingRow(idx) => {
                            app.load_pricing_row_into_editor(idx, true);
                            app.invalidate_dashboard();
                            return;
                        }
                        ClickAction::NewPricingEntry => {
                            app.clear_pricing_editor_for_new();
                            app.invalidate_dashboard();
                            return;
                        }
                        ClickAction::SavePricingEntry => {
                            app.save_pricing_from_editor();
                            return;
                        }
                        ClickAction::ResetPricingEntry => {
                            app.reset_pricing_from_editor();
                            return;
                        }
                        ClickAction::SaveBudgetEntry => {
                            app.save_budget_from_editor();
                            return;
                        }
                        ClickAction::ClearBudgetEntry => {
                            app.clear_budget_from_editor();
                            return;
                        }
                        ClickAction::ApplyCustomDate => {
                            app.apply_custom_dates_from_editor();
                            return;
                        }
                        ClickAction::ClearSearch => {
                            app.cancel_search_debounce(hwnd);
                            app.pricing_edits.set_search_text("");
                            if let Some(view) = &mut app.dash_view {
                                view.search_query.clear();
                                view.scroll_rows = 0;
                            }
                            app.invalidate_dashboard();
                            return;
                        }
                        ClickAction::TogglePinSession(cid) => {
                            app.handle_toggle_pin(hwnd, &cid);
                            return;
                        }
                        ClickAction::ResumeSession(cid) => {
                            auto_hide = app.handle_resume_session(hwnd, &cid, true);
                            return;
                        }
                        ClickAction::CopyResumeCmd(cid) => {
                            app.handle_copy_resume_cmd(hwnd, &cid);
                            return;
                        }
                        ClickAction::OpenWorkspace(cid) => {
                            app.handle_open_workspace(hwnd, &cid);
                            return;
                        }
                        _ => {}
                    }
                    let prev_privacy = app.privacy_mode;
                    let prev_light = app.light_theme;
                    let mut need_refresh = false;
                    let mut prefs_changed = false;
                    if let Some(view) = &mut app.dash_view {
                        let res = view.apply_action(
                            hwnd,
                            act,
                            Some(&app.snapshot),
                            &mut app.human,
                            &mut app.light_theme,
                        );
                        need_refresh = res.0;
                        prefs_changed = res.1;
                        app.cost_mode = view.cost_mode;
                        app.group_subagents = view.group_subagents;
                        app.privacy_mode = view.privacy_mode;
                        if !prev_privacy && app.privacy_mode {
                            view.search_query.clear();
                        }
                        app.fresh_only = view.fresh_only;
                        app.date_scope = view.scope;
                    }
                    if app.light_theme != prev_light {
                        app.dash_frame_dark = Some(!app.light_theme);
                    }
                    if !prev_privacy && app.privacy_mode {
                        app.cancel_search_debounce(hwnd);
                        app.pricing_edits.set_search_text("");
                    }
                    let (p_act, b_act, s_act, d_act) = app
                        .dash_view
                        .as_ref()
                        .map(|v| {
                            (
                                v.is_pricing_editor_active(),
                                v.is_budget_editor_active(),
                                v.is_search_active(),
                                v.is_custom_date_active(),
                            )
                        })
                        .unwrap_or((false, false, false, false));
                    if !p_act && !b_act {
                        app.pricing_edits.hide_five_edits(hwnd);
                    }
                    if !s_act {
                        app.pricing_edits.sync_search_layout(hwnd, 96.0, app.light_theme, None, "");
                    }
                    if !d_act {
                        app.pricing_edits.sync_date_layout(hwnd, 96.0, app.light_theme, None);
                    }
                    if prefs_changed {
                        app.persist_and_sync(hwnd);
                    }
                    if need_refresh {
                        app.refresh_tokens(true);
                    }
                    app.redraw_pill();
                    app.invalidate_dashboard();
                });
                if auto_hide {
                    hide_dashboard_safe();
                }
            }
            LRESULT(0)
        }
        WM_CTLCOLOREDIT => {
            let hdc = HDC(wparam.0 as *mut core::ffi::c_void);
            with_app(|app| app.pricing_edits.handle_ctlcolor(hdc, app.light_theme))
                .unwrap_or_else(|| DefWindowProcW(hwnd, msg, wparam, lparam))
        }
        WM_COMMAND => {
            let code = ((wparam.0 >> 16) & 0xFFFF) as u16;
            let ctrl = HWND(lparam.0 as *mut core::ffi::c_void);
            if code == EN_CHANGE {
                with_app(|app| {
                    if app.pricing_edits.is_search_hwnd(ctrl)
                        && !app.pricing_edits.suppress_search_change
                    {
                        let q = app.pricing_edits.read_search_text();
                        if let Some(delay_ms) = search_debounce_delay_ms(&q) {
                            app.search_debounce_armed = true;
                            set_coalesced_timer(hwnd, TIMER_SEARCH_DEBOUNCE, delay_ms, 15);
                        } else {
                            app.cancel_search_debounce(hwnd);
                            if let Some(view) = &mut app.dash_view {
                                if view.search_query != q {
                                    view.search_query = q;
                                    view.scroll_rows = 0;
                                    app.invalidate_dashboard();
                                }
                            }
                        }
                    }
                });
                return LRESULT(0);
            }
            if code == EN_SETFOCUS || code == EN_KILLFOCUS {
                with_app(|app| {
                    let is_set = code == EN_SETFOCUS;
                    if let Some(idx) = app.pricing_edits.index_of(ctrl) {
                        if let Some(view) = &mut app.dash_view {
                            if is_set {
                                view.pricing_focused_field = Some(idx);
                            } else if view.pricing_focused_field == Some(idx) {
                                view.pricing_focused_field = None;
                            }
                        }
                    } else if app.pricing_edits.is_search_hwnd(ctrl) {
                        if let Some(view) = &mut app.dash_view {
                            view.search_focused = is_set;
                        }
                    } else if let Some(didx) = app.pricing_edits.date_index_of(ctrl) {
                        if let Some(view) = &mut app.dash_view {
                            if is_set {
                                view.custom_date_focused = Some(didx);
                            } else if view.custom_date_focused == Some(didx) {
                                view.custom_date_focused = None;
                            }
                        }
                    }
                    app.invalidate_dashboard();
                });
                return LRESULT(0);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_APP_SYNC_PREFS => {
            let p = load_user_prefs();
            let pending_frame = with_app(|app| {
                app.apply_synced_prefs(p);
                app.take_pending_win11_frame()
            })
            .flatten();
            if let Some((is_dark, caption_colorref)) = pending_frame {
                apply_win11_frame(hwnd, is_dark, caption_colorref);
            }
            let _ = InvalidateRect(hwnd, None, false);
            LRESULT(0)
        }
        WM_APP_SYNC_META => {
            with_app(|app| {
                app.refresh_tokens_with_meta_reload();
            });
            LRESULT(0)
        }
        WM_APP_OPEN_SESSIONS_TAB => {
            with_app(|app| {
                if let Some(view) = &mut app.dash_view {
                    view.open_sessions_tab();
                }
                app.pricing_edits.hide_five_edits(hwnd);
                app.invalidate_dashboard();
            });
            LRESULT(0)
        }
        WM_APP_OPEN_BUDGET_TAB => {
            with_app(|app| {
                if let Some(view) = &mut app.dash_view {
                    view.open_budget_bridge_tab();
                }
                app.pricing_edits.hide_five_edits(hwnd);
                app.invalidate_dashboard();
            });
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            let delta = ((wparam.0 >> 16) & 0xFFFF) as i16;
            with_app(|app| {
                if let Some(view) = &mut app.dash_view {
                    view.on_scroll(delta);
                }
            });
            let _ = InvalidateRect(hwnd, None, false);
            LRESULT(0)
        }
        WM_KEYDOWN => {
            let vk = wparam.0 as u16;
            let ctrl = (GetKeyState(VK_CONTROL.0 as i32) as u16 & 0x8000) != 0;
            let shift = (GetKeyState(VK_SHIFT.0 as i32) as u16 & 0x8000) != 0;
            let alt = (GetKeyState(VK_MENU.0 as i32) as u16 & 0x8000) != 0;
            if vk == VK_ESCAPE.0 {
                hide_dashboard_safe();
                return LRESULT(0);
            }
            if vk == 0xBF && !ctrl && !alt {
                // '/' -> focus inline search (stays on Calls tab, otherwise jumps to Sessions)
                with_app(|app| {
                    if let Some(view) = &mut app.dash_view {
                        if view.active_tab != Tab::Calls {
                            view.active_tab = Tab::Sessions;
                        }
                        view.scroll_rows = 0;
                    }
                    app.pricing_edits.hide_five_edits(hwnd);
                });
                let _ = InvalidateRect(hwnd, None, false);
                let _ = UpdateWindow(hwnd);
                with_app(|app| {
                    app.sync_inline_controls(hwnd);
                    app.pricing_edits.focus_search();
                });
                return LRESULT(0);
            }

            // Sessions tab management shortcuts:
            //   Enter          -> Resume selected session in terminal (auto-hide on success)
            //   Ctrl+Shift+C   -> Copy resume command
            //   O (!ctrl !alt) -> Open workspace folder
            //   S (!ctrl !alt) -> Toggle pin
            let sess_ctx = with_app(|app| {
                app.dash_view
                    .as_ref()
                    .filter(|v| v.active_tab == Tab::Sessions)
                    .and_then(|v| v.selected_session.clone())
            })
            .flatten();
            if let Some(cid) = sess_ctx {
                if vk == VK_RETURN.0 && !ctrl && !alt {
                    let auto_hide = with_app(|app| app.handle_resume_session(hwnd, &cid, true))
                        .unwrap_or(false);
                    if auto_hide {
                        hide_dashboard_safe();
                    }
                    return LRESULT(0);
                }
                if vk == 0x43 && ctrl && shift && !alt {
                    with_app(|app| app.handle_copy_resume_cmd(hwnd, &cid));
                    return LRESULT(0);
                }
                if vk == 0x4F && !ctrl && !alt && !shift {
                    with_app(|app| app.handle_open_workspace(hwnd, &cid));
                    return LRESULT(0);
                }
                if vk == 0x53 && !ctrl && !alt && !shift {
                    with_app(|app| app.handle_toggle_pin(hwnd, &cid));
                    return LRESULT(0);
                }
            }

            let action = match vk {
                0x31 if !ctrl && !alt => Some(ClickAction::SelectTab(Tab::Overview)), // '1'
                0x32 if !ctrl && !alt => Some(ClickAction::SelectTab(Tab::Daily)),    // '2'
                0x33 if !ctrl && !alt => Some(ClickAction::SelectTab(Tab::Weekly)),   // '3'
                0x34 if !ctrl && !alt => Some(ClickAction::SelectTab(Tab::Models)),   // '4'
                0x35 if !ctrl && !alt => Some(ClickAction::SelectTab(Tab::Sessions)), // '5'
                0x36 if !ctrl && !alt => Some(ClickAction::ToggleSystemView),         // '6'
                0x4C if !ctrl && !alt => Some(ClickAction::SelectTab(Tab::Calls)),    // 'L' (call log)
                0x42 if !ctrl && !alt => Some(ClickAction::OpenBudgetView),           // 'B'
                0x44 if !ctrl && !alt => Some(ClickAction::ToggleCostMode),           // 'D'
                0x50 if !ctrl && !alt => Some(ClickAction::TogglePrivacyMode),        // 'P'
                0x54 if !ctrl && !alt => Some(ClickAction::ToggleFreshOnly),          // 'T'
                0x52 if !alt => Some(ClickAction::Refresh),                           // 'R'
                x if x == VK_F5.0 => Some(ClickAction::Refresh),
                x if x == VK_BACK.0 => Some(ClickAction::ClearSessionFilter),
                0x43 if ctrl && !shift && !alt => Some(ClickAction::CopySummary),     // Ctrl+C
                _ => None,
            };
            if let Some(act) = action {
                with_app(|app| {
                    let prev_privacy = app.privacy_mode;
                    let prev_light = app.light_theme;
                    let mut need_refresh = false;
                    let mut prefs_changed = false;
                    if let Some(view) = &mut app.dash_view {
                        let res = view.apply_action(
                            hwnd,
                            act,
                            Some(&app.snapshot),
                            &mut app.human,
                            &mut app.light_theme,
                        );
                        need_refresh = res.0;
                        prefs_changed = res.1;
                        app.cost_mode = view.cost_mode;
                        app.group_subagents = view.group_subagents;
                        app.privacy_mode = view.privacy_mode;
                        if !prev_privacy && app.privacy_mode {
                            view.search_query.clear();
                        }
                        app.fresh_only = view.fresh_only;
                        app.date_scope = view.scope;
                    }
                    if app.light_theme != prev_light {
                        app.dash_frame_dark = Some(!app.light_theme);
                    }
                    if !prev_privacy && app.privacy_mode {
                        app.cancel_search_debounce(hwnd);
                        app.pricing_edits.set_search_text("");
                    }
                    let (p_act, b_act, s_act, d_act) = app
                        .dash_view
                        .as_ref()
                        .map(|v| {
                            (
                                v.is_pricing_editor_active(),
                                v.is_budget_editor_active(),
                                v.is_search_active(),
                                v.is_custom_date_active(),
                            )
                        })
                        .unwrap_or((false, false, false, false));
                    if !p_act && !b_act {
                        app.pricing_edits.hide_five_edits(hwnd);
                    }
                    if !s_act {
                        app.pricing_edits.sync_search_layout(hwnd, 96.0, app.light_theme, None, "");
                    }
                    if !d_act {
                        app.pricing_edits.sync_date_layout(hwnd, 96.0, app.light_theme, None);
                    }
                    if prefs_changed {
                        app.persist_and_sync(hwnd);
                    }
                    if need_refresh {
                        app.refresh_tokens(true);
                    }
                    app.redraw_pill();
                    app.invalidate_dashboard();
                });
                return LRESULT(0);
            }
            if vk == VK_UP.0 || vk == VK_DOWN.0 {
                let delta = if vk == VK_UP.0 { -1 } else { 1 };
                let changed = with_app(|app| {
                    app.dash_view
                        .as_mut()
                        .map(|v| v.step_session(delta, Some(&app.snapshot)))
                        .unwrap_or(false)
                })
                .unwrap_or(false);
                if changed {
                    let _ = InvalidateRect(hwnd, None, false);
                    return LRESULT(0);
                }
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let _hdc = BeginPaint(hwnd, &mut ps);
            let dpi = window_dpi_scale(hwnd) * 96.0;
            with_app(|app| {
                let alert_lvl = app.alert_level_u8();
                if let (Some(factories), Some(fonts), Some(view)) =
                    (&app.factories, &app.fonts, &mut app.dash_view)
                {
                    if view.active_tab == Tab::System && app.telemetry.latest.self_mb <= 0.0 {
                        app.telemetry.refresh_self_private_mb();
                    }
                    let _ = view.render_to_hwnd(
                        factories,
                        fonts,
                        hwnd,
                        dpi,
                        &app.snapshot,
                        &app.telemetry,
                        app.human,
                        app.light_theme,
                        alert_lvl,
                    );
                }
            });
            let _ = EndPaint(hwnd, &ps);
            with_app(|app| app.sync_inline_controls(hwnd));
            LRESULT(0)
        }
        WM_PRINTCLIENT => DefWindowProcW(hwnd, msg, wparam, lparam),
        WM_APP_FILES_CHANGED => {
            with_app(|app| app.schedule_watcher_refresh(hwnd));
            LRESULT(0)
        }
        WM_APP_SCAN_DONE => {
            with_app(|app| app.on_async_scan_done());
            LRESULT(0)
        }
        WM_WTSSESSION_CHANGE => {
            let ev = wparam.0 as u32;
            with_app(|app| {
                if app.dashboard_only {
                    if ev == WTS_SESSION_LOCK {
                        app.session_locked = true;
                        app.sync_timers();
                    } else if ev == WTS_SESSION_UNLOCK {
                        app.session_locked = false;
                        app.next_midnight_check = Instant::now();
                        app.telemetry.reset_cpu_baseline();
                        app.sync_timers();
                        app.refresh_tokens(false);
                    }
                }
            });
            LRESULT(0)
        }
        WM_POWERBROADCAST => {
            let ev = wparam.0 as u32;
            with_app(|app| {
                if app.dashboard_only {
                    match ev {
                        PBT_APMSUSPEND => {
                            app.display_off = true;
                            app.flush_archive_blocking();
                            app.sync_timers();
                        }
                        PBT_APMRESUMEAUTOMATIC | PBT_APMRESUMESUSPEND => {
                            app.display_off = false;
                            app.next_midnight_check = Instant::now();
                            app.telemetry.reset_cpu_baseline();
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
                                    app.sync_timers();
                                    app.refresh_tokens(false);
                                }
                            }
                        }
                        _ => {}
                    }
                }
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
                    with_app(|app| {
                        let _ = app.on_telemetry_tick();
                    });
                }
                TIMER_TOKENS => {
                    with_app(|app| {
                        app.refresh_tokens(false);
                    });
                }
                TIMER_FILES_DEBOUNCE => {
                    let _ = KillTimer(hwnd, TIMER_FILES_DEBOUNCE);
                    with_app(|app| app.on_files_debounce_timer(hwnd));
                }
                TIMER_SEARCH_DEBOUNCE => {
                    let _ = KillTimer(hwnd, TIMER_SEARCH_DEBOUNCE);
                    with_app(|app| app.flush_search_debounce(hwnd));
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_ACTIVATEAPP => {
            if wparam.0 == 0 {
                ensure_pill_topmost_if_needed(false);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_CLOSE => {
            hide_dashboard_safe();
            LRESULT(0)
        }
        WM_DESTROY => {
            let (dash_only, self_test) = with_app(|app| {
                app.dash_visible = false;
                app.cancel_search_debounce(hwnd);
                app.dash_frame_dark = None;
                app.dash_hwnd = None;
                if let Some(fonts) = &mut app.fonts {
                    fonts.release_dashboard_fonts();
                }
                app.dash_view = None;
                app.pricing_edits.reset_handles();
                app.pricing_edits.release_gdi();
                app.icons.clear_dashboard_icons();
                if app.dashboard_only {
                    app.dir_watcher.take();
                    app.shutdown_scanner_and_flush();
                    app.power_guard.take();
                    if !app.wts_registered_hwnd.0.is_null() {
                        unregister_session_notifications(app.wts_registered_hwnd);
                        app.wts_registered_hwnd = HWND::default();
                    }
                }
                (app.dashboard_only, app.self_test_mode)
            })
            .unwrap_or((false, false));
            if dash_only {
                if !self_test {
                    notify_pill_dash_state(false);
                }
                PostQuitMessage(0);
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}
