#![cfg_attr(not(test), windows_subsystem = "windows")]

//! Ultra-lightweight, strictly read-only multi-agent Token & System Monitor
//! (Antigravity CLI/App/IDE + Claude Code + OpenAI Codex CLI + Grok Build + Gemini CLI).
//!
//! Craft & Architecture:
//!   - Resident per-pixel-alpha floating pill (live CPU sparkline + radial RAM ring)
//!     rendered via pure CPU-SDF + 2x-supersampled GDI text -> `UpdateLayeredWindow`
//!     (zero Direct2D/DirectWrite/WARP in the resident pill process).
//!   - Curated Obsidian Charcoal & Warm Paper editorial themes (zero neon AI clichés).
//!   - Clicking launches an independent `--dashboard-only` process (`ID2D1HwndRenderTarget`)
//!     so closing the dashboard reclaims 100% of its memory back to the OS immediately.

mod app;
mod cli;
mod commands;
mod d2d;
mod dashboard;
mod pill;
mod self_test;
mod telemetry;

pub use gauge::{archive, launcher, pricing, quota, session_meta, stats};

use std::collections::HashSet;
use std::io::Write as _;
use std::path::PathBuf;
use std::time::Instant;

use chrono::{Local, Utc};
use windows::core::{w, Result};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::{InvalidateRect, UpdateWindow};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::GetDpiForSystem;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, SetFocus, VK_CONTROL, VK_ESCAPE, VK_RETURN, VK_SHIFT, VK_TAB,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, LoadCursorW,
    MessageBoxW, RegisterClassExW, SendMessageW, SetForegroundWindow, ShowWindow, TranslateMessage,
    CS_HREDRAW, CS_VREDRAW, IDC_ARROW, IDC_HAND, MB_ICONERROR, MB_OK, MB_TOPMOST, MSG, SW_SHOW,
    SW_SHOWNOACTIVATE, WM_KEYDOWN, WNDCLASSEXW, WS_CLIPCHILDREN, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_OVERLAPPEDWINDOW, WS_POPUP,
};

use app::controls::{EditTarget, PricingEditControls};
use app::dash_wndproc::dash_wndproc;
use app::pill_wndproc::pill_wndproc;
use app::tray::{load_res_icon, system_icon_metrics_for_dpi, AppIcons};
use app::window::{
    acquire_or_activate_single_instance, create_dashboard_window_local,
    dashboard_rect_for_monitor, destroy_dashboard_safe, ensure_pill_topmost_if_needed,
    notify_pill_dash_state, open_or_focus_dashboard_safe,
};
use app::{clear_app, init_app, with_app, AppState, EM_SETSEL, RES_ICON_NORMAL};
use cli::{
    attach_parent_console_if_available, parse_args, print_cli_help, CliOpts, DashInitialTab,
};
use commands::WM_APP_FILES_CHANGED;
use d2d::{theme_for, D2DFactories, Fonts};
use dashboard::DashboardView;
use pill::PillRenderer;
use self_test::{exercise_all_dashboard_views, run_self_test_dash_child};
use stats::{DateScope, IncrementalScanner};
use telemetry::{
    apply_win11_frame, compact_heap_and_trim_working_set, enable_dpi_awareness,
    load_user_prefs_with_first_run, read_self_private_mb, read_self_working_set_mb,
    register_session_notifications, register_taskbar_created_msg, save_user_prefs, to_wide_null,
    unregister_session_notifications, wide_pcwstr, window_dpi_scale, ConsoleDisplayPowerGuard,
    DirWatcher, DockAnchor, FullscreenProbe, SystemTelemetry, TrayIcon, UserPrefs, PILL_ITEM_CPU,
    PILL_ITEM_RAM, PILL_ITEM_TOTAL,
};

const CRASH_LOG_MAX_BYTES: u64 = 256 * 1024;

fn crash_log_path() -> Option<PathBuf> {
    if let Some(local) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(local).join("Gauge").join("crash.log"));
    }
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("crash.log")))
}

fn append_crash_log_to(path: &std::path::Path, entry: &str) -> std::result::Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("create_dir_all: {e}"))?;
    }
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            return Err("refusing to write crash log through symlink".to_string());
        }
        if meta.len() >= CRASH_LOG_MAX_BYTES {
            let rotated = path.with_extension("log.1");
            if std::fs::symlink_metadata(&rotated)
                .map(|m| !m.file_type().is_symlink())
                .unwrap_or(true)
            {
                let _ = std::fs::remove_file(&rotated);
                let _ = std::fs::rename(path, &rotated);
            }
        }
    }
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|e| format!("open crash.log: {e}"))?;
    f.write_all(entry.as_bytes())
        .map_err(|e| format!("write crash.log: {e}"))?;
    let _ = f.flush();
    Ok(())
}

fn format_panic_payload(info: &std::panic::PanicHookInfo<'_>) -> String {
    let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = info.payload().downcast_ref::<String>() {
        s.clone()
    } else {
        "non-string panic payload".to_string()
    };
    let loc = info
        .location()
        .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
        .unwrap_or_else(|| "unknown".to_string());
    let thread = std::thread::current()
        .name()
        .unwrap_or("unnamed")
        .to_string();
    format!(
        "[{}] gauge v{} panic (thread={}) at {}: {}\n",
        Utc::now().to_rfc3339(),
        env!("CARGO_PKG_VERSION"),
        thread,
        loc,
        payload
    )
}

fn install_panic_hook(show_dialog: bool) {
    std::panic::set_hook(Box::new(move |info| {
        let entry = format_panic_payload(info);
        let _ = writeln!(std::io::stderr(), "{entry}");
        let log_path = crash_log_path();
        if let Some(ref p) = log_path {
            let _ = append_crash_log_to(p, &entry);
        }
        if show_dialog {
            let title_w = to_wide_null("Gauge 遇到意外错误");
            let path_note = log_path
                .as_ref()
                .map(|p| format!("\n\n崩溃日志已记录至：\n{}", p.display()))
                .unwrap_or_default();
            let body = format!(
                "Gauge v{} 发生未预期错误并即将退出。{}{}",
                env!("CARGO_PKG_VERSION"),
                path_note,
                "\n\n请携带该日志反馈问题。"
            );
            let body_w = to_wide_null(&body);
            // SAFETY:
            // Operation: `MessageBoxW` with NULL owner HWND and two NUL-terminated UTF-16 buffers.
            // Contract (Win32 `MessageBoxW`): `lpText` and `lpCaption` must be valid NUL-terminated
            // UTF-16 strings for the duration of the synchronous modal dialog call.
            // Premises: `body_w` and `title_w` are `Vec<u16>` produced by `to_wide_null` (guaranteed
            // trailing 0) and live across the entire call; `HWND::default()` (NULL) is valid.
            // Still holds: neither buffer is mutated or dropped before `MessageBoxW` returns.
            // Postcondition: presents crash alert to the user before process abort.
            unsafe {
                let _ = MessageBoxW(
                    HWND::default(),
                    wide_pcwstr(&body_w),
                    wide_pcwstr(&title_w),
                    MB_OK | MB_ICONERROR | MB_TOPMOST,
                );
            }
        }
    }));
}

fn run_app(opts: CliOpts) -> Result<()> {
    if let Some(cli_args) = opts.cli_report_args {
        attach_parent_console_if_available();
        let mut stdout = std::io::stdout().lock();
        let mut stderr = std::io::stderr().lock();
        let code = gauge::cli_report::run_cli_with_args(cli_args, false, &mut stdout, &mut stderr);
        let _ = stdout.flush();
        let _ = stderr.flush();
        if code != 0 {
            std::process::exit(code);
        }
        return Ok(());
    }
    if opts.show_version || opts.show_help {
        attach_parent_console_if_available();
        if opts.show_version {
            println!("gauge {}", env!("CARGO_PKG_VERSION"));
        } else {
            print_cli_help();
        }
        return Ok(());
    }

    enable_dpi_awareness();
    let self_test_any = opts.self_test || opts.self_test_dash;

    let Some(_guard) = acquire_or_activate_single_instance(&opts, self_test_any) else {
        return Ok(());
    };

    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }

    let (mut prefs, is_first_run) = if self_test_any || opts.demo_mode {
        (UserPrefs::default(), false)
    } else {
        load_user_prefs_with_first_run()
    };
    if let Some(v) = opts.mini {
        if v {
            let trimmed = prefs.pill_items & !(PILL_ITEM_CPU | PILL_ITEM_RAM);
            prefs.pill_items = if trimmed != 0 { trimmed } else { PILL_ITEM_TOTAL };
        } else {
            prefs.pill_items |= PILL_ITEM_CPU | PILL_ITEM_RAM;
        }
    }
    if let Some(v) = opts.tray_hover {
        prefs.tray_hover_mode = v;
    }
    if let Some(anchor) = opts.dock_anchor {
        prefs.dock_anchor = anchor;
        prefs.custom_pos = None;
        prefs.tray_hover_mode = false;
    }
    if let Some(v) = opts.top_auto_hide {
        prefs.top_auto_hide = v;
        if v && !prefs.dock_anchor.is_top() && prefs.custom_pos.is_none() {
            prefs.dock_anchor = DockAnchor::TopCenter;
        }
    }
    if let Some(v) = opts.light {
        prefs.light_theme = v;
    }
    if let Some(v) = opts.human {
        prefs.human = v;
    }
    if let Some(v) = opts.cost_mode {
        prefs.cost_mode = v;
    }
    if let Some(v) = opts.privacy_mode {
        prefs.privacy_mode = v;
    }
    if let Some(v) = opts.monitor {
        prefs.monitor_index = v;
    }

    let auto_open_first_run =
        is_first_run && !opts.allow_multiple && !self_test_any && !opts.demo_mode && !opts.dashboard_only;
    if auto_open_first_run {
        save_user_prefs(&prefs);
    }

    let pricing_override = opts
        .pricing_path
        .clone()
        .or_else(pricing::PricingCatalog::default_override_path);
    let litellm_pricing = opts
        .litellm_pricing_path
        .clone()
        .or_else(pricing::PricingCatalog::default_litellm_path);
    let cost_calc_mode = opts.cost_calc_mode;
    let archive_enabled =
        !opts.no_archive && !self_test_any && !opts.demo_mode && !opts.explicit_data_dir;
    let session_meta_path = if self_test_any || opts.demo_mode {
        None
    } else {
        session_meta::SessionMetaStore::default_path()
    };

    // In `--dashboard-only`, overlap full-turn transcript scanning on a worker thread with
    // Direct2D/DirectWrite initialization + DashFonts prewarm + Win32 window creation on the UI thread!
    // In pill mode, NEVER touch D2D/DirectWrite at all and scan in summary-only mode (drops turn vecs).
    let scan_thread = if opts.dashboard_only && !opts.demo_mode {
        let data_dirs = opts.data_dirs.clone();
        let pricing_ov = pricing_override.clone();
        let litellm_ov = litellm_pricing.clone();
        let disc_filter = opts.discovery_filter.clone();
        let meta_path = session_meta_path.clone();
        Some(std::thread::spawn(move || {
            let mut sc = IncrementalScanner::new_multi(
                data_dirs,
                pricing_ov,
                quota::StatuslineReader::default_path(),
                quota::BudgetStore::default_path(),
                archive::UsageArchive::default_path(),
                archive_enabled,
            )
            .with_litellm_pricing_path(litellm_ov)
            .with_cost_calc_mode(cost_calc_mode)
            .with_claude_statusline_path(quota::ClaudeCodeQuotaProvider::default_path())
            .with_archive_filter(disc_filter)
            .with_session_meta(meta_path);
            let snap = sc.scan();
            (sc, snap)
        }))
    } else {
        None
    };

    let (factories, fonts) = if opts.dashboard_only {
        let f = D2DFactories::new()?;
        let fnt = Fonts::new(&f)?;
        let _ = fnt.prewarm_dash(&f);
        (Some(f), Some(fnt))
    } else {
        (None, None)
    };

    let telemetry = SystemTelemetry::new(90);

    unsafe {
        let hinst = GetModuleHandleW(None)?;
        let arrow = LoadCursorW(None, IDC_ARROW).unwrap_or_default();
        let hand = LoadCursorW(None, IDC_HAND).unwrap_or(arrow);
        let sys_dpi = GetDpiForSystem().max(96);
        let ((big_w, big_h), (sm_w, sm_h)) = system_icon_metrics_for_dpi(sys_dpi);
        let icon_big = load_res_icon(RES_ICON_NORMAL, big_w, big_h);
        let icon_sm = {
            let sm = load_res_icon(RES_ICON_NORMAL, sm_w, sm_h);
            if !sm.0.is_null() { sm } else { icon_big }
        };
        let mut icons = AppIcons::new(icon_sm, sys_dpi);

        let mut precreated_owner: Option<HWND> = None;
        let mut precreated_dash: Option<HWND> = None;
        let mut precreated_dash_dark: Option<bool> = None;

        if opts.dashboard_only {
            unsafe extern "system" fn owner_wndproc(
                hwnd: HWND,
                msg: u32,
                wparam: WPARAM,
                lparam: LPARAM,
            ) -> LRESULT {
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            let owner_cls = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(owner_wndproc),
                hInstance: hinst.into(),
                lpszClassName: w!("GaugeOwnerClass"),
                ..Default::default()
            };
            RegisterClassExW(&owner_cls);

            let dash_cls = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(dash_wndproc),
                hInstance: hinst.into(),
                hIcon: icon_big,
                hIconSm: icon_sm,
                hCursor: arrow,
                lpszClassName: w!("GaugeDashboardClass"),
                ..Default::default()
            };
            RegisterClassExW(&dash_cls);

            // Create hidden dashboard window while the background scanner thread is still running.
            let owner_hwnd = CreateWindowExW(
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
            let (wx, wy, ww, wh) = dashboard_rect_for_monitor(prefs.monitor_index, HWND::default());
            if let Ok(dh) = CreateWindowExW(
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
                let th = theme_for(prefs.light_theme);
                apply_win11_frame(dh, th.is_dark, th.caption_colorref);
                let win_dpi = (window_dpi_scale(dh) * 96.0).round() as u32;
                icons.apply_dashboard_icons_for_dpi(dh, win_dpi);
                precreated_dash = Some(dh);
                precreated_dash_dark = Some(th.is_dark);
            }
            precreated_owner = owner_hwnd;
        } else {
            let pill_cls = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(pill_wndproc),
                hInstance: hinst.into(),
                hIcon: icon_big,
                hIconSm: icon_sm,
                hCursor: arrow,
                lpszClassName: w!("GaugePillClass"),
                ..Default::default()
            };
            RegisterClassExW(&pill_cls);
        }

        let (scanner, snapshot) = if opts.demo_mode {
            (IncrementalScanner::new_demo(), stats::build_demo_snapshot())
        } else if let Some(handle) = scan_thread {
            handle.join().unwrap_or_else(|_| {
                let mut sc = IncrementalScanner::new_multi(
                    opts.data_dirs.clone(),
                    pricing_override,
                    quota::StatuslineReader::default_path(),
                    quota::BudgetStore::default_path(),
                    archive::UsageArchive::default_path(),
                    archive_enabled,
                )
                .with_litellm_pricing_path(litellm_pricing.clone())
                .with_cost_calc_mode(cost_calc_mode)
                .with_claude_statusline_path(quota::ClaudeCodeQuotaProvider::default_path())
                .with_archive_filter(opts.discovery_filter.clone())
                .with_session_meta(session_meta_path);
                let snap = sc.scan();
                (sc, snap)
            })
        } else {
            let mut sc = IncrementalScanner::new_multi(
                opts.data_dirs.clone(),
                pricing_override,
                quota::StatuslineReader::default_path(),
                quota::BudgetStore::default_path(),
                archive::UsageArchive::default_path(),
                archive_enabled,
            )
            .with_litellm_pricing_path(litellm_pricing)
            .with_cost_calc_mode(cost_calc_mode)
            .with_claude_statusline_path(quota::ClaudeCodeQuotaProvider::default_path())
            .with_archive_filter(opts.discovery_filter.clone())
            .with_session_meta(session_meta_path);
            // Resident pill process never renders per-turn/call detail: drop raw turn vectors!
            sc.set_summary_only(true);
            let snap = sc.scan();
            (sc, snap)
        };

        let pill_ex = WS_EX_LAYERED
            | WS_EX_TOOLWINDOW
            | WS_EX_NOACTIVATE
            | if prefs.topmost { WS_EX_TOPMOST } else { Default::default() };

        let pill_hwnd = if opts.dashboard_only {
            HWND::default()
        } else {
            CreateWindowExW(
                pill_ex,
                w!("GaugePillClass"),
                w!("Gauge Pill"),
                WS_POPUP,
                0,
                0,
                10,
                10,
                None,
                None,
                hinst,
                None,
            )?
        };

        let now_init = Instant::now();
        let now_local_init = Local::now();
        let today_date = now_local_init.date_naive();
        let today_key = today_date.format("%Y-%m-%d").to_string();
        let next_midnight_check = AppState::compute_next_midnight_check(now_init, now_local_init);
        let (init_events, init_severity) =
            AppState::compute_alert_events(today_date, &today_key, &snapshot);
        let init_tip = AppState::format_tray_tooltip(prefs.tray_hover_mode, &today_key, &snapshot);
        let init_sig = AppState::compute_tray_alert_sig(
            prefs.tray_hover_mode,
            prefs.notifications_enabled,
            icons.tray_dpi,
            today_date,
            &today_key,
            &snapshot,
        );
        let pill_dpi = if !pill_hwnd.0.is_null() {
            window_dpi_scale(pill_hwnd) * 96.0
        } else {
            sys_dpi as f32
        };

        let taskbar_created_msg = if opts.dashboard_only {
            0
        } else {
            register_taskbar_created_msg()
        };
        let tray = if !opts.dashboard_only && !self_test_any && !pill_hwnd.0.is_null() {
            let init_icon = icons.tray_for_severity(init_severity);
            Some(TrayIcon::new(pill_hwnd, init_icon, &init_tip))
        } else {
            None
        };

        let initial_total = snapshot.agg.total.total_tokens();
        let initial_has_running = AppState::scan_has_running_session(&snapshot);
        let init_dash_view = if opts.dashboard_only && precreated_dash.is_some() {
            let mut v = DashboardView::new(
                prefs.fresh_only,
                DateScope::from_u8(prefs.date_scope),
                prefs.cost_mode,
                prefs.group_subagents,
                prefs.privacy_mode,
            );
            match opts.start_tab {
                DashInitialTab::Default => {}
                DashInitialTab::Sessions => v.open_sessions_tab(),
                DashInitialTab::Budget => v.open_budget_bridge_tab(),
            }
            Some(v)
        } else {
            None
        };
        let state = AppState {
            factories,
            fonts,
            icons,
            scanner: Some(scanner),
            scan_worker: None,
            pending_async_scan: None,
            snapshot,
            snapshot_gen: 1,
            telemetry,
            forward_args: opts.forward_args.clone(),
            last_dash_spawn: None,
            pill_hwnd,
            pill_renderer: PillRenderer::new(),
            pill_dpi,
            tray_hover_dpi: pill_dpi,
            pill_pos: (0, 0),
            custom_pos: prefs.custom_pos,
            drag_down: false,
            dragging: false,
            drag_start_cursor: (0, 0),
            drag_start_win: (0, 0),
            pill_hovered: false,
            pill_tracking: false,
            pill_menu_open: false,
            topmost_unyielding_blocker: None,
            light_theme: prefs.light_theme,
            topmost: prefs.topmost,
            human: prefs.human,
            cost_mode: prefs.cost_mode,
            group_subagents: prefs.group_subagents,
            privacy_mode: prefs.privacy_mode,
            pill_visible: prefs.pill_visible,
            tray_hover_mode: prefs.tray_hover_mode,
            tray_hover_shown: false,
            tray_hover_icon_rect: None,
            tray_hover_leave_since: None,
            tray_hover_suppress_until: None,
            tray_pin_retries: 6,
            dock_anchor: prefs.dock_anchor,
            top_auto_hide: prefs.top_auto_hide,
            top_peek_expanded: false,
            top_peek_leave_since: None,
            fullscreen_hidden: false,
            notifications_enabled: prefs.notifications_enabled,
            hide_on_fullscreen: prefs.hide_on_fullscreen,
            fresh_only: prefs.fresh_only,
            date_scope: DateScope::from_u8(prefs.date_scope),
            pill_items: prefs.pill_items,
            monitor_index: prefs.monitor_index,
            terminal_preset: launcher::TerminalPreset::from_u8(prefs.terminal_preset),
            terminal_new_window: prefs.terminal_new_window,
            terminal_keep_open: prefs.terminal_keep_open,
            terminal_wt_profile: prefs.terminal_wt_profile,
            last_total_tokens: initial_total,
            recent_activity_until: None,
            tray,
            taskbar_created_msg,
            fired_alerts: HashSet::new(),
            last_tray_tip: init_tip,
            self_test_mode: self_test_any,
            demo_mode: opts.demo_mode,
            cursor_arrow: arrow,
            cursor_hand: hand,
            cached_today_date: today_date,
            cached_today_key: today_key,
            cached_alert_severity: init_severity,
            has_running_session: initial_has_running,
            next_midnight_check,
            last_running_expire_check: now_init,
            last_tray_alert_sig: Some(init_sig),
            last_quota_minute: Utc::now().timestamp() / 60,
            fullscreen_probe: FullscreenProbe::new(),
            last_topmost_check: now_init,
            tray_hover_last_rect_refresh: now_init,
            telemetry_timer_ms: 0,
            tokens_timer_ms: 0,
            session_locked: false,
            display_off: false,
            files_debounce_armed: false,
            search_debounce_armed: false,
            last_scan_at: now_init,
            dir_watcher: None,
            wts_registered_hwnd: HWND::default(),
            power_guard: None,
            dash_owner_hwnd: precreated_owner,
            dash_hwnd: precreated_dash,
            dash_view: init_dash_view,
            pricing_edits: PricingEditControls::default(),
            dash_visible: opts.dashboard_only && precreated_dash.is_some(),
            dash_tracking: false,
            dash_monitor_index: prefs.monitor_index,
            dash_frame_dark: precreated_dash_dark,
            dashboard_only: opts.dashboard_only,
        };

        init_app(state);

        if opts.dashboard_only {
            if let Some(dh) = precreated_dash {
                with_app(|app| {
                    app.telemetry.sample();
                    app.sync_timers();
                });
                let _ = ShowWindow(
                    dh,
                    if opts.self_test_dash {
                        SW_SHOWNOACTIVATE
                    } else {
                        SW_SHOW
                    },
                );
                if !opts.self_test_dash {
                    let _ = SetForegroundWindow(dh);
                }
                let _ = InvalidateRect(dh, None, false);
                let _ = UpdateWindow(dh);
                if !opts.self_test_dash {
                    notify_pill_dash_state(true);
                }
            } else {
                create_dashboard_window_local(opts.start_tab);
            }

            if opts.self_test_dash {
                let mut out = std::io::stdout();
                let _ = writeln!(out, "SELF_TEST_DASH_READY");
                let _ = out.flush();
                if !opts.self_test_quick {
                    exercise_all_dashboard_views();
                }
                let dash_open_mb = read_self_private_mb();
                let (sessions, total_tokens, total_usd) = with_app(|app| {
                    (
                        app.snapshot.sessions.len(),
                        app.snapshot.agg.total.total_tokens(),
                        app.snapshot.agg.total.cost.total_usd(),
                    )
                })
                .unwrap_or((0, 0, 0.0));
                let _ = writeln!(
                    out,
                    "SELF_TEST_DASH_OK sessions={sessions} total_tokens={total_tokens} total_usd={total_usd:.2} dash_open_mb={dash_open_mb:.1}"
                );
                let _ = out.flush();
                destroy_dashboard_safe();
                clear_app();
                CoUninitialize();
                return Ok(());
            }
        } else {
            with_app(|app| {
                // Initial tray tooltip, icon, and alert evaluation already ran above;
                // only dispatch initial balloon alerts (if any) without duplicating formatting.
                app.dispatch_alert_balloons(init_events);
                app.sync_tray_taskbar_pin();
            });
            if (!prefs.tray_hover_mode && prefs.pill_visible) || opts.self_test {
                with_app(|app| app.redraw_pill());
                let _ = ShowWindow(pill_hwnd, SW_SHOWNOACTIVATE);
                ensure_pill_topmost_if_needed(true);
            }
            compact_heap_and_trim_working_set();
            if (opts.open_detail || auto_open_first_run) && !opts.self_test {
                open_or_focus_dashboard_safe();
            }
        }

        if opts.self_test && !opts.dashboard_only {
            let (cold_ms, light_theme, forward_args, pill_sessions, pill_tokens, pill_usd) =
                with_app(|app| {
                    (
                        app.snapshot.scan_ms,
                        app.light_theme,
                        app.forward_args.clone(),
                        app.snapshot.sessions.len(),
                        app.snapshot.agg.total.total_tokens(),
                        app.snapshot.agg.total.cost.total_usd(),
                    )
                })
                .unwrap_or((0.0, false, Vec::new(), 0, 0, 0.0));
            let idle_mb = read_self_private_mb();
            let t_cached = Instant::now();
            with_app(|app| {
                if !app.demo_mode {
                    if let Some(sc) = app.try_scanner_mut_blocking(false) {
                        let (delta, patch) = sc.scan_if_changed_detached();
                        let _ = delta;
                        patch.apply_to(&mut app.snapshot);
                    }
                }
            });
            let cached_ms = t_cached.elapsed().as_secs_f64() * 1000.0;

            // Spawn real out-of-process `--dashboard-only` child #1: measures honest end-to-end
            // cold open latency (CreateProcess + overlapped scan/D2D init + first paint) and peak RAM
            // after rendering all 7 tabs x 3 modes.
            let child1 = run_self_test_dash_child(false, light_theme, &forward_args);
            let (open_ms, open_mb, child_sessions, child_tokens) = child1
                .map(|r| (r.ready_ms, r.dash_open_mb, r.sessions, r.total_tokens))
                .unwrap_or((0.0, 0.0, 0, 0));

            // Child #1 has fully exited -> OS reclaimed 100% of dashboard RAM. Measure pill process!
            compact_heap_and_trim_working_set();
            let hide_priv_mb = read_self_private_mb();
            let hide_ws_mb = read_self_working_set_mb();
            let pill_plus_dash_mb = f64::from(idle_mb) + open_mb;

            // Spawn real `--dashboard-only` child #2 to measure warm-FS reopen latency end-to-end.
            let reopen_ms = run_self_test_dash_child(true, light_theme, &forward_args)
                .map(|r| r.ready_ms)
                .unwrap_or(0.0);

            let parity_note = if child_sessions != pill_sessions || child_tokens != pill_tokens {
                format!(" parity_mismatch=pill({pill_sessions},{pill_tokens})!=dash({child_sessions},{child_tokens})")
            } else {
                String::new()
            };
            let (pill_d2d_loaded, pill_dwrite_loaded) = d2d::loaded_graphics_dlls();
            let summary = format!(
                "RUST_SELF_TEST_OK theme={} sessions={} total_tokens={} total_usd={:.2} cold_scan_ms={:.1} cached_ms={:.2} open1_ms={:.1} reopen_ms={:.1} pill_idle_mb={:.1} dash_open_mb={:.1} hide_priv_mb={:.1} hide_ws_mb={:.1} pill_plus_dash_mb={:.1} pill_d2d_loaded={} pill_dwrite_loaded={}{}",
                if light_theme { "paper" } else { "obsidian" },
                pill_sessions,
                pill_tokens,
                pill_usd,
                cold_ms,
                cached_ms,
                open_ms,
                reopen_ms,
                idle_mb,
                open_mb,
                hide_priv_mb,
                hide_ws_mb,
                pill_plus_dash_mb,
                pill_d2d_loaded,
                pill_dwrite_loaded,
                parity_note,
            );
            let _ = writeln!(std::io::stdout(), "{summary}");
            let _ = std::io::stdout().flush();
            if !pill_hwnd.0.is_null() {
                let _ = DestroyWindow(pill_hwnd);
            }
            clear_app();
            CoUninitialize();
            return Ok(());
        }

        // Start event-driven directory watcher, session-lock & display-power notifications, and coalesced timers.
        with_app(|app| {
            let owner_hwnd = app.timer_owner_hwnd();
            if !owner_hwnd.0.is_null() {
                if register_session_notifications(owner_hwnd) {
                    app.wts_registered_hwnd = owner_hwnd;
                }
                app.power_guard = ConsoleDisplayPowerGuard::register(owner_hwnd);

                if !app.demo_mode {
                    let exe_dir = std::env::current_exe()
                        .ok()
                        .and_then(|p| p.parent().map(std::path::Path::to_path_buf));
                    let watched: Vec<(PathBuf, bool)> = app
                        .try_scanner_mut_blocking(false)
                        .map(|sc| sc.watched_dirs())
                        .unwrap_or_default()
                        .into_iter()
                        .map(|dir| {
                            // Watch companion/config dirs non-recursively so unrelated sibling repos/builds never wake Gauge;
                            // watch whitelisted agent log trees recursively.
                            let is_exe_dir = exe_dir.as_ref().is_some_and(|e| e == &dir);
                            let is_agent_tree = app.snapshot.data_dirs.iter().any(|(_, d)| dir.starts_with(d));
                            let subtree = is_agent_tree && !is_exe_dir;
                            (dir, subtree)
                        })
                        .collect();
                    app.dir_watcher = DirWatcher::start(watched, owner_hwnd, WM_APP_FILES_CHANGED);
                }
            }
            app.sync_timers();
        });

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            if msg.message == WM_KEYDOWN {
                let target = with_app(|app| app.pricing_edits.classify_hwnd(msg.hwnd)).flatten();
                if let Some(t) = target {
                    let vk = msg.wParam.0 as u16;
                    let ctrl = (GetKeyState(VK_CONTROL.0 as i32) as u16 & 0x8000) != 0;
                    let shift = (GetKeyState(VK_SHIFT.0 as i32) as u16 & 0x8000) != 0;
                    if ctrl && vk == 0x41 {
                        let _ = SendMessageW(msg.hwnd, EM_SETSEL, WPARAM(0), LPARAM(-1));
                        continue;
                    }
                    match t {
                        EditTarget::Five(idx, mode) => {
                            if vk == VK_TAB.0 {
                                let count = if mode == 2 { 4 } else { 5 };
                                let next = if shift {
                                    (idx + count - 1) % count
                                } else {
                                    (idx + 1) % count
                                };
                                with_app(|app| app.pricing_edits.focus_field(next));
                                continue;
                            }
                            if vk == VK_RETURN.0 {
                                with_app(|app| {
                                    if mode == 2 {
                                        app.save_budget_from_editor();
                                    } else {
                                        app.save_pricing_from_editor();
                                    }
                                });
                                continue;
                            }
                            if vk == VK_ESCAPE.0 {
                                with_app(|app| {
                                    if let Some(dh) = app.dash_hwnd {
                                        let _ = SetFocus(dh);
                                    }
                                    if let Some(view) = &mut app.dash_view {
                                        view.pricing_focused_field = None;
                                    }
                                    app.invalidate_dashboard();
                                });
                                continue;
                            }
                        }
                        EditTarget::Search => {
                            if vk == VK_ESCAPE.0 {
                                with_app(|app| {
                                    if let Some(dh) = app.dash_hwnd {
                                        app.cancel_search_debounce(dh);
                                    }
                                    app.pricing_edits.set_search_text("");
                                    if let Some(view) = &mut app.dash_view {
                                        view.search_query.clear();
                                        view.search_focused = false;
                                        view.scroll_rows = 0;
                                    }
                                    if let Some(dh) = app.dash_hwnd {
                                        let _ = SetFocus(dh);
                                    }
                                    app.invalidate_dashboard();
                                });
                                continue;
                            }
                            if vk == VK_RETURN.0 {
                                with_app(|app| {
                                    if let Some(dh) = app.dash_hwnd {
                                        app.flush_search_debounce(dh);
                                        let _ = SetFocus(dh);
                                    }
                                    if let Some(view) = &mut app.dash_view {
                                        view.search_focused = false;
                                    }
                                    app.invalidate_dashboard();
                                });
                                continue;
                            }
                        }
                        EditTarget::Date(idx) => {
                            if vk == VK_TAB.0 {
                                with_app(|app| app.pricing_edits.focus_date(1 - idx));
                                continue;
                            }
                            if vk == VK_RETURN.0 {
                                with_app(|app| app.apply_custom_dates_from_editor());
                                continue;
                            }
                            if vk == VK_ESCAPE.0 {
                                with_app(|app| {
                                    if let Some(dh) = app.dash_hwnd {
                                        let _ = SetFocus(dh);
                                    }
                                    if let Some(view) = &mut app.dash_view {
                                        view.custom_date_focused = None;
                                    }
                                    app.invalidate_dashboard();
                                });
                                continue;
                            }
                        }
                    }
                }
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        with_app(|app| {
            app.dir_watcher.take();
            app.shutdown_scanner_and_flush();
            app.power_guard.take();
            if !app.wts_registered_hwnd.0.is_null() {
                unregister_session_notifications(app.wts_registered_hwnd);
                app.wts_registered_hwnd = HWND::default();
            }
        });
        clear_app();
        CoUninitialize();
    }

    Ok(())
}

fn main() {
    let opts = parse_args();
    let show_panic_dialog = !(opts.self_test
        || opts.self_test_dash
        || opts.show_help
        || opts.show_version
        || opts.cli_report_args.is_some());
    install_panic_hook(show_panic_dialog);
    let _ = run_app(opts);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::controls::{search_debounce_delay_ms, SEARCH_DEBOUNCE_MS};
    use crate::app::tray::build_quick_session_menu_items;
    use crate::cli::parse_args_from;
    use crate::self_test::parse_dash_child_ok_line;
    use crate::stats::ScanSnapshot;
    use std::collections::HashMap;
    use std::collections::BTreeSet;

    fn mk_snap(sessions: Vec<stats::SessionInfo>, data_dirs: Vec<(stats::SourceKind, PathBuf)>) -> ScanSnapshot {
        let agg = stats::aggregate_sessions(&sessions);
        ScanSnapshot {
            data_dir: PathBuf::from("."),
            data_dirs,
            sessions,
            agg,
            statusline: None,
            statusline_changed: false,
            quota_providers: Vec::new(),
            budget: quota::BudgetConfig::default(),
            budget_changed: false,
            budget_path: None,
            session_meta: HashMap::new(),
            session_meta_changed: false,
            session_meta_path: None,
            archived_sessions_count: 0,
            archive_enabled: false,
            archive_path: None,
            model_rate_labels: HashMap::new(),
            pricing_rows: Vec::new(),
            pricing_path: None,
            custom_pricing_count: 0,
            pricing_changed: false,
            skipped_empty: 0,
            skipped_lines: 0,
            files_cached: 0,
            files_reparsed: 0,
            scan_ms: 0.0,
            warning: None,
        }
    }

    fn mk_sess(cid: &str, title: &str, source: stats::SourceKind, is_subagent: bool) -> stats::SessionInfo {
        let now = Some(Local::now());
        stats::SessionInfo {
            conversation_id: cid.to_string(),
            title: title.to_string(),
            workspace: String::new(),
            source,
            is_archived: false,
            is_subagent,
            parent_id: None,
            parent_title: String::new(),
            turns: Vec::new().into(),
            tool_pool: Vec::new().into(),
            counts: stats::TokenCounts::default(),
            models: BTreeSet::new(),
            primary_model: stats::intern_str("-"),
            active_duration_secs: 0,
            compaction_count: 0,
            thinking_turns: 0,
            first_time: now,
            last_time: now,
            last_file_mtime_utc: None,
            is_running_hint: false,
        }
    }

    #[test]
    fn test_cli_discovery_filter_flags() {
        let def = parse_args_from(Vec::<String>::new(), false);
        assert_eq!(def.discovery_filter, stats::SourceDiscoveryFilter::All);

        let agy = parse_args_from(["--agy-only"], false);
        assert_eq!(agy.discovery_filter, stats::SourceDiscoveryFilter::AgyOnly);

        let csv = parse_args_from(["--agents", "claude,codex"], false);
        assert_eq!(
            csv.discovery_filter,
            stats::SourceDiscoveryFilter::Families(vec![
                stats::AgentFamily::ClaudeCode,
                stats::AgentFamily::Codex,
            ])
        );

        let eq_and_alias = parse_args_from(["--agent=gemini", "--agents", "agy"], false);
        assert_eq!(
            eq_and_alias.discovery_filter,
            stats::SourceDiscoveryFilter::Families(vec![
                stats::AgentFamily::GeminiCli,
                stats::AgentFamily::Antigravity,
            ])
        );

        // --agy-only takes precedence over --agents (parity with Python CLI)
        let agy_wins = parse_args_from(["--agents", "claude,codex", "--agy-only"], false);
        assert_eq!(agy_wins.discovery_filter, stats::SourceDiscoveryFilter::AgyOnly);

        // --data-dir stays backward compatible
        let dd = parse_args_from(["--data-dir", r"C:\Users\alice\.claude"], false);
        assert_eq!(dd.data_dirs.len(), 1);
        assert_eq!(dd.data_dirs[0].0, stats::SourceKind::ClaudeCode);

        let grok = parse_args_from(["--agents", "grok-build,xai"], false);
        assert_eq!(
            grok.discovery_filter,
            stats::SourceDiscoveryFilter::Families(vec![stats::AgentFamily::GrokBuild])
        );

        let help_short = parse_args_from(["-h"], false);
        assert!(help_short.show_help && !help_short.show_version);
        let help_long = parse_args_from(["--help"], false);
        assert!(help_long.show_help);
        let ver_short = parse_args_from(["-V"], false);
        assert!(ver_short.show_version && !ver_short.show_help);
        let ver_long = parse_args_from(["--version"], false);
        assert!(ver_long.show_version);
    }

    #[test]
    fn test_quick_session_menu_prefixes_single_vs_multi_agent() {
        let s_agy = mk_sess("11111111-1111-1111-1111-111111111111", "AGY task", stats::SourceKind::Cli, false);
        let s_app = mk_sess("22222222-2222-2222-2222-222222222222", "App task", stats::SourceKind::App, false);
        let snap_agy = mk_snap(vec![s_agy.clone(), s_app.clone()], Vec::new());
        let items_agy = build_quick_session_menu_items(&snap_agy);
        assert_eq!(items_agy.len(), 1);
        assert!(!items_agy[0].label.contains("[AGY]"));
        assert!(items_agy[0].label.starts_with("AGY task"));

        let s_claude = mk_sess("aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa", "Claude task", stats::SourceKind::ClaudeCode, false);
        let s_codex = mk_sess("bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb", "Codex task", stats::SourceKind::Codex, false);
        let s_gemini = mk_sess("cccccccc-cccc-cccc-cccc-cccccccccccc", "Gemini task", stats::SourceKind::GeminiCli, false);
        let s_sub = mk_sess("aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa__sub1", "Sub task", stats::SourceKind::ClaudeCode, true);
        let snap_multi = mk_snap(
            vec![s_agy, s_app, s_claude, s_codex, s_gemini, s_sub],
            Vec::new(),
        );
        let items_multi = build_quick_session_menu_items(&snap_multi);
        assert_eq!(items_multi.len(), 4);
        assert!(items_multi.iter().any(|i| i.label.starts_with("[AGY] AGY task")));
        assert!(items_multi.iter().any(|i| i.label.starts_with("[Claude] Claude task")));
        assert!(items_multi.iter().any(|i| i.label.starts_with("[Codex] Codex task")));
        assert!(items_multi.iter().any(|i| i.label.starts_with("[Gemini] Gemini task")));
    }

    #[test]
    fn test_compute_timer_intervals_paused_power_and_states() {
        // Locked / display-off pauses BOTH telemetry and token timers (0 wakeups) regardless of watcher health
        assert_eq!(
            AppState::compute_timer_intervals(true, true, true, true, true, false, false, true, true, true, 3, true, true, true),
            (0, 0)
        );
        assert_eq!(
            AppState::compute_timer_intervals(true, false, true, false, false, false, false, true, false, false, 0, false, false, false),
            (0, 0)
        );

        // Idle visible pill with healthy watcher: 1s telemetry (CPU on), 60s safety poll
        assert_eq!(
            AppState::compute_timer_intervals(false, false, true, true, true, false, false, true, true, true, 0, false, false, true),
            (1000, 60_000)
        );

        // Active running session with healthy watcher: 30s safety poll
        assert_eq!(
            AppState::compute_timer_intervals(false, false, true, true, true, false, false, true, true, true, 0, false, true, true),
            (1000, 30_000)
        );

        // Unhealthy watcher falls back to 15s idle / 30s hidden / 3s active
        assert_eq!(
            AppState::compute_timer_intervals(false, false, true, false, true, false, false, true, false, false, 0, false, false, false),
            (2000, 15_000)
        );
        assert_eq!(
            AppState::compute_timer_intervals(false, false, false, false, false, false, true, false, false, false, 0, false, false, false),
            (0, 30_000)
        );
        assert_eq!(
            AppState::compute_timer_intervals(false, true, false, false, false, false, true, false, false, false, 0, false, false, false),
            (1000, 3_000)
        );
    }

    #[test]
    fn test_search_debounce_delay_ms() {
        assert_eq!(search_debounce_delay_ms(""), None);
        assert_eq!(search_debounce_delay_ms("a"), Some(SEARCH_DEBOUNCE_MS));
        assert_eq!(search_debounce_delay_ms("claude"), Some(SEARCH_DEBOUNCE_MS));
    }

    #[test]
    fn test_scan_has_running_session_ignores_archived() {
        let mut s_arch = mk_sess("arch-1", "Archived", stats::SourceKind::Cli, false);
        s_arch.is_running_hint = true;
        s_arch.is_archived = true;
        let snap_arch = mk_snap(vec![s_arch.clone()], Vec::new());
        assert!(!AppState::scan_has_running_session(&snap_arch));

        let mut s_live = mk_sess("live-1", "Live", stats::SourceKind::Cli, false);
        s_live.is_running_hint = true;
        let snap_live = mk_snap(vec![s_arch, s_live], Vec::new());
        assert!(AppState::scan_has_running_session(&snap_live));
    }

    #[test]
    fn test_cli_out_of_process_dashboard_flags_and_forwarding() {
        let parsed = parse_args_from(
            [
                "--dashboard-only",
                "--tab",
                "sessions",
                "--no-archive",
                "--agy-only",
                "--pricing",
                "p.json",
                "--data-dir",
                r"C:\tmp\d",
                "--self-test-dash",
                "--self-test-quick",
            ],
            false,
        );
        assert!(parsed.dashboard_only);
        assert_eq!(parsed.start_tab, DashInitialTab::Sessions);
        assert!(parsed.self_test_dash);
        assert!(parsed.self_test_quick);
        assert_eq!(
            parsed.forward_args,
            vec!["--no-archive", "--agy-only", "--pricing", "p.json", "--data-dir", r"C:\tmp\d"]
        );

        let eq = parse_args_from(
            ["--tab=Sessions", "--agents=claude", "--dock=top-center", "--top-auto-hide"],
            false,
        );
        assert_eq!(eq.start_tab, DashInitialTab::Sessions);
        assert_eq!(eq.dock_anchor, Some(DockAnchor::TopCenter));
        assert_eq!(eq.top_auto_hide, Some(true));
        assert_eq!(eq.forward_args, vec!["--agents=claude"]);

        let budget_tab = parse_args_from(["--tab", "budget", "--dock", "top-right"], false);
        assert_eq!(budget_tab.start_tab, DashInitialTab::Budget);
        assert_eq!(budget_tab.dock_anchor, Some(DockAnchor::TopRight));

        assert_eq!(
            parse_dash_child_ok_line(
                "SELF_TEST_DASH_OK sessions=234 total_tokens=123456 total_usd=12.34 dash_open_mb=24.5"
            ),
            Some((234, 123_456, 24.5))
        );
        assert_eq!(parse_dash_child_ok_line("SELF_TEST_DASH_READY"), None);

        let cli_sub = parse_args_from(["cli", "--compact", "--human"], false);
        assert_eq!(
            cli_sub.cli_report_args,
            Some(vec!["cli".to_string(), "--compact".to_string(), "--human".to_string()])
        );
        let cli_flag = parse_args_from(["--view=health", "--format", "json"], false);
        assert_eq!(
            cli_flag.cli_report_args,
            Some(vec!["--view=health".to_string(), "--format".to_string(), "json".to_string()])
        );

        let demo_opts = parse_args_from(["--demo", "--light"], true);
        assert!(demo_opts.demo_mode);
        assert!(demo_opts.no_archive);
        assert!(demo_opts.data_dirs.is_empty(), "demo mode must not scan host dirs");
        assert_eq!(demo_opts.forward_args, vec!["--demo"]);
    }

    #[test]
    fn test_demo_snapshot_is_self_contained_with_multi_agent_and_quotas() {
        let snap = stats::build_demo_snapshot();
        assert!(snap.sessions.len() >= 4);
        assert!(snap.agg.total.total_tokens() > 0);
        assert!(snap.agg.total.cost.total_usd() > 0.0);
        assert_eq!(snap.quota_providers.len(), 3);
        assert!(snap
            .quota_providers
            .iter()
            .any(|p| p.provider == quota::QuotaProviderKind::Antigravity));
        assert!(snap
            .quota_providers
            .iter()
            .any(|p| p.provider == quota::QuotaProviderKind::ClaudeCode));
        assert!(snap
            .quota_providers
            .iter()
            .any(|p| p.provider == quota::QuotaProviderKind::Codex));
        assert!(!snap.archive_enabled);
        assert!(snap.pricing_path.is_none());
        assert!(snap.budget_path.is_none());
        assert!(snap.session_meta_path.is_none());
    }

    #[test]
    fn test_crash_log_write_and_rotation_in_temp_dir() {
        let base = std::env::temp_dir().join(format!("gauge_crash_log_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let log_path = base.join("crash.log");

        append_crash_log_to(&log_path, "first panic line\n").unwrap();
        assert_eq!(std::fs::read_to_string(&log_path).unwrap(), "first panic line\n");

        // Trigger rotation at CRASH_LOG_MAX_BYTES (256 KiB)
        let big = "x".repeat(CRASH_LOG_MAX_BYTES as usize + 32);
        append_crash_log_to(&log_path, &big).unwrap();
        append_crash_log_to(&log_path, "after rotation\n").unwrap();

        let rotated = log_path.with_extension("log.1");
        assert!(rotated.is_file(), "crash.log.1 should exist after rotation");
        assert_eq!(std::fs::read_to_string(&log_path).unwrap(), "after rotation\n");

        let _ = std::fs::remove_dir_all(&base);
    }
}
