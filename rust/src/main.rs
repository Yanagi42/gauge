#![cfg_attr(not(test), windows_subsystem = "windows")]

//! Ultra-lightweight, strictly read-only multi-agent Token & System Monitor
//! (Antigravity CLI/App/IDE + Claude Code + OpenAI Codex CLI + Gemini CLI).
//!
//! Craft & Architecture:
//!   - Bottom-right per-pixel-alpha floating pill (live CPU sparkline + radial RAM ring)
//!     rendered via pure CPU-SDF + 2x-supersampled GDI text -> `UpdateLayeredWindow`
//!     (zero Direct2D/DirectWrite/WARP in the resident pill process).
//!   - Curated Obsidian Charcoal & Warm Paper editorial themes (zero neon AI clichés).
//!   - Clicking launches an independent `--dashboard-only` process (`ID2D1HwndRenderTarget`)
//!     so closing the dashboard reclaims 100% of its memory back to the OS immediately.

mod commands;
mod d2d;
mod dashboard;
mod pill;
mod telemetry;

pub use gauge::{archive, launcher, pricing, quota, session_meta, stats};

use std::cell::RefCell;
#[cfg(test)]
use std::collections::HashMap;
use std::collections::HashSet;
use std::io::{BufRead, BufReader, Write as _};
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use chrono::{Local, NaiveDate, Timelike, Utc};

use windows::core::{w, Result, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Gdi::{
    BeginPaint, ClientToScreen, CreateFontW, CreateSolidBrush, DeleteObject, EndPaint,
    InvalidateRect, SetBkColor, SetTextColor, UpdateWindow, CLEARTYPE_QUALITY,
    CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET, DEFAULT_PITCH, FF_MODERN, FW_NORMAL, HBRUSH, HDC, HFONT,
    HGDIOBJ, OUT_DEFAULT_PRECIS, PAINTSTRUCT,
};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{GetDpiForSystem, GetSystemMetricsForDpi};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetFocus, GetKeyState, ReleaseCapture, SetCapture, SetFocus, TrackMouseEvent, TME_LEAVE,
    TRACKMOUSEEVENT, VK_BACK, VK_CONTROL, VK_DOWN, VK_ESCAPE, VK_F5, VK_MENU, VK_RETURN, VK_SHIFT,
    VK_TAB, VK_UP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyIcon, DestroyMenu,
    DestroyWindow, DispatchMessageW, FindWindowW, GetCursorPos, GetMessageW,
    GetWindowTextLengthW, GetWindowTextW, IsIconic, IsWindowVisible, KillTimer, LoadCursorW,
    LoadImageW, MessageBoxW, MoveWindow, PostMessageW, PostQuitMessage, RegisterClassExW,
    SendMessageW, SetCursor, SetForegroundWindow, SetWindowPos, SetWindowTextW, ShowWindow,
    TrackPopupMenu, TranslateMessage, CS_HREDRAW, CS_VREDRAW, ES_AUTOHSCROLL, HCURSOR, HICON,
    HMENU, HWND_NOTOPMOST, HWND_TOPMOST, ICON_BIG, ICON_SMALL, IDC_ARROW, IDC_HAND, IDYES,
    IMAGE_ICON, LR_DEFAULTCOLOR, MB_ICONQUESTION, MB_ICONWARNING, MB_YESNO, MF_GRAYED,
    MF_SEPARATOR, MF_STRING, MINMAXINFO, MSG, PBT_APMRESUMEAUTOMATIC, PBT_APMRESUMESUSPEND,
    PBT_APMSUSPEND, PBT_POWERSETTINGCHANGE, SM_CXICON, SM_CXSMICON, SM_CYICON, SM_CYSMICON,
    SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SW_HIDE, SW_RESTORE, SW_SHOW, SW_SHOWNOACTIVATE,
    TPM_LEFTALIGN, TPM_RETURNCMD, TPM_TOPALIGN, WINDOWPOS, WM_ACTIVATEAPP, WM_CAPTURECHANGED,
    WM_CLOSE, WM_COMMAND, WM_CTLCOLOREDIT, WM_DESTROY, WM_DPICHANGED, WM_ENDSESSION,
    WM_ERASEBKGND, WM_GETMINMAXINFO, WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE,
    WM_MOUSEWHEEL, WM_PAINT, WM_POWERBROADCAST, WM_RBUTTONUP, WM_SETCURSOR, WM_SETFONT,
    WM_SETICON, WM_SIZE, WM_TIMER, WM_WINDOWPOSCHANGING, WM_WTSSESSION_CHANGE, WNDCLASSEXW,
    WS_CHILD, WS_CLIPCHILDREN, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_OVERLAPPEDWINDOW, WS_POPUP, WS_TABSTOP, WS_VISIBLE, WTS_SESSION_LOCK, WTS_SESSION_UNLOCK,
};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const RES_ICON_NORMAL: u16 = 1;
const RES_ICON_WARN: u16 = 2;
const RES_ICON_CRIT: u16 = 3;

const WM_SETTINGCHANGE: u32 = 0x001A;
const SPI_SETWORKAREA: usize = 0x002F;
const WM_DISPLAYCHANGE: u32 = 0x007E;
const WM_SYSCOMMAND: u32 = 0x0112;
const SC_MINIMIZE: usize = 0xF020;
const SIZE_MINIMIZED: usize = 1;
const WM_MOUSELEAVE: u32 = 0x02A3;
const WM_PRINTCLIENT: u32 = 0x0318;
const EM_SETSEL: u32 = 0x00B1;
const EM_SETCUEBANNER: u32 = 0x1501;
const EN_SETFOCUS: u16 = 0x0100;
const EN_KILLFOCUS: u16 = 0x0200;
const EN_CHANGE: u16 = 0x0300;

use commands::{
    ExportCommand, CMD_DOCK_ANCHOR_BASE, CMD_EXPORT_CALLS_CSV, CMD_EXPORT_DAILY_CSV,
    CMD_EXPORT_JSON, CMD_EXPORT_SESSIONS_CSV, CMD_EXPORT_STATUSLINE_CFG,
    CMD_EXPORT_STATUSLINE_CMD, CMD_MONITOR_BASE, CMD_MONITOR_MAX_COUNT, CMD_OPEN_BUDGET_BRIDGE,
    CMD_OPEN_CONFIG_DIR, CMD_OPEN_DETAIL, CMD_OPEN_SESSIONS_TAB, CMD_PILL_ITEMS_RESET,
    CMD_PILL_ITEM_BASE, CMD_PILL_ITEM_COUNT, CMD_QUICK_RESUME_BASE, CMD_QUICK_RESUME_COUNT,
    CMD_QUIT, CMD_REDOCK, CMD_REFRESH, CMD_SESS_COPY_CMD, CMD_SESS_COPY_DETAIL, CMD_SESS_COPY_ID,
    CMD_SESS_INSPECT_PARENT, CMD_SESS_OPEN_WS, CMD_SESS_RESUME, CMD_SESS_RESUME_PARENT,
    CMD_SESS_SHOW_CALLS, CMD_SESS_SHOW_SUBS, CMD_SESS_TOGGLE_PIN, CMD_TERMINAL_NAMED_PROFILE_BASE,
    CMD_TERMINAL_OPEN_CONFIG, CMD_TERMINAL_PRESET_BASE, CMD_TERMINAL_PRESET_COUNT,
    CMD_TERMINAL_TOGGLE_KEEP_OPEN, CMD_TERMINAL_TOGGLE_NEW_WIN, CMD_TERMINAL_WT_PROFILE_AUTO,
    CMD_TERMINAL_WT_PROFILE_BASE, CMD_TOGGLE_AUTOSTART, CMD_TOGGLE_HIDE_FULLSCREEN,
    CMD_TOGGLE_HUMAN, CMD_TOGGLE_LIGHT, CMD_TOGGLE_NOTIFICATIONS, CMD_TOGGLE_PILL_VISIBLE,
    CMD_TOGGLE_PRIVACY, CMD_TOGGLE_TOPMOST, CMD_TOGGLE_TOP_AUTO_HIDE, CMD_TOGGLE_TRAY_HOVER,
    IDC_DATE_EDIT_BASE, IDC_PRICING_EDIT_BASE, IDC_SEARCH_EDIT, MAX_TERMINAL_MENU_PROFILES,
    TIMER_FILES_DEBOUNCE, TIMER_PILL_SURFACE_IDLE, TIMER_SEARCH_DEBOUNCE, TIMER_TELEMETRY,
    TIMER_TOKENS, TIMER_TOP_AUTO_HIDE, TIMER_TRAY_HOVER, WM_APP_ACTIVATE_INSTANCE,
    WM_APP_DASH_STATE, WM_APP_FILES_CHANGED, WM_APP_OPEN_BUDGET_TAB, WM_APP_OPEN_SESSIONS_TAB,
    WM_APP_SYNC_META, WM_APP_SYNC_PREFS, WM_APP_TRAY,
};
use d2d::{theme_for, D2DFactories, Fonts};
use dashboard::{
    fmt_relative_time_cn, BreakdownMode, ClickAction, DailyViewMode, DashboardView, ModelViewMode,
    OverviewTopMode, Tab, TelemetryRepaintMode, WeeklyMode,
};
use pill::{show_context_menu, PillRenderer, QuickSessionMenuItem};
use pricing::ModelRate;
use stats::{DateScope, IncrementalScanner, ScanDelta, ScanHints, ScanSnapshot};
use telemetry::{
    apply_pill_topmost, apply_win11_frame, broadcast_prefs_sync, clamp_pos_to_monitors,
    clamp_pos_to_work_area, compact_heap_and_trim_working_set, copy_text_to_clipboard,
    dpi_for_point, enable_dpi_awareness, get_work_area, guard_topmost_windowpos,
    inspect_pill_topmost_health, invalidate_monitors_cache, is_autostart_enabled,
    is_cursor_in_top_auto_hide_zone, is_cursor_in_tray_hover_zone, is_pill_top_docked,
    load_user_prefs, load_user_prefs_with_first_run, monitor_index_for_point,
    parse_console_display_state, prompt_save_file, read_self_private_mb, read_self_working_set_mb,
    register_session_notifications, register_taskbar_created_msg, save_user_prefs,
    set_autostart_enabled, set_coalesced_timer, set_self_tray_icon_taskbar_promoted,
    snap_dragged_pill_pos, to_wide_null, unregister_session_notifications, wide_pcwstr,
    window_dpi_scale, ConsoleDisplayPowerGuard, DirWatcher, DockAnchor, FullscreenProbe,
    SingleInstanceGuard, SystemTelemetry, TopmostHealth, TrayIcon, TrayPinResult, UserPrefs,
    WatcherHints, PILL_ITEMS_ALL_MASK, PILL_ITEMS_DEFAULT, PILL_ITEM_CPU, PILL_ITEM_QUOTA,
    PILL_ITEM_RAM, PILL_ITEM_TOTAL,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum DashInitialTab {
    #[default]
    Default,
    Sessions,
    Budget,
}

impl DashInitialTab {
    fn to_wparam(self) -> usize {
        match self {
            Self::Default => 0,
            Self::Sessions => 1,
            Self::Budget => 2,
        }
    }

    fn from_wparam(v: usize) -> Self {
        match v {
            1 => Self::Sessions,
            2 => Self::Budget,
            _ => Self::Default,
        }
    }
}

const SEARCH_DEBOUNCE_MS: u32 = 70;

#[inline]
fn search_debounce_delay_ms(query: &str) -> Option<u32> {
    if query.is_empty() {
        None
    } else {
        Some(SEARCH_DEBOUNCE_MS)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EditTarget {
    Five(usize, u8),
    Search,
    Date(usize),
}

struct PricingEditControls {
    edits: [HWND; 5],
    search_edit: HWND,
    date_edits: [HWND; 2],
    font: HFONT,
    font_dpi: i32,
    bg_brush: HBRUSH,
    brush_light: bool,
    visible: bool,
    active_count: usize,
    editor_mode: u8, // 0 = none, 1 = pricing (5 fields), 2 = budget (4 fields)
    initialized_values: bool,
    last_rects_px: [(i32, i32, i32, i32); 5],
    search_visible: bool,
    suppress_search_change: bool,
    last_search_rect_px: (i32, i32, i32, i32),
    date_visible: bool,
    date_initialized: bool,
    last_date_rects_px: [(i32, i32, i32, i32); 2],
}

impl Default for PricingEditControls {
    fn default() -> Self {
        Self {
            edits: [HWND::default(); 5],
            search_edit: HWND::default(),
            date_edits: [HWND::default(); 2],
            font: HFONT::default(),
            font_dpi: 0,
            bg_brush: HBRUSH::default(),
            brush_light: false,
            visible: false,
            active_count: 0,
            editor_mode: 0,
            initialized_values: false,
            last_rects_px: [(0, 0, 0, 0); 5],
            search_visible: false,
            suppress_search_change: false,
            last_search_rect_px: (0, 0, 0, 0),
            date_visible: false,
            date_initialized: false,
            last_date_rects_px: [(0, 0, 0, 0); 2],
        }
    }
}

impl Drop for PricingEditControls {
    fn drop(&mut self) {
        unsafe {
            if !self.font.0.is_null() {
                let _ = DeleteObject(HGDIOBJ(self.font.0));
            }
            if !self.bg_brush.0.is_null() {
                let _ = DeleteObject(HGDIOBJ(self.bg_brush.0));
            }
        }
    }
}

impl PricingEditControls {
    fn input_colors(light: bool) -> (COLORREF, COLORREF) {
        if light {
            // bg #F6F4F1, text #1A1A1C (COLORREF is 0x00BBGGRR)
            (COLORREF(0x00F1F4F6), COLORREF(0x001C1A1A))
        } else {
            // bg #141416, text #EDEDEF
            (COLORREF(0x00161414), COLORREF(0x00EFEDED))
        }
    }

    fn all_hwnds(&self) -> [HWND; 8] {
        [
            self.edits[0],
            self.edits[1],
            self.edits[2],
            self.edits[3],
            self.edits[4],
            self.search_edit,
            self.date_edits[0],
            self.date_edits[1],
        ]
    }

    fn ensure_brush(&mut self, light: bool) {
        if !self.bg_brush.0.is_null() && self.brush_light == light {
            return;
        }
        unsafe {
            if !self.bg_brush.0.is_null() {
                let _ = DeleteObject(HGDIOBJ(self.bg_brush.0));
            }
            let (bg, _) = Self::input_colors(light);
            self.bg_brush = CreateSolidBrush(bg);
            self.brush_light = light;
            for h in self.all_hwnds() {
                if !h.0.is_null() {
                    let _ = InvalidateRect(h, None, true);
                }
            }
        }
    }

    fn ensure_font(&mut self, dpi: f32) {
        let dpi_i = dpi.round() as i32;
        if !self.font.0.is_null() && self.font_dpi == dpi_i {
            return;
        }
        unsafe {
            if !self.font.0.is_null() {
                let _ = DeleteObject(HGDIOBJ(self.font.0));
            }
            let height = -((13.5 * dpi / 96.0).round() as i32).max(11);
            self.font = CreateFontW(
                height,
                0,
                0,
                0,
                FW_NORMAL.0 as i32,
                0,
                0,
                0,
                DEFAULT_CHARSET.0 as u32,
                OUT_DEFAULT_PRECIS.0 as u32,
                CLIP_DEFAULT_PRECIS.0 as u32,
                CLEARTYPE_QUALITY.0 as u32,
                (DEFAULT_PITCH.0 | FF_MODERN.0) as u32,
                w!("Consolas"),
            );
            self.font_dpi = dpi_i;
            for h in self.all_hwnds() {
                if !h.0.is_null() {
                    let _ = SendMessageW(h, WM_SETFONT, WPARAM(self.font.0 as usize), LPARAM(1));
                }
            }
        }
    }

    fn create_single_edit(&self, parent: HWND, id: usize) -> Option<HWND> {
        unsafe {
            let hinst = GetModuleHandleW(None).unwrap_or_default();
            let style = WS_CHILD
                | WS_TABSTOP
                | windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(ES_AUTOHSCROLL as u32);
            let h = CreateWindowExW(
                Default::default(),
                w!("EDIT"),
                w!(""),
                style,
                0,
                0,
                10,
                10,
                parent,
                HMENU(id as *mut core::ffi::c_void),
                hinst,
                None,
            )
            .ok()?;
            if !self.font.0.is_null() {
                let _ = SendMessageW(h, WM_SETFONT, WPARAM(self.font.0 as usize), LPARAM(0));
            }
            let _ = WS_VISIBLE;
            Some(h)
        }
    }

    fn ensure_created(&mut self, parent: HWND, dpi: f32, light: bool) {
        self.ensure_brush(light);
        self.ensure_font(dpi);
        if !self.edits[0].0.is_null() {
            return;
        }
        for i in 0..5 {
            if let Some(h) = self.create_single_edit(parent, IDC_PRICING_EDIT_BASE + i) {
                self.edits[i] = h;
            }
        }
    }

    fn ensure_search_created(&mut self, parent: HWND, dpi: f32, light: bool) {
        self.ensure_brush(light);
        self.ensure_font(dpi);
        if !self.search_edit.0.is_null() {
            return;
        }
        if let Some(h) = self.create_single_edit(parent, IDC_SEARCH_EDIT) {
            let cue = to_wide_null("搜索标题 / 模型 / 工具 / 来源 (/)");
            unsafe {
                let _ = SendMessageW(h, EM_SETCUEBANNER, WPARAM(1), LPARAM(cue.as_ptr() as isize));
            }
            self.search_edit = h;
        }
    }

    fn ensure_date_created(&mut self, parent: HWND, dpi: f32, light: bool) {
        self.ensure_brush(light);
        self.ensure_font(dpi);
        if !self.date_edits[0].0.is_null() {
            return;
        }
        for i in 0..2 {
            if let Some(h) = self.create_single_edit(parent, IDC_DATE_EDIT_BASE + i) {
                let cue = to_wide_null("YYYY-MM-DD");
                unsafe {
                    let _ = SendMessageW(h, EM_SETCUEBANNER, WPARAM(1), LPARAM(cue.as_ptr() as isize));
                }
                self.date_edits[i] = h;
            }
        }
    }

    fn sync_layout(
        &mut self,
        parent: HWND,
        dpi: f32,
        light: bool,
        rects_dip: Option<&[D2D_RECT_F]>,
    ) {
        let Some(rects) = rects_dip else {
            self.hide_five_edits(parent);
            return;
        };
        let count = rects.len().min(5);
        if count == 0 {
            self.hide_five_edits(parent);
            return;
        }
        self.ensure_created(parent, dpi, light);
        let scale = dpi / 96.0;
        let prev_count = self.active_count;
        for (i, r) in rects.iter().take(count).enumerate() {
            let h = self.edits[i];
            if h.0.is_null() {
                continue;
            }
            let x = (r.left * scale).round() as i32;
            let y = (r.top * scale).round() as i32;
            let w = ((r.right - r.left) * scale).round().max(12.0) as i32;
            let hh = ((r.bottom - r.top) * scale).round().max(12.0) as i32;
            let tuple = (x, y, w, hh);
            let was_shown = self.visible && i < prev_count;
            if !was_shown || self.last_rects_px[i] != tuple {
                unsafe {
                    let _ = MoveWindow(h, x, y, w, hh, true);
                }
                self.last_rects_px[i] = tuple;
            }
            if !was_shown {
                unsafe {
                    let _ = ShowWindow(h, SW_SHOW);
                }
            }
        }
        // Hide any trailing edits beyond `count` (e.g. 5th edit when switching Pricing -> 4-field Budget)
        for i in count..5 {
            let h = self.edits[i];
            if !h.0.is_null() {
                unsafe {
                    if GetFocus() == h && !parent.0.is_null() {
                        let _ = SetFocus(parent);
                    }
                    let _ = ShowWindow(h, SW_HIDE);
                }
            }
            self.last_rects_px[i] = (0, 0, 0, 0);
        }
        self.visible = true;
        self.active_count = count;
    }

    fn sync_search_layout(
        &mut self,
        parent: HWND,
        dpi: f32,
        light: bool,
        rect_dip: Option<D2D_RECT_F>,
        initial_query: &str,
    ) {
        let Some(r) = rect_dip else {
            if self.search_visible && !self.search_edit.0.is_null() {
                unsafe {
                    if GetFocus() == self.search_edit && !parent.0.is_null() {
                        let _ = SetFocus(parent);
                    }
                    let _ = ShowWindow(self.search_edit, SW_HIDE);
                }
                self.search_visible = false;
            }
            return;
        };
        let newly_created = self.search_edit.0.is_null();
        self.ensure_search_created(parent, dpi, light);
        if self.search_edit.0.is_null() {
            return;
        }
        if newly_created && !initial_query.is_empty() {
            self.set_search_text(initial_query);
        }
        let scale = dpi / 96.0;
        let tuple = (
            (r.left * scale).round() as i32,
            (r.top * scale).round() as i32,
            ((r.right - r.left) * scale).round().max(16.0) as i32,
            ((r.bottom - r.top) * scale).round().max(12.0) as i32,
        );
        if !self.search_visible || self.last_search_rect_px != tuple {
            unsafe {
                let _ = MoveWindow(self.search_edit, tuple.0, tuple.1, tuple.2, tuple.3, true);
            }
            self.last_search_rect_px = tuple;
        }
        if !self.search_visible {
            unsafe {
                let _ = ShowWindow(self.search_edit, SW_SHOW);
            }
        }
        self.search_visible = true;
    }

    fn sync_date_layout(
        &mut self,
        parent: HWND,
        dpi: f32,
        light: bool,
        rects_dip: Option<[D2D_RECT_F; 2]>,
    ) {
        let Some(rects) = rects_dip else {
            if self.date_visible {
                unsafe {
                    let foc = GetFocus();
                    let had_focus = self.date_index_of(foc).is_some();
                    for h in self.date_edits {
                        if !h.0.is_null() {
                            let _ = ShowWindow(h, SW_HIDE);
                        }
                    }
                    if had_focus && !parent.0.is_null() {
                        let _ = SetFocus(parent);
                    }
                }
                self.date_visible = false;
            }
            return;
        };
        self.ensure_date_created(parent, dpi, light);
        let scale = dpi / 96.0;
        for (i, r) in rects.iter().enumerate() {
            let h = self.date_edits[i];
            if h.0.is_null() {
                continue;
            }
            let tuple = (
                (r.left * scale).round() as i32,
                (r.top * scale).round() as i32,
                ((r.right - r.left) * scale).round().max(16.0) as i32,
                ((r.bottom - r.top) * scale).round().max(12.0) as i32,
            );
            if !self.date_visible || self.last_date_rects_px[i] != tuple {
                unsafe {
                    let _ = MoveWindow(h, tuple.0, tuple.1, tuple.2, tuple.3, true);
                }
                self.last_date_rects_px[i] = tuple;
            }
            if !self.date_visible {
                unsafe {
                    let _ = ShowWindow(h, SW_SHOW);
                }
            }
        }
        self.date_visible = true;
    }

    fn hide_five_edits(&mut self, parent: HWND) {
        if !self.visible {
            self.editor_mode = 0;
            self.active_count = 0;
            return;
        }
        unsafe {
            let foc = GetFocus();
            let had_focus = self.index_of(foc).is_some();
            for h in self.edits {
                if !h.0.is_null() {
                    let _ = ShowWindow(h, SW_HIDE);
                }
            }
            if had_focus && !parent.0.is_null() {
                let _ = SetFocus(parent);
            }
        }
        self.visible = false;
        self.active_count = 0;
        self.editor_mode = 0;
    }

    fn hide_all(&mut self, parent: HWND) {
        self.hide_five_edits(parent);
        if self.search_visible && !self.search_edit.0.is_null() {
            unsafe {
                if GetFocus() == self.search_edit && !parent.0.is_null() {
                    let _ = SetFocus(parent);
                }
                let _ = ShowWindow(self.search_edit, SW_HIDE);
            }
            self.search_visible = false;
        }
        if self.date_visible {
            unsafe {
                let foc = GetFocus();
                let had_focus = self.date_index_of(foc).is_some();
                for h in self.date_edits {
                    if !h.0.is_null() {
                        let _ = ShowWindow(h, SW_HIDE);
                    }
                }
                if had_focus && !parent.0.is_null() {
                    let _ = SetFocus(parent);
                }
            }
            self.date_visible = false;
        }
    }

    /// Destroys all hidden child `EDIT` HWNDs when the dashboard hides so USER handles are
    /// reclaimed immediately; controls are lazily recreated (with `search_query` restored) on reopen.
    fn destroy_all_edits(&mut self, parent: HWND) {
        unsafe {
            let foc = GetFocus();
            let had_focus = !foc.0.is_null() && self.all_hwnds().contains(&foc);
            if had_focus && !parent.0.is_null() {
                let _ = SetFocus(parent);
            }
            for h in self.all_hwnds() {
                if !h.0.is_null() {
                    let _ = DestroyWindow(h);
                }
            }
        }
        self.reset_handles();
    }

    fn reset_handles(&mut self) {
        self.edits = [HWND::default(); 5];
        self.search_edit = HWND::default();
        self.date_edits = [HWND::default(); 2];
        self.visible = false;
        self.active_count = 0;
        self.editor_mode = 0;
        self.initialized_values = false;
        self.last_rects_px = [(0, 0, 0, 0); 5];
        self.search_visible = false;
        self.suppress_search_change = false;
        self.last_search_rect_px = (0, 0, 0, 0);
        self.date_visible = false;
        self.date_initialized = false;
        self.last_date_rects_px = [(0, 0, 0, 0); 2];
    }

    /// Releases GDI `HFONT` and `HBRUSH` while the dashboard is hidden after detaching `HFONT`
    /// from any hidden child `EDIT` controls so no control ever references a deleted font.
    fn release_gdi(&mut self) {
        unsafe {
            if !self.font.0.is_null() {
                for h in self.all_hwnds() {
                    if !h.0.is_null() {
                        let _ = SendMessageW(h, WM_SETFONT, WPARAM(0), LPARAM(0));
                    }
                }
                let _ = DeleteObject(HGDIOBJ(self.font.0));
                self.font = HFONT::default();
                self.font_dpi = 0;
            }
            if !self.bg_brush.0.is_null() {
                let _ = DeleteObject(HGDIOBJ(self.bg_brush.0));
                self.bg_brush = HBRUSH::default();
            }
        }
    }

    fn read_hwnd_text(h: HWND) -> String {
        if h.0.is_null() {
            return String::new();
        }
        unsafe {
            let len = GetWindowTextLengthW(h);
            if len <= 0 {
                return String::new();
            }
            let mut buf = vec![0u16; (len + 1) as usize];
            let got = GetWindowTextW(h, &mut buf);
            String::from_utf16_lossy(&buf[..got as usize])
        }
    }

    fn set_values(&mut self, vals: &[String; 5]) {
        for (i, v) in vals.iter().enumerate() {
            let h = self.edits[i];
            if !h.0.is_null() {
                let wide = to_wide_null(v);
                unsafe {
                    let _ = SetWindowTextW(h, wide_pcwstr(&wide));
                }
            }
        }
        self.initialized_values = true;
    }

    fn set_budget_values(&mut self, vals: &[String; 4]) {
        for (i, v) in vals.iter().enumerate() {
            let h = self.edits[i];
            if !h.0.is_null() {
                let wide = to_wide_null(v);
                unsafe {
                    let _ = SetWindowTextW(h, wide_pcwstr(&wide));
                }
            }
        }
        if !self.edits[4].0.is_null() {
            unsafe {
                let _ = SetWindowTextW(self.edits[4], w!(""));
            }
        }
        self.initialized_values = true;
    }

    fn read_values(&self) -> [String; 5] {
        std::array::from_fn(|i| Self::read_hwnd_text(self.edits[i]))
    }

    fn set_search_text(&mut self, val: &str) {
        if self.search_edit.0.is_null() {
            return;
        }
        self.suppress_search_change = true;
        let wide = to_wide_null(val);
        unsafe {
            let _ = SetWindowTextW(self.search_edit, wide_pcwstr(&wide));
        }
        self.suppress_search_change = false;
    }

    fn read_search_text(&self) -> String {
        Self::read_hwnd_text(self.search_edit)
    }

    fn set_date_texts(&mut self, vals: &[String; 2]) {
        for (i, v) in vals.iter().enumerate() {
            let h = self.date_edits[i];
            if !h.0.is_null() {
                let wide = to_wide_null(v);
                unsafe {
                    let _ = SetWindowTextW(h, wide_pcwstr(&wide));
                }
            }
        }
        self.date_initialized = true;
    }

    fn read_date_texts(&self) -> [String; 2] {
        [
            Self::read_hwnd_text(self.date_edits[0]),
            Self::read_hwnd_text(self.date_edits[1]),
        ]
    }

    fn focus_field(&self, idx: usize) {
        if let Some(&h) = self.edits.get(idx) {
            if !h.0.is_null() {
                unsafe {
                    let _ = SetFocus(h);
                    let _ = SendMessageW(h, EM_SETSEL, WPARAM(0), LPARAM(-1));
                }
            }
        }
    }

    fn focus_search(&self) {
        if !self.search_edit.0.is_null() {
            unsafe {
                let _ = SetFocus(self.search_edit);
                let _ = SendMessageW(self.search_edit, EM_SETSEL, WPARAM(0), LPARAM(-1));
            }
        }
    }

    fn focus_date(&self, idx: usize) {
        if let Some(&h) = self.date_edits.get(idx) {
            if !h.0.is_null() {
                unsafe {
                    let _ = SetFocus(h);
                    let _ = SendMessageW(h, EM_SETSEL, WPARAM(0), LPARAM(-1));
                }
            }
        }
    }

    fn index_of(&self, hwnd: HWND) -> Option<usize> {
        if hwnd.0.is_null() {
            return None;
        }
        let n = self.active_count.min(5);
        self.edits[..n].iter().position(|&h| h == hwnd)
    }

    fn is_search_hwnd(&self, hwnd: HWND) -> bool {
        !hwnd.0.is_null() && hwnd == self.search_edit
    }

    fn date_index_of(&self, hwnd: HWND) -> Option<usize> {
        if hwnd.0.is_null() {
            return None;
        }
        self.date_edits.iter().position(|&h| h == hwnd)
    }

    fn classify_hwnd(&self, hwnd: HWND) -> Option<EditTarget> {
        if let Some(idx) = self.index_of(hwnd) {
            Some(EditTarget::Five(idx, self.editor_mode))
        } else if self.is_search_hwnd(hwnd) {
            Some(EditTarget::Search)
        } else {
            self.date_index_of(hwnd).map(EditTarget::Date)
        }
    }

    fn handle_ctlcolor(&mut self, hdc: HDC, light: bool) -> LRESULT {
        self.ensure_brush(light);
        let (bg, fg) = Self::input_colors(light);
        unsafe {
            SetTextColor(hdc, fg);
            SetBkColor(hdc, bg);
        }
        LRESULT(self.bg_brush.0 as isize)
    }
}

fn load_res_icon(res_id: u16, w_px: i32, h_px: i32) -> HICON {
    unsafe {
        let Ok(hinst) = GetModuleHandleW(None) else {
            return HICON::default();
        };
        LoadImageW(
            hinst,
            PCWSTR(res_id as usize as *const u16),
            IMAGE_ICON,
            w_px.max(16),
            h_px.max(16),
            LR_DEFAULTCOLOR,
        )
        .map(|h| HICON(h.0))
        .unwrap_or_default()
    }
}

fn system_icon_metrics_for_dpi(dpi: u32) -> ((i32, i32), (i32, i32)) {
    let dpi = dpi.max(96);
    unsafe {
        let big_w = GetSystemMetricsForDpi(SM_CXICON, dpi).max(16);
        let big_h = GetSystemMetricsForDpi(SM_CYICON, dpi).max(16);
        let sm_w = GetSystemMetricsForDpi(SM_CXSMICON, dpi).max(16);
        let sm_h = GetSystemMetricsForDpi(SM_CYSMICON, dpi).max(16);
        ((big_w, big_h), (sm_w, sm_h))
    }
}

/// Owns HiDPI tray icons (Normal eagerly; Warn/Critical loaded lazily on first alert) and
/// per-window dashboard icons safely without ever destroying `WNDCLASSEXW` class icons or
/// double-freeing fallback handles.
struct AppIcons {
    class_sm_fallback: HICON,
    class_dpi: u32,
    tray_normal: HICON,
    tray_warn: Option<HICON>,
    tray_crit: Option<HICON>,
    tray_dpi: u32,
    owned_tray: Vec<HICON>,
    dash_big: Option<HICON>,
    dash_sm: Option<HICON>,
    dash_dpi: u32,
}

impl AppIcons {
    fn new(class_sm_fallback: HICON, sys_dpi: u32) -> Self {
        let dpi = sys_dpi.max(96);
        let mut owned_tray = Vec::new();
        // Reuse the already-loaded class small icon for normal state at initial system DPI;
        // defer Warn/Critical HICON loading until an alert actually fires (saves 2 USER + 4 GDI handles).
        let tray_normal = if !class_sm_fallback.0.is_null() {
            class_sm_fallback
        } else {
            let (_, (sm_w, sm_h)) = system_icon_metrics_for_dpi(dpi);
            let h = load_res_icon(RES_ICON_NORMAL, sm_w, sm_h);
            Self::push_owned_unique(&mut owned_tray, h);
            h
        };
        Self {
            class_sm_fallback,
            class_dpi: dpi,
            tray_normal,
            tray_warn: None,
            tray_crit: None,
            tray_dpi: dpi,
            owned_tray,
            dash_big: None,
            dash_sm: None,
            dash_dpi: 0,
        }
    }

    fn push_owned_unique(list: &mut Vec<HICON>, h: HICON) {
        if !h.0.is_null() && !list.contains(&h) {
            list.push(h);
        }
    }

    fn reload_tray_for_dpi(&mut self, dpi: u32) -> bool {
        let dpi = dpi.max(96);
        if self.tray_dpi == dpi && !self.tray_normal.0.is_null() {
            return false;
        }
        let fallback = self.class_sm_fallback;
        let (_, (sm_w, sm_h)) = system_icon_metrics_for_dpi(dpi);
        let normal_raw = load_res_icon(RES_ICON_NORMAL, sm_w, sm_h);
        let new_normal = if !normal_raw.0.is_null() { normal_raw } else { fallback };

        let mut new_owned = Vec::new();
        Self::push_owned_unique(&mut new_owned, normal_raw);

        let old_owned = std::mem::replace(&mut self.owned_tray, new_owned);
        self.tray_normal = new_normal;
        self.tray_warn = None;
        self.tray_crit = None;
        self.tray_dpi = dpi;

        for h in old_owned {
            if !self.owned_tray.contains(&h) && h != fallback {
                unsafe {
                    let _ = DestroyIcon(h);
                }
            }
        }
        true
    }

    fn tray_for_severity(&mut self, sev: quota::AlertSeverity) -> HICON {
        match sev {
            quota::AlertSeverity::Normal => self.tray_normal,
            quota::AlertSeverity::Warn => {
                if let Some(h) = self.tray_warn {
                    return h;
                }
                let (_, (sm_w, sm_h)) = system_icon_metrics_for_dpi(self.tray_dpi);
                let raw = load_res_icon(RES_ICON_WARN, sm_w, sm_h);
                Self::push_owned_unique(&mut self.owned_tray, raw);
                let icon = if !raw.0.is_null() { raw } else { self.tray_normal };
                self.tray_warn = Some(icon);
                icon
            }
            quota::AlertSeverity::Critical => {
                if let Some(h) = self.tray_crit {
                    return h;
                }
                let (_, (sm_w, sm_h)) = system_icon_metrics_for_dpi(self.tray_dpi);
                let raw = load_res_icon(RES_ICON_CRIT, sm_w, sm_h);
                Self::push_owned_unique(&mut self.owned_tray, raw);
                let icon = if !raw.0.is_null() { raw } else { self.tray_normal };
                self.tray_crit = Some(icon);
                icon
            }
        }
    }

    fn apply_dashboard_icons_for_dpi(&mut self, hwnd: HWND, dpi: u32) {
        let dpi = dpi.max(96);
        if hwnd.0.is_null() || self.dash_dpi == dpi {
            return;
        }
        // `GaugeDashboardClass` already registered the exact `class_dpi` big/small HICONs;
        // avoid loading 2 duplicate HICONs on primary-DPI opens/reopens.
        if dpi == self.class_dpi {
            self.clear_dashboard_icons_for_hwnd(Some(hwnd));
            self.dash_dpi = dpi;
            return;
        }
        let ((big_w, big_h), (sm_w, sm_h)) = system_icon_metrics_for_dpi(dpi);
        let big = load_res_icon(RES_ICON_NORMAL, big_w, big_h);
        let sm = load_res_icon(RES_ICON_NORMAL, sm_w, sm_h);
        if big.0.is_null() && sm.0.is_null() {
            return;
        }
        let prev_big = self.dash_big.take();
        let prev_sm = self.dash_sm.take();
        unsafe {
            if !big.0.is_null() {
                let _ = SendMessageW(hwnd, WM_SETICON, WPARAM(ICON_BIG as usize), LPARAM(big.0 as isize));
                self.dash_big = Some(big);
            }
            if !sm.0.is_null() {
                let _ = SendMessageW(hwnd, WM_SETICON, WPARAM(ICON_SMALL as usize), LPARAM(sm.0 as isize));
                self.dash_sm = Some(sm);
            }
            if let Some(old) = prev_big {
                if !old.0.is_null() && Some(old) != prev_sm {
                    let _ = DestroyIcon(old);
                }
            }
            if let Some(old) = prev_sm {
                if !old.0.is_null() {
                    let _ = DestroyIcon(old);
                }
            }
        }
        self.dash_dpi = dpi;
    }

    fn clear_dashboard_icons_for_hwnd(&mut self, hwnd: Option<HWND>) {
        let prev_big = self.dash_big.take();
        let prev_sm = self.dash_sm.take();
        self.dash_dpi = 0;
        unsafe {
            // Reset WM_SETICON back to class icons strictly BEFORE destroying owned HICONs
            // so a still-alive hidden dashboard HWND never references a destroyed handle.
            if let Some(h) = hwnd {
                if !h.0.is_null() {
                    if prev_big.is_some() {
                        let _ = SendMessageW(h, WM_SETICON, WPARAM(ICON_BIG as usize), LPARAM(0));
                    }
                    if prev_sm.is_some() {
                        let _ = SendMessageW(h, WM_SETICON, WPARAM(ICON_SMALL as usize), LPARAM(0));
                    }
                }
            }
            if let Some(old) = prev_big {
                if !old.0.is_null() && Some(old) != prev_sm {
                    let _ = DestroyIcon(old);
                }
            }
            if let Some(old) = prev_sm {
                if !old.0.is_null() {
                    let _ = DestroyIcon(old);
                }
            }
        }
    }

    fn clear_dashboard_icons(&mut self) {
        self.clear_dashboard_icons_for_hwnd(None);
    }
}

impl Drop for AppIcons {
    fn drop(&mut self) {
        self.clear_dashboard_icons();
        for h in self.owned_tray.drain(..) {
            if !h.0.is_null() {
                unsafe {
                    let _ = DestroyIcon(h);
                }
            }
        }
    }
}

fn broadcast_meta_sync(exclude: HWND) {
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

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let mut cut: String = s.chars().take(max_chars.saturating_sub(1)).collect();
        cut.push('…');
        cut
    }
}

fn build_quick_session_menu_items(snapshot: &ScanSnapshot) -> Vec<QuickSessionMenuItem> {
    let now = Local::now();
    let show_multi = snapshot.has_non_antigravity();
    // O(N) direct filter: avoids O(N^2) parent lookups inside `classify_resume_capability` for subagents.
    let mut cands: Vec<(bool, Option<chrono::DateTime<Local>>, &stats::SessionInfo)> = snapshot
        .sessions
        .iter()
        .filter(|s| {
            !s.is_archived
                && !s.is_subagent
                && launcher::is_cli_resumable_source(s.source)
                && launcher::validate_conversation_id(&s.conversation_id)
        })
        .map(|s| {
            let pinned = snapshot
                .session_meta
                .get(&s.conversation_id)
                .is_some_and(|m| m.pinned);
            (pinned, s.last_time, s)
        })
        .collect();
    cands.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));

    cands
        .into_iter()
        .take(5)
        .map(|(pinned, last_t, s)| {
            let star = if pinned { "★ " } else { "" };
            let src_prefix = dashboard::format_source_tag(s.source, show_multi)
                .map(|t| format!("[{t}] "))
                .unwrap_or_default();
            let title = truncate_chars(s.title.trim(), 24);
            let ws = s.workspace_short();
            let rel = fmt_relative_time_cn(last_t, now);
            let label = if ws.is_empty() {
                format!("{star}{src_prefix}{title} ({rel})")
            } else {
                format!("{star}{src_prefix}{title} · {} ({rel})", truncate_chars(&ws, 14))
            };
            QuickSessionMenuItem {
                conversation_id: s.conversation_id.clone(),
                label,
            }
        })
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TrayAlertSig {
    tray_hover_mode: bool,
    notifications_enabled: bool,
    tray_dpi: u32,
    today_date: NaiveDate,
    today_tokens: u64,
    today_calls: u64,
    today_usd_bits: u64,
    week_usd_bits: u64,
    budget_daily_bits: u64,
    budget_weekly_bits: u64,
    budget_warn_bits: u64,
    budget_crit_bits: u64,
    quota_warn_bits: u64,
    quota_crit_bits: u64,
    statusline_sig: Option<(i64, i64, usize, u64)>,
}

struct AppState {
    /// Direct2D/DirectWrite factories & fonts: strictly `None` in the resident pill process
    /// (zero WARP/DWrite footprint), populated ONLY in `--dashboard-only` processes.
    factories: Option<D2DFactories>,
    fonts: Option<Fonts>,
    icons: AppIcons,
    scanner: IncrementalScanner,
    snapshot: ScanSnapshot,
    snapshot_gen: u64,
    telemetry: SystemTelemetry,
    forward_args: Vec<String>,
    last_dash_spawn: Option<Instant>,

    pill_hwnd: HWND,
    pill_renderer: PillRenderer,
    pill_dpi: f32,
    tray_hover_dpi: f32,
    pill_pos: (i32, i32),
    custom_pos: Option<(i32, i32)>,
    drag_down: bool,
    dragging: bool,
    drag_start_cursor: (i32, i32),
    drag_start_win: (i32, i32),
    pill_hovered: bool,
    pill_tracking: bool,
    pill_menu_open: bool,
    topmost_unyielding_blocker: Option<isize>,
    light_theme: bool,
    topmost: bool,
    human: bool,
    cost_mode: bool,
    group_subagents: bool,
    privacy_mode: bool,
    pill_visible: bool,
    tray_hover_mode: bool,
    tray_hover_shown: bool,
    tray_hover_icon_rect: Option<RECT>,
    tray_hover_leave_since: Option<Instant>,
    tray_hover_suppress_until: Option<Instant>,
    tray_pin_retries: u8,
    dock_anchor: DockAnchor,
    top_auto_hide: bool,
    top_peek_expanded: bool,
    top_peek_leave_since: Option<Instant>,
    fullscreen_hidden: bool,
    notifications_enabled: bool,
    hide_on_fullscreen: bool,
    fresh_only: bool,
    date_scope: DateScope,
    pill_items: u32,
    monitor_index: usize,
    terminal_preset: launcher::TerminalPreset,
    terminal_new_window: bool,
    terminal_keep_open: bool,
    terminal_wt_profile: String,
    last_total_tokens: u64,
    recent_activity_until: Option<Instant>,
    tray: Option<TrayIcon>,
    taskbar_created_msg: u32,
    fired_alerts: HashSet<String>,
    last_tray_tip: String,
    self_test_mode: bool,

    cursor_arrow: HCURSOR,
    cursor_hand: HCURSOR,
    cached_today_date: NaiveDate,
    cached_today_key: String,
    cached_alert_severity: quota::AlertSeverity,
    has_running_session: bool,
    next_midnight_check: Instant,
    last_running_expire_check: Instant,
    last_tray_alert_sig: Option<TrayAlertSig>,
    last_quota_minute: i64,
    fullscreen_probe: FullscreenProbe,
    last_topmost_check: Instant,
    tray_hover_last_rect_refresh: Instant,
    telemetry_timer_ms: u32,
    tokens_timer_ms: u32,
    session_locked: bool,
    display_off: bool,
    files_debounce_armed: bool,
    search_debounce_armed: bool,
    last_scan_at: Instant,
    dir_watcher: Option<DirWatcher>,
    wts_registered_hwnd: HWND,
    power_guard: Option<ConsoleDisplayPowerGuard>,

    dash_owner_hwnd: Option<HWND>,
    dash_hwnd: Option<HWND>,
    dash_view: Option<DashboardView>,
    pricing_edits: PricingEditControls,
    dash_visible: bool,
    dash_tracking: bool,
    dash_monitor_index: usize,
    dash_frame_dark: Option<bool>,
    dashboard_only: bool,
}

thread_local! {
    static APP: RefCell<Option<AppState>> = const { RefCell::new(None) };
}

fn with_app<R>(f: impl FnOnce(&mut AppState) -> R) -> Option<R> {
    APP.with(|cell| {
        let Ok(mut borrow) = cell.try_borrow_mut() else {
            return None;
        };
        borrow.as_mut().map(f)
    })
}

fn dashboard_rect_for_monitor(monitor_index: usize, pill_hwnd: HWND) -> (i32, i32, i32, i32) {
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

fn notify_pill_dash_state(open: bool) {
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

fn spawn_dashboard_process(initial_tab: DashInitialTab) -> bool {
    let params = with_app(|app| {
        if app
            .last_dash_spawn
            .is_some_and(|t| t.elapsed() < Duration::from_millis(350))
        {
            return None;
        }
        app.last_dash_spawn = Some(Instant::now());
        if !app.self_test_mode {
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

fn toggle_dashboard_safe() {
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

fn open_or_focus_dashboard_safe() {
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

fn create_dashboard_window_local(initial_tab: DashInitialTab) {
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

fn open_dashboard_to_tab_safe(initial_tab: DashInitialTab) {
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

fn hide_dashboard_safe() {
    destroy_dashboard_safe();
}

fn destroy_dashboard_safe() {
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

fn set_pill_topmost_safe(top: bool, persist: bool) {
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

fn ensure_pill_topmost_if_needed(force_raise: bool) {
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

impl AppState {
    fn to_prefs(&self) -> UserPrefs {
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

    fn persist_and_sync(&mut self, sender: HWND) {
        let p = self.to_prefs();
        self.cost_mode = p.cost_mode;
        self.group_subagents = p.group_subagents;
        self.privacy_mode = p.privacy_mode;
        self.fresh_only = p.fresh_only;
        self.date_scope = DateScope::from_u8(p.date_scope);
        self.pill_items = p.pill_items;
        save_user_prefs(&p);
        broadcast_prefs_sync(sender);
    }

    fn apply_synced_prefs(&mut self, p: UserPrefs) {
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

    fn should_pill_be_visible(&self) -> bool {
        if self.dashboard_only {
            return false;
        }
        if self.tray_hover_mode {
            self.tray_hover_shown
        } else {
            self.pill_visible && !self.fullscreen_hidden
        }
    }

    fn is_pill_effectively_topmost(&self) -> bool {
        self.topmost || (self.tray_hover_mode && self.tray_hover_shown)
    }

    fn timer_owner_hwnd(&self) -> HWND {
        if self.dashboard_only {
            self.dash_hwnd.unwrap_or_default()
        } else {
            self.pill_hwnd
        }
    }

    fn cancel_search_debounce(&mut self, hwnd: HWND) {
        if self.search_debounce_armed {
            self.search_debounce_armed = false;
            if !hwnd.0.is_null() {
                unsafe {
                    let _ = KillTimer(hwnd, TIMER_SEARCH_DEBOUNCE);
                }
            }
        }
    }

    fn flush_search_debounce(&mut self, hwnd: HWND) {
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

    fn take_pending_win11_frame(&mut self) -> Option<(bool, u32)> {
        let th = theme_for(self.light_theme);
        if self.dash_frame_dark == Some(th.is_dark) {
            None
        } else {
            self.dash_frame_dark = Some(th.is_dark);
            Some((th.is_dark, th.caption_colorref))
        }
    }

    #[inline]
    fn alert_level_u8(&self) -> u8 {
        match self.cached_alert_severity {
            quota::AlertSeverity::Normal => 0,
            quota::AlertSeverity::Warn => 1,
            quota::AlertSeverity::Critical => 2,
        }
    }

    fn scan_has_running_session(snapshot: &ScanSnapshot) -> bool {
        snapshot
            .sessions
            .iter()
            .any(|s| s.is_running_hint && !s.is_archived)
    }

    fn refresh_running_session_cache(&mut self) {
        self.has_running_session = Self::scan_has_running_session(&self.snapshot);
    }

    #[inline]
    fn has_active_running_session(&self) -> bool {
        self.has_running_session
    }

    #[allow(clippy::too_many_arguments)]
    fn compute_timer_intervals(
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

    fn compute_next_midnight_check(now_inst: Instant, now_local: chrono::DateTime<Local>) -> Instant {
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

    fn ensure_today_key(&mut self) -> bool {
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
    fn sync_timers(&mut self) {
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

    fn is_top_auto_hide_active(&self) -> bool {
        if self.dashboard_only || self.self_test_mode || self.tray_hover_mode || !self.top_auto_hide
        {
            return false;
        }
        let scale = (self.pill_dpi / 96.0).max(0.5);
        let sh = self.pill_renderer.shadow_px();
        let work = get_work_area(self.monitor_index);
        is_pill_top_docked(work, self.dock_anchor, self.custom_pos, sh, scale)
    }

    fn is_top_peek_collapsed(&self) -> bool {
        self.is_top_auto_hide_active()
            && !self.top_peek_expanded
            && !self.dragging
            && !self.pill_menu_open
    }

    fn expand_top_peek(&mut self) {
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

    fn collapse_top_peek(&mut self) {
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

    fn tick_top_auto_hide_guard(&mut self) {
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

    fn redraw_pill(&mut self) {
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

    fn show_tray_hover_flyout(&mut self, icon_rect: RECT) {
        if !self.tray_hover_mode || self.dashboard_only || self.pill_hwnd.0.is_null() {
            return;
        }
        let rect_changed = self.tray_hover_icon_rect != Some(icon_rect);
        if rect_changed || self.tray_hover_dpi <= 0.0 {
            self.tray_hover_dpi =
                dpi_for_point((icon_rect.left + icon_rect.right) / 2, (icon_rect.top + icon_rect.bottom) / 2);
        }
        self.tray_hover_icon_rect = Some(icon_rect);
        self.tray_hover_leave_since = None;
        self.tray_hover_last_rect_refresh = Instant::now();
        if !self.tray_hover_shown {
            self.tray_hover_shown = true;
            unsafe {
                let _ = KillTimer(self.pill_hwnd, TIMER_PILL_SURFACE_IDLE);
            }
            if self.telemetry_timer_ms == 0
                && (self.pill_items & (PILL_ITEM_CPU | PILL_ITEM_RAM)) != 0
            {
                self.telemetry.sample();
            }
            self.redraw_pill();
            unsafe {
                let _ = ShowWindow(self.pill_hwnd, SW_SHOWNOACTIVATE);
                apply_pill_topmost(self.pill_hwnd, true, true);
            }
            set_coalesced_timer(self.pill_hwnd, TIMER_TRAY_HOVER, 125, 25);
            self.sync_timers();
        } else if rect_changed {
            self.redraw_pill();
        }
    }

    fn hide_tray_hover_flyout(&mut self) {
        if !self.tray_hover_shown {
            return;
        }
        self.tray_hover_shown = false;
        self.tray_hover_leave_since = None;
        self.pill_hovered = false;
        if !self.pill_hwnd.0.is_null() {
            unsafe {
                let _ = KillTimer(self.pill_hwnd, TIMER_TRAY_HOVER);
                let _ = ShowWindow(self.pill_hwnd, SW_HIDE);
            }
            // Release the layered D2D surface + DIB after 20s idle in tray-hover mode.
            if !self.self_test_mode {
                set_coalesced_timer(self.pill_hwnd, TIMER_PILL_SURFACE_IDLE, 20_000, 2000);
            }
        }
        self.sync_timers();
    }

    fn tick_tray_hover_guard(&mut self) {
        if !self.tray_hover_mode || !self.tray_hover_shown || self.pill_hwnd.0.is_null() {
            if !self.pill_hwnd.0.is_null() {
                unsafe {
                    let _ = KillTimer(self.pill_hwnd, TIMER_TRAY_HOVER);
                }
            }
            return;
        }
        if self.pill_menu_open {
            self.tray_hover_leave_since = None;
            return;
        }
        let mut pt = POINT::default();
        unsafe {
            if GetCursorPos(&mut pt).is_err() {
                return;
            }
        }
        // Throttle Shell_NotifyIconGetRect Explorer RPC to at most 1 Hz while flyout is open.
        if self.tray_hover_last_rect_refresh.elapsed() >= Duration::from_secs(1) {
            if let Some(fresh_rect) = self.tray.as_ref().and_then(TrayIcon::get_rect) {
                if self.tray_hover_icon_rect != Some(fresh_rect) {
                    self.tray_hover_dpi = dpi_for_point(
                        (fresh_rect.left + fresh_rect.right) / 2,
                        (fresh_rect.top + fresh_rect.bottom) / 2,
                    );
                    self.tray_hover_icon_rect = Some(fresh_rect);
                }
            }
            self.tray_hover_last_rect_refresh = Instant::now();
        }
        let Some(icon_rect) = self.tray_hover_icon_rect else {
            self.hide_tray_hover_flyout();
            return;
        };
        let (pw, ph) = self.pill_renderer.size_px();
        let sh = self.pill_renderer.shadow_px();
        if is_cursor_in_tray_hover_zone((pt.x, pt.y), icon_rect, self.pill_pos, pw, ph, sh) {
            self.tray_hover_leave_since = None;
        } else {
            match self.tray_hover_leave_since {
                None => self.tray_hover_leave_since = Some(Instant::now()),
                Some(t0) if t0.elapsed() >= Duration::from_millis(220) => {
                    self.hide_tray_hover_flyout();
                }
                _ => {}
            }
        }
    }

    fn sync_tray_taskbar_pin(&mut self) {
        if self.self_test_mode || self.dashboard_only {
            self.tray_pin_retries = 0;
            return;
        }
        match set_self_tray_icon_taskbar_promoted(self.tray_hover_mode) {
            TrayPinResult::UpdatedNow => {
                self.tray_pin_retries = 0;
                let tip = self.build_tray_tooltip();
                if let Some(tray) = &mut self.tray {
                    tray.remove();
                    tray.add(&tip);
                }
                self.last_tray_tip = tip;
            }
            TrayPinResult::AlreadyMatched => {
                self.tray_pin_retries = 0;
            }
            TrayPinResult::NotFound => {
                self.tray_pin_retries = self.tray_pin_retries.saturating_sub(1);
            }
        }
    }

    /// Returns `true` if `redraw_pill()` was already performed during a hidden -> visible transition.
    fn apply_pill_visibility(&mut self) -> bool {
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

    fn check_fullscreen_guard(&mut self) {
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

    fn build_tray_tooltip(&self) -> String {
        Self::format_tray_tooltip(self.tray_hover_mode, &self.cached_today_key, &self.snapshot)
    }

    fn format_tray_tooltip(tray_hover_mode: bool, today_key: &str, snapshot: &ScanSnapshot) -> String {
        if tray_hover_mode {
            // Suppress Windows' native gray text tooltip so it never covers our hover capsule flyout.
            return String::new();
        }
        let tc = snapshot
            .agg
            .by_day
            .get(today_key)
            .copied()
            .unwrap_or_default();
        let mut tip = format!(
            "Gauge · 今日 {} ({})",
            stats::fmt_compact(tc.total_tokens()),
            pricing::fmt_cost_compact(&tc.cost, tc.calls),
        );
        let now_utc = Utc::now();
        let model_hint = snapshot.active_antigravity_model_hint();
        let picked = quota::select_primary_provider_bucket(
            &snapshot.quota_providers,
            snapshot.preferred_quota_provider(),
            model_hint,
            now_utc,
        )
        .map(|(_, b)| b)
        .or_else(|| {
            snapshot
                .statusline
                .as_ref()
                .and_then(|sl| sl.primary_bucket(model_hint))
        });
        if let Some(b) = picked {
            if let Some(rp) = b.effective_remaining_pct() {
                if b.is_projected() {
                    tip.push_str(&format!(" · {} ~{:.0}%", b.label, rp));
                } else {
                    tip.push_str(&format!(" · {} {:.0}%", b.label, rp));
                }
            }
        }
        tip
    }

    fn compute_alert_events(
        today_date: NaiveDate,
        today_key: &str,
        snapshot: &ScanSnapshot,
    ) -> (Vec<quota::AlertEvent>, quota::AlertSeverity) {
        let week_key = stats::iso_week_key(today_date);
        let today_usd = snapshot
            .agg
            .by_day
            .get(today_key)
            .map(|c| c.cost.total_usd())
            .unwrap_or(0.0);
        let week_usd = snapshot
            .agg
            .by_week
            .get(&week_key)
            .map(|c| c.cost.total_usd())
            .unwrap_or(0.0);
        let now_utc = Utc::now();
        let events = if !snapshot.quota_providers.is_empty() {
            quota::evaluate_alerts_for_providers(
                &snapshot.budget,
                today_key,
                today_usd,
                &week_key,
                week_usd,
                &snapshot.quota_providers,
                now_utc,
            )
        } else {
            quota::evaluate_alerts(
                &snapshot.budget,
                today_key,
                today_usd,
                &week_key,
                week_usd,
                snapshot.statusline.as_ref(),
                now_utc,
            )
        };
        let max_sev = events
            .iter()
            .map(|e| e.severity)
            .max()
            .unwrap_or(quota::AlertSeverity::Normal);
        (events, max_sev)
    }

    fn compute_tray_alert_sig(
        tray_hover_mode: bool,
        notifications_enabled: bool,
        tray_dpi: u32,
        today_date: NaiveDate,
        today_key: &str,
        snapshot: &ScanSnapshot,
    ) -> TrayAlertSig {
        let tc = snapshot
            .agg
            .by_day
            .get(today_key)
            .copied()
            .unwrap_or_default();
        let week_key = stats::iso_week_key(today_date);
        let week_usd = snapshot
            .agg
            .by_week
            .get(&week_key)
            .map(|c| c.cost.total_usd())
            .unwrap_or(0.0);
        let statusline_sig = if !snapshot.quota_providers.is_empty() {
            let mut h: u64 = 0xcbf2_9ce4_8422_2325;
            if let Some(hint) = snapshot.active_antigravity_model_hint() {
                for &byte in hint.as_bytes() {
                    h ^= byte as u64;
                    h = h.wrapping_mul(0x0100_0000_01b3);
                }
            }
            if let Some(pref) = snapshot.preferred_quota_provider() {
                h ^= pref as u64;
                h = h.wrapping_mul(0x0100_0000_01b3);
            }
            let mut latest_cap = 0i64;
            let mut total_buckets = 0usize;
            for ps in &snapshot.quota_providers {
                latest_cap = latest_cap.max(ps.captured_at_utc.timestamp());
                total_buckets += ps.buckets.len();
                h ^= ps.provider as u64;
                h = h.wrapping_mul(0x0100_0000_01b3);
                for b in &ps.buckets {
                    for &byte in b.label.as_bytes() {
                        h ^= byte as u64;
                        h = h.wrapping_mul(0x0100_0000_01b3);
                    }
                    let rem_bits = b
                        .effective_remaining_pct()
                        .map(|p| (p * 10.0).round() as u64)
                        .unwrap_or(u64::MAX);
                    h ^= rem_bits ^ u64::from(b.is_projected()) ^ (u64::from(b.disabled) << 1);
                    h = h.wrapping_mul(0x0100_0000_01b3);
                }
            }
            Some((latest_cap, Utc::now().timestamp() / 60, total_buckets, h))
        } else {
            snapshot.statusline.as_ref().map(|sl| {
                let mut h: u64 = 0xcbf2_9ce4_8422_2325;
                if let Some(hint) = snapshot.active_antigravity_model_hint() {
                    for &byte in hint.as_bytes() {
                        h ^= byte as u64;
                        h = h.wrapping_mul(0x0100_0000_01b3);
                    }
                }
                for b in &sl.buckets {
                    for &byte in b.label.as_bytes() {
                        h ^= byte as u64;
                        h = h.wrapping_mul(0x0100_0000_01b3);
                    }
                    let rem_bits = b
                        .effective_remaining_pct()
                        .map(|p| (p * 10.0).round() as u64)
                        .unwrap_or(u64::MAX);
                    h ^= rem_bits ^ u64::from(b.is_projected());
                    h = h.wrapping_mul(0x0100_0000_01b3);
                }
                (
                    sl.captured_at_utc.timestamp(),
                    Utc::now().timestamp() / 60,
                    sl.buckets.len(),
                    h,
                )
            })
        };
        let b = &snapshot.budget;
        TrayAlertSig {
            tray_hover_mode,
            notifications_enabled,
            tray_dpi,
            today_date,
            today_tokens: tc.total_tokens(),
            today_calls: tc.calls,
            today_usd_bits: tc.cost.total_usd().to_bits(),
            week_usd_bits: week_usd.to_bits(),
            budget_daily_bits: b.daily_usd.to_bits(),
            budget_weekly_bits: b.weekly_usd.to_bits(),
            budget_warn_bits: b.warn_pct.to_bits(),
            budget_crit_bits: b.critical_pct.to_bits(),
            quota_warn_bits: b.quota_warn_rem_pct.to_bits(),
            quota_crit_bits: b.quota_crit_rem_pct.to_bits(),
            statusline_sig,
        }
    }

    fn dispatch_alert_balloons(&mut self, events: Vec<quota::AlertEvent>) {
        if self.self_test_mode || !self.notifications_enabled {
            return;
        }
        for ev in events {
            if self.fired_alerts.insert(ev.dedup_key) {
                if let Some(tray) = &self.tray {
                    tray.show_balloon(
                        &ev.title,
                        &ev.message,
                        ev.severity == quota::AlertSeverity::Critical,
                        ev.severity == quota::AlertSeverity::Warn,
                    );
                }
            }
        }
    }

    fn sync_tray_and_alerts(&mut self) {
        self.ensure_today_key();
        let sig = Self::compute_tray_alert_sig(
            self.tray_hover_mode,
            self.notifications_enabled,
            self.icons.tray_dpi,
            self.cached_today_date,
            &self.cached_today_key,
            &self.snapshot,
        );
        if self.last_tray_alert_sig == Some(sig) {
            return;
        }
        self.last_tray_alert_sig = Some(sig);

        let (events, max_sev) =
            Self::compute_alert_events(self.cached_today_date, &self.cached_today_key, &self.snapshot);
        self.cached_alert_severity = max_sev;

        if self.self_test_mode {
            return;
        }
        let tip = self.build_tray_tooltip();
        if tip != self.last_tray_tip {
            if let Some(tray) = &self.tray {
                tray.update_tooltip(&tip);
            }
            self.last_tray_tip = tip;
        }

        // Always sync the 3-state tray icon BEFORE the notifications_enabled early-return so
        // muting balloon popups never freezes tray alert color feedback.
        let target_icon = self.icons.tray_for_severity(max_sev);
        if let Some(tray) = &mut self.tray {
            tray.update_icon(target_icon);
        }

        self.dispatch_alert_balloons(events);
    }

    fn invalidate_dashboard(&self) {
        if self.dash_visible {
            if let Some(hwnd) = self.dash_hwnd {
                unsafe {
                    let _ = InvalidateRect(hwnd, None, false);
                }
            }
        }
    }

    fn on_telemetry_tick(&mut self) -> bool {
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
            if self.scanner.expire_running_hints_only(&mut self.snapshot) {
                self.refresh_running_session_cache();
                self.snapshot_gen = self.snapshot_gen.wrapping_add(1);
                if let Some(view) = &mut self.dash_view {
                    view.mark_data_dirty();
                }
                self.invalidate_dashboard();
                need_pill_redraw = true;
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

    fn schedule_watcher_refresh(&mut self, hwnd: HWND) {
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

    fn apply_scan_delta(&mut self, delta: ScanDelta, force: bool, date_rolled: bool) {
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

    fn on_files_debounce_timer(&mut self, hwnd: HWND) {
        self.files_debounce_armed = false;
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
        let delta = self.scanner.scan_with_hints(&mut self.snapshot, &scan_hints);
        self.apply_scan_delta(delta, false, date_rolled);
    }

    fn refresh_tokens(&mut self, force: bool) {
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
        let delta = self.scanner.scan_if_changed(&mut self.snapshot);
        self.apply_scan_delta(delta, force, date_rolled);
    }

    fn lookup_session(&self, cid: &str) -> Option<stats::SessionInfo> {
        self.snapshot
            .sessions
            .iter()
            .find(|s| s.conversation_id == cid)
            .cloned()
    }

    fn notify_banner(&mut self, msg: impl Into<String>, is_err: bool) {
        let text = msg.into();
        if let Some(view) = &mut self.dash_view {
            view.set_banner_status(text, is_err);
        }
        self.invalidate_dashboard();
    }

    fn handle_toggle_pin(&mut self, sender: HWND, cid: &str) {
        match self.scanner.toggle_session_pin(cid) {
            Ok(now_pinned) => {
                self.refresh_tokens(true);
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

    fn handle_copy_resume_cmd(&mut self, hwnd: HWND, cid: &str) {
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

    fn handle_open_workspace(&mut self, hwnd: HWND, cid: &str) {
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

    fn handle_copy_full_session_id(&mut self, hwnd: HWND, cid: &str) {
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

    fn effective_terminal_config(&self) -> launcher::TerminalConfig {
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

    fn sync_terminal_prefs_to_file_if_exists(&self, active_profile: Option<&str>) {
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
    fn handle_resume_session(&mut self, hwnd: HWND, cid: &str, from_dashboard: bool) -> bool {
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

    fn load_pricing_row_into_editor(&mut self, idx: usize, focus_price: bool) {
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

    fn clear_pricing_editor_for_new(&mut self) {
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

    fn save_pricing_from_editor(&mut self) {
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
        match self.scanner.upsert_pricing_rule(&model, rate) {
            Ok(()) => {
                self.refresh_tokens(true);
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

    fn reset_pricing_from_editor(&mut self) {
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
        match self.scanner.remove_pricing_rule(&key) {
            Ok(true) => {
                let prev_sel = self
                    .dash_view
                    .as_ref()
                    .and_then(|v| v.pricing_selected_model.clone());
                self.refresh_tokens(true);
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

    fn load_budget_into_editor(&mut self) {
        let fields = DashboardView::format_budget_fields(&self.snapshot.budget);
        if let Some(dh) = self.dash_hwnd {
            let dpi = window_dpi_scale(dh) * 96.0;
            self.pricing_edits.ensure_created(dh, dpi, self.light_theme);
        }
        self.pricing_edits.editor_mode = 2;
        self.pricing_edits.set_budget_values(&fields);
    }

    fn save_budget_from_editor(&mut self) {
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
        match self.scanner.save_budget(cfg) {
            Ok(()) => {
                self.fired_alerts.clear();
                self.last_tray_alert_sig = None;
                self.refresh_tokens(true);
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

    fn clear_budget_from_editor(&mut self) {
        let cfg = quota::BudgetConfig::default();
        match self.scanner.save_budget(cfg) {
            Ok(()) => {
                self.fired_alerts.clear();
                self.last_tray_alert_sig = None;
                self.refresh_tokens(true);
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

    fn apply_custom_dates_from_editor(&mut self) {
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

    fn sync_inline_controls(&mut self, hwnd: HWND) {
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

fn handle_install_statusline_bridge_safe(hwnd: HWND) {
    let Some(settings_path) = quota::default_agy_cli_settings_path() else {
        with_app(|app| {
            if let Some(view) = &mut app.dash_view {
                view.set_pricing_status("无法定位 ~/.gemini/antigravity-cli/settings.json", true);
                view.set_banner_status("无法定位 Antigravity CLI 配置目录", true);
            }
            app.invalidate_dashboard();
        });
        return;
    };
    let exe_path = quota::resolve_agy_statusline_exe_path();
    let cur_status = quota::inspect_cli_statusline_at(&settings_path, &exe_path);

    let (title, body, icon_flag, force_replace) = match &cur_status {
        quota::CliStatuslineStatus::CliDirMissing => {
            with_app(|app| {
                if let Some(view) = &mut app.dash_view {
                    view.refresh_statusline_bridge_state();
                    view.set_pricing_status("未检测到 ~/.gemini/antigravity-cli 目录，请先运行一次 agy CLI", true);
                    view.set_banner_status("未检测到 Antigravity CLI 配置目录", true);
                }
                app.invalidate_dashboard();
            });
            return;
        }
        quota::CliStatuslineStatus::ParseError(err) => {
            with_app(|app| {
                if let Some(view) = &mut app.dash_view {
                    view.refresh_statusline_bridge_state();
                    view.set_pricing_status(format!("settings.json 解析失败，已中止：{err}"), true);
                    view.set_banner_status("settings.json 格式异常，为安全已中止写入", true);
                }
                app.invalidate_dashboard();
            });
            return;
        }
        quota::CliStatuslineStatus::ThirdParty { command } => (
            "检测到已有其他 /statusline 配置",
            format!(
                "当前 settings.json 已配置其他 statusLine 命令：\n{command}\n\n\
                 Gauge 默认不覆盖第三方状态栏。若继续替换，写入前会先自动备份原文件为 settings.json.gauge.bak。\n\n\
                 确认替换为 Gauge ({}) 吗？",
                exe_path.display()
            ),
            MB_ICONWARNING,
            true,
        ),
        quota::CliStatuslineStatus::ManagedOtherPath { command } => (
            "更新 Antigravity CLI /statusline 配置",
            format!(
                "检测到 settings.json 中的 agy-statusline 路径或格式需要更新：\n{command}\n\n\
                 将更新为当前无引号兼容格式：\n{}\n\n\
                 写入前自动备份原文件为 settings.json.gauge.bak，保留其他全部设置。确认更新吗？",
                quota::format_statusline_command_value(&exe_path)
            ),
            MB_ICONQUESTION,
            false,
        ),
        _ => (
            "一键接入 Antigravity CLI /statusline",
            format!(
                "将在 {} 中写入 statusLine 项，指向本机：\n{}\n\n\
                 • 写入前自动备份原文件为 settings.json.gauge.bak\n\
                 • 完整保留其他所有字段，绝不触碰账号凭证或数据库\n\
                 • 之后在面板切换底栏风格不再修改该文件\n\n\
                 确认一键接入吗？",
                settings_path.display(),
                exe_path.display()
            ),
            MB_ICONQUESTION,
            false,
        ),
    };

    let title_w = to_wide_null(title);
    let body_w = to_wide_null(&body);
    let confirmed = unsafe {
        MessageBoxW(
            hwnd,
            wide_pcwstr(&body_w),
            wide_pcwstr(&title_w),
            MB_YESNO | icon_flag,
        ) == IDYES
    };
    if !confirmed {
        return;
    }

    let res = quota::install_cli_statusline_at(&settings_path, &exe_path, force_replace);
    with_app(|app| {
        if let Some(view) = &mut app.dash_view {
            view.refresh_statusline_bridge_state();
            match res {
                Ok(out) if out.already_current => {
                    view.set_pricing_status("当前已接入本机 agy-statusline.exe，无需重复写入", false);
                    view.set_banner_status("当前已接入 Gauge /statusline", false);
                }
                Ok(out) => {
                    let msg = if out.backup_path.is_some() {
                        "已接入 /statusline（原文件已备份为 settings.json.gauge.bak），在 agy 对话刷新后即同步配额"
                    } else {
                        "已接入 /statusline，在 agy CLI 对话刷新后自动同步官方配额"
                    };
                    view.set_pricing_status(msg, false);
                    view.set_banner_status(msg, false);
                }
                Err(err) => {
                    view.set_pricing_status(format!("接入失败：{err}"), true);
                    view.set_banner_status(format!("接入失败：{err}"), true);
                }
            }
        }
        app.invalidate_dashboard();
    });
}

fn handle_uninstall_statusline_bridge_safe(hwnd: HWND) {
    let Some(settings_path) = quota::default_agy_cli_settings_path() else {
        return;
    };
    let title_w = to_wide_null("取消 Gauge /statusline 接入");
    let body = format!(
        "将从 {} 中移除 Gauge 接入的 statusLine 项（先备份为 settings.json.gauge.bak），其他配置保持不变。\n\n确认取消接入吗？",
        settings_path.display()
    );
    let body_w = to_wide_null(&body);
    let confirmed = unsafe {
        MessageBoxW(
            hwnd,
            wide_pcwstr(&body_w),
            wide_pcwstr(&title_w),
            MB_YESNO | MB_ICONQUESTION,
        ) == IDYES
    };
    if !confirmed {
        return;
    }
    let res = quota::uninstall_cli_statusline_at(&settings_path);
    with_app(|app| {
        if let Some(view) = &mut app.dash_view {
            view.refresh_statusline_bridge_state();
            match res {
                Ok(true) => {
                    let msg = "已取消 Gauge /statusline 接入（原文件已备份为 settings.json.gauge.bak）";
                    view.set_pricing_status(msg, false);
                    view.set_banner_status(msg, false);
                }
                Ok(false) => {
                    view.set_pricing_status("未发现 Gauge /statusline 配置", false);
                }
                Err(err) => {
                    view.set_pricing_status(format!("取消接入失败：{err}"), true);
                    view.set_banner_status(format!("取消接入失败：{err}"), true);
                }
            }
        }
        app.invalidate_dashboard();
    });
}

fn show_export_menu_safe(hwnd: HWND) {
    let pt = with_app(|app| {
        if let Some(r) = app.dash_view.as_ref().and_then(|v| v.export_btn_rect) {
            let scale = window_dpi_scale(hwnd);
            let mut p = POINT {
                x: (r.left * scale).round() as i32,
                y: ((r.bottom + 4.0) * scale).round() as i32,
            };
            unsafe {
                let _ = ClientToScreen(hwnd, &mut p);
            }
            return p;
        }
        let mut p = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut p);
        }
        p
    })
    .unwrap_or_default();

    let chosen = unsafe {
        let Ok(hmenu) = CreatePopupMenu() else {
            return;
        };
        let add_item = |id: u32, label: &str| {
            let w = to_wide_null(label);
            let _ = AppendMenuW(hmenu, MF_STRING, id as usize, wide_pcwstr(&w));
        };
        add_item(CMD_EXPORT_JSON, "导出当前统计快照 (JSON)...");
        add_item(CMD_EXPORT_SESSIONS_CSV, "导出当前会话列表 (CSV)...");
        add_item(CMD_EXPORT_CALLS_CSV, "导出当前调用记录 (CSV)...");
        add_item(CMD_EXPORT_DAILY_CSV, "导出每日汇总表 (CSV)...");
        let _ = AppendMenuW(hmenu, MF_SEPARATOR, 0, PCWSTR::null());
        add_item(CMD_EXPORT_STATUSLINE_CMD, "复制 /statusline 快捷指令");
        add_item(CMD_EXPORT_STATUSLINE_CFG, "复制 /statusline 配置片段 (JSON)");

        let _ = SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenu(
            hmenu,
            TPM_LEFTALIGN | TPM_TOPALIGN | TPM_RETURNCMD,
            pt.x,
            pt.y,
            0,
            hwnd,
            None,
        )
        .0 as u32;
        let _ = DestroyMenu(hmenu);
        if cmd == 0 { None } else { Some(cmd) }
    };

    let Some(export_cmd) = chosen.and_then(ExportCommand::from_cmd_id) else {
        return;
    };

    match export_cmd {
        ExportCommand::CopyStatuslineCommand => {
            let tui_cmd = DashboardView::format_statusline_tui_command();
            if copy_text_to_clipboard(hwnd, &tui_cmd) {
                with_app(|app| {
                    if let Some(view) = &mut app.dash_view {
                        view.set_banner_status(
                            "已复制 /statusline 快捷指令（在 agy 终端内直接粘贴回车即可接入）",
                            false,
                        );
                    }
                    app.invalidate_dashboard();
                });
            }
            return;
        }
        ExportCommand::CopyStatuslineConfig => {
            let snippet = DashboardView::format_statusline_config_snippet();
            if copy_text_to_clipboard(hwnd, &snippet) {
                with_app(|app| {
                    if let Some(view) = &mut app.dash_view {
                        view.set_banner_status(
                            "已复制 /statusline 配置 JSON（粘入 ~/.gemini/antigravity-cli/settings.json）",
                            false,
                        );
                    }
                    app.invalidate_dashboard();
                });
            }
            return;
        }
        ExportCommand::SnapshotJson
        | ExportCommand::SessionsCsv
        | ExportCommand::DailyCsv
        | ExportCommand::CallsCsv => {}
    }

    let today_str = Local::now().date_naive().format("%Y%m%d").to_string();
    let Some(spec) = export_cmd.save_file_spec(&today_str) else {
        return;
    };

    let Some(path) = prompt_save_file(
        hwnd,
        &spec.default_name,
        spec.filter_label,
        spec.filter_pattern,
        spec.ext,
    ) else {
        return;
    };

    let content = with_app(|app| {
        let view = app.dash_view.as_ref()?;
        match export_cmd {
            ExportCommand::SnapshotJson => Some(view.export_snapshot_json(&app.snapshot)),
            ExportCommand::SessionsCsv => Some(view.export_sessions_csv(Some(&app.snapshot))),
            ExportCommand::DailyCsv => Some(view.export_daily_csv(&app.snapshot)),
            ExportCommand::CallsCsv => Some(view.export_calls_csv(Some(&app.snapshot))),
            ExportCommand::CopyStatuslineConfig | ExportCommand::CopyStatuslineCommand => None,
        }
    })
    .flatten();

    let Some(body) = content else {
        return;
    };

    let write_res = std::fs::write(&path, body.as_bytes());
    with_app(|app| {
        if let Some(view) = &mut app.dash_view {
            match write_res {
                Ok(()) => {
                    let fname = path
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("导出文件");
                    let priv_note = if view.privacy_mode { "（已脱敏）" } else { "" };
                    view.set_banner_status(format!("已导出至 {fname}{priv_note}"), false);
                }
                Err(e) => {
                    view.set_banner_status(format!("导出失败：{e}"), true);
                }
            }
        }
        app.invalidate_dashboard();
    });
}

fn show_session_context_menu_safe(hwnd: HWND, cid: String, anchor: Option<POINT>) {
    let info = with_app(|app| {
        let s = app.lookup_session(&cid)?;
        let cap = launcher::classify_resume_capability(&s, &app.snapshot.sessions);
        let has_ws = launcher::normalize_workspace_path_str(&s.workspace).is_some();
        let is_pinned = app
            .snapshot
            .session_meta
            .get(&cid)
            .is_some_and(|m| m.pinned);
        let sub_cnt = app
            .dash_view
            .as_ref()
            .map(|v| v.count_subagents_of(&cid, Some(&app.snapshot)).0)
            .unwrap_or(0);
        let title = s.title.clone();
        let source = s.source;
        let show_multi = app.snapshot.has_non_antigravity();
        let resumable_parent_id = if s.is_subagent {
            launcher::find_resumable_parent(&s, &app.snapshot.sessions)
                .map(|p| p.conversation_id.clone())
        } else {
            None
        };
        let parent_id = resumable_parent_id.clone().or_else(|| match &cap {
            launcher::ResumeCapability::Subagent { parent_id, .. } => parent_id.clone(),
            _ => None,
        });
        Some((
            cap,
            has_ws,
            is_pinned,
            sub_cnt,
            title,
            source,
            show_multi,
            resumable_parent_id,
            parent_id,
        ))
    })
    .flatten();

    let Some((
        cap,
        has_ws,
        is_pinned,
        sub_cnt,
        title,
        source,
        show_multi,
        resumable_parent_id,
        parent_id,
    )) = info
    else {
        return;
    };

    let pt = anchor.unwrap_or_else(|| {
        let mut p = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut p);
        }
        p
    });

    // Run TrackPopupMenu completely OUTSIDE `with_app` to avoid re-entrant `APP` RefCell panics.
    let chosen = unsafe {
        let Ok(hmenu) = CreatePopupMenu() else {
            return;
        };
        let add_item = |id: u32, label: &str, enabled: bool| {
            let w = to_wide_null(label);
            let flags = MF_STRING | if enabled { Default::default() } else { MF_GRAYED };
            let _ = AppendMenuW(hmenu, flags, id as usize, wide_pcwstr(&w));
        };

        let blocked_msg = cap
            .disabled_reason_cn()
            .or_else(|| cap.blocked_reason().map(launcher::BlockedReason::message_cn))
            .unwrap_or("不支持终端恢复");
        let cli_bin = launcher::cli_binary_name_for_source(source);

        match &cap {
            launcher::ResumeCapability::CliDirect => {
                let lbl = match (show_multi, cli_bin) {
                    (true, Some(bin)) => format!("在终端继续会话 ({bin})\tEnter"),
                    _ => "在终端继续会话\tEnter".to_string(),
                };
                add_item(CMD_SESS_RESUME, &lbl, true);
            }
            launcher::ResumeCapability::Subagent { .. } if resumable_parent_id.is_some() => {
                let lbl = match (show_multi, cli_bin) {
                    (true, Some(bin)) => format!("在终端继续所属父会话 ({bin})"),
                    _ => "在终端继续所属父会话".to_string(),
                };
                add_item(CMD_SESS_RESUME_PARENT, &lbl, true);
                add_item(CMD_SESS_INSPECT_PARENT, "定位所属父会话", true);
            }
            launcher::ResumeCapability::Subagent {
                parent_id: Some(_), ..
            } => {
                add_item(CMD_SESS_INSPECT_PARENT, "定位所属父会话", true);
                add_item(0, blocked_msg, false);
            }
            _ => {
                add_item(0, blocked_msg, false);
            }
        }
        let copy_cmd_lbl = match (show_multi, cli_bin) {
            (true, Some(bin)) if cap.is_direct_resumable() => {
                format!("复制 {bin} 恢复命令\tCtrl+Shift+C")
            }
            _ => "复制恢复命令\tCtrl+Shift+C".to_string(),
        };
        add_item(CMD_SESS_COPY_CMD, &copy_cmd_lbl, cap.is_direct_resumable());
        add_item(CMD_SESS_OPEN_WS, "打开工作区目录\tO", has_ws);
        let _ = AppendMenuW(hmenu, MF_SEPARATOR, 0, PCWSTR::null());
        add_item(
            CMD_SESS_TOGGLE_PIN,
            if is_pinned { "取消置顶\tS" } else { "置顶会话\tS" },
            true,
        );
        if sub_cnt > 0 {
            add_item(CMD_SESS_SHOW_SUBS, &format!("查看 {} 个子会话", sub_cnt), true);
        }
        let _ = AppendMenuW(hmenu, MF_SEPARATOR, 0, PCWSTR::null());
        add_item(CMD_SESS_SHOW_CALLS, "查看调用记录", true);
        add_item(CMD_SESS_COPY_DETAIL, "复制会话明细", true);
        add_item(CMD_SESS_COPY_ID, "复制完整会话 ID", true);

        let _ = SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenu(
            hmenu,
            TPM_LEFTALIGN | TPM_TOPALIGN | TPM_RETURNCMD,
            pt.x,
            pt.y,
            0,
            hwnd,
            None,
        )
        .0 as u32;
        let _ = DestroyMenu(hmenu);
        if cmd == 0 { None } else { Some(cmd) }
    };

    let Some(cmd) = chosen else {
        return;
    };

    let mut auto_hide = false;
    with_app(|app| match cmd {
        CMD_SESS_RESUME => {
            auto_hide = app.handle_resume_session(hwnd, &cid, true);
        }
        CMD_SESS_RESUME_PARENT => {
            if let Some(pid) = resumable_parent_id.as_deref() {
                auto_hide = app.handle_resume_session(hwnd, pid, true);
            }
        }
        CMD_SESS_INSPECT_PARENT => {
            if let Some(pid) = parent_id {
                if let Some(view) = &mut app.dash_view {
                    let _ = view.apply_action(
                        hwnd,
                        ClickAction::InspectSession(pid),
                        Some(&app.snapshot),
                        &mut app.human,
                        &mut app.light_theme,
                    );
                }
                app.invalidate_dashboard();
            }
        }
        CMD_SESS_COPY_CMD => {
            app.handle_copy_resume_cmd(hwnd, &cid);
        }
        CMD_SESS_OPEN_WS => {
            app.handle_open_workspace(hwnd, &cid);
        }
        CMD_SESS_TOGGLE_PIN => {
            app.handle_toggle_pin(hwnd, &cid);
        }
        CMD_SESS_SHOW_SUBS => {
            if let Some(view) = &mut app.dash_view {
                let _ = view.apply_action(
                    hwnd,
                    ClickAction::FilterSessions(dashboard::SessionFilter::Parent(cid.clone(), title)),
                    Some(&app.snapshot),
                    &mut app.human,
                    &mut app.light_theme,
                );
            }
            app.invalidate_dashboard();
        }
        CMD_SESS_SHOW_CALLS => {
            if let Some(view) = &mut app.dash_view {
                let _ = view.apply_action(
                    hwnd,
                    ClickAction::ShowSessionCalls(cid.clone()),
                    Some(&app.snapshot),
                    &mut app.human,
                    &mut app.light_theme,
                );
            }
            app.invalidate_dashboard();
        }
        CMD_SESS_COPY_DETAIL => {
            if let Some(view) = &mut app.dash_view {
                view.selected_session = Some(cid.clone());
                let _ = view.apply_action(
                    hwnd,
                    ClickAction::CopySessionDetail,
                    Some(&app.snapshot),
                    &mut app.human,
                    &mut app.light_theme,
                );
                view.set_banner_status("已复制会话明细到剪贴板", false);
            }
            app.invalidate_dashboard();
        }
        CMD_SESS_COPY_ID => {
            app.handle_copy_full_session_id(hwnd, &cid);
        }
        _ => {}
    });
    if auto_hide {
        hide_dashboard_safe();
    }
}

fn handle_pill_or_tray_context_menu(hwnd: HWND) {
    let state = with_app(|app| {
        app.pill_menu_open = true;
        let quick_sessions = if app.privacy_mode {
            Vec::new()
        } else {
            build_quick_session_menu_items(&app.snapshot)
        };
        let eff_term = app.effective_terminal_config();
        (
            app.light_theme,
            app.topmost,
            app.human,
            app.privacy_mode,
            app.pill_visible,
            app.tray_hover_mode,
            app.dock_anchor,
            app.custom_pos.is_some(),
            app.top_auto_hide,
            app.notifications_enabled,
            app.hide_on_fullscreen,
            app.monitor_index,
            app.dash_visible,
            app.pill_items,
            quick_sessions,
            eff_term,
        )
    });
    if let Some((
        light,
        topmost,
        human,
        privacy_mode,
        pill_visible,
        tray_hover_mode,
        dock_anchor,
        has_custom_pos,
        top_auto_hide,
        notifications_enabled,
        hide_on_fullscreen,
        mon,
        local_vis,
        items,
        quick_sessions,
        eff_term,
    )) = state
    {
        let autostart = is_autostart_enabled();
        let term_avail = launcher::probe_terminal_availability();
        let wt_profiles = if term_avail.wt {
            launcher::discover_wt_profiles_with_override(eff_term.wt_settings_path.as_deref())
        } else {
            Vec::new()
        };
        let dash_open = local_vis
            || unsafe {
                FindWindowW(w!("GaugeDashboardClass"), None)
                    .map(|h| !h.0.is_null() && IsWindowVisible(h).as_bool())
                    .unwrap_or(false)
            };
        let chosen = show_context_menu(
            hwnd,
            dash_open,
            pill_visible,
            tray_hover_mode,
            dock_anchor,
            has_custom_pos,
            top_auto_hide,
            light,
            topmost,
            human,
            privacy_mode,
            notifications_enabled,
            hide_on_fullscreen,
            autostart,
            mon,
            items,
            &quick_sessions,
            &eff_term,
            &term_avail,
            &wt_profiles,
        );
        with_app(|app| app.pill_menu_open = false);
        let mut handled_topmost = false;
        if let Some(cmd) = chosen {
            match cmd {
                CMD_OPEN_DETAIL => toggle_dashboard_safe(),
                CMD_OPEN_BUDGET_BRIDGE => open_dashboard_to_tab_safe(DashInitialTab::Budget),
                CMD_OPEN_SESSIONS_TAB => open_dashboard_to_tab_safe(DashInitialTab::Sessions),
                c if (CMD_QUICK_RESUME_BASE..CMD_QUICK_RESUME_BASE + CMD_QUICK_RESUME_COUNT)
                    .contains(&c) =>
                {
                    let idx = (c - CMD_QUICK_RESUME_BASE) as usize;
                    if let Some(item) = quick_sessions.get(idx) {
                        with_app(|app| {
                            let _ = app.handle_resume_session(hwnd, &item.conversation_id, false);
                        });
                    }
                }
                c if (CMD_TERMINAL_NAMED_PROFILE_BASE
                    ..CMD_TERMINAL_NAMED_PROFILE_BASE + MAX_TERMINAL_MENU_PROFILES as u32)
                    .contains(&c) =>
                {
                    let idx = (c - CMD_TERMINAL_NAMED_PROFILE_BASE) as usize;
                    if let Some(prof) = eff_term.profiles.get(idx) {
                        if let Some(path) = launcher::default_terminal_config_path() {
                            if let Err(err) =
                                launcher::set_active_profile_in_terminal_json(&path, Some(&prof.name))
                            {
                                with_app(|app| {
                                    if app.notifications_enabled {
                                        if let Some(tray) = &app.tray {
                                            tray.show_balloon("Gauge", &err, false, true);
                                        }
                                    }
                                });
                            }
                        }
                    }
                }
                c if (CMD_TERMINAL_PRESET_BASE
                    ..CMD_TERMINAL_PRESET_BASE + CMD_TERMINAL_PRESET_COUNT)
                    .contains(&c) =>
                {
                    let idx = (c - CMD_TERMINAL_PRESET_BASE) as usize;
                    if let Some(&preset) = launcher::TerminalPreset::ALL.get(idx) {
                        with_app(|app| {
                            app.terminal_preset = preset;
                            app.terminal_wt_profile = eff_term.wt_profile.clone().unwrap_or_default();
                            app.terminal_new_window = eff_term.wt_new_window;
                            app.terminal_keep_open = eff_term.keep_shell_open;
                            app.sync_terminal_prefs_to_file_if_exists(None);
                            app.persist_and_sync(hwnd);
                        });
                    }
                }
                CMD_TERMINAL_WT_PROFILE_AUTO => {
                    with_app(|app| {
                        app.terminal_preset = eff_term.preset;
                        app.terminal_wt_profile.clear();
                        app.terminal_new_window = eff_term.wt_new_window;
                        app.terminal_keep_open = eff_term.keep_shell_open;
                        app.sync_terminal_prefs_to_file_if_exists(None);
                        app.persist_and_sync(hwnd);
                    });
                }
                c if (CMD_TERMINAL_WT_PROFILE_BASE
                    ..CMD_TERMINAL_WT_PROFILE_BASE + MAX_TERMINAL_MENU_PROFILES as u32)
                    .contains(&c) =>
                {
                    let idx = (c - CMD_TERMINAL_WT_PROFILE_BASE) as usize;
                    if let Some(wp) = wt_profiles.get(idx) {
                        with_app(|app| {
                            let next_preset = if matches!(
                                eff_term.preset,
                                launcher::TerminalPreset::WtPwsh | launcher::TerminalPreset::WtDirect
                            ) {
                                eff_term.preset
                            } else {
                                launcher::TerminalPreset::WtPwsh
                            };
                            app.terminal_preset = next_preset;
                            app.terminal_wt_profile = wp.name.clone();
                            app.terminal_new_window = eff_term.wt_new_window;
                            app.terminal_keep_open = eff_term.keep_shell_open;
                            app.sync_terminal_prefs_to_file_if_exists(None);
                            app.persist_and_sync(hwnd);
                        });
                    }
                }
                CMD_TERMINAL_TOGGLE_NEW_WIN => {
                    with_app(|app| {
                        app.terminal_preset = eff_term.preset;
                        app.terminal_wt_profile = eff_term.wt_profile.clone().unwrap_or_default();
                        app.terminal_new_window = !eff_term.wt_new_window;
                        app.terminal_keep_open = eff_term.keep_shell_open;
                        app.sync_terminal_prefs_to_file_if_exists(eff_term.active_profile.as_deref());
                        app.persist_and_sync(hwnd);
                    });
                }
                CMD_TERMINAL_TOGGLE_KEEP_OPEN => {
                    with_app(|app| {
                        app.terminal_preset = eff_term.preset;
                        app.terminal_wt_profile = eff_term.wt_profile.clone().unwrap_or_default();
                        app.terminal_new_window = eff_term.wt_new_window;
                        app.terminal_keep_open = !eff_term.keep_shell_open;
                        app.sync_terminal_prefs_to_file_if_exists(eff_term.active_profile.as_deref());
                        app.persist_and_sync(hwnd);
                    });
                }
                CMD_TERMINAL_OPEN_CONFIG => {
                    let exe_dir = std::env::current_exe()
                        .ok()
                        .and_then(|p| p.parent().map(std::path::Path::to_path_buf));
                    let res = match exe_dir {
                        Some(dir) => launcher::ensure_default_terminal_json(&dir, &eff_term)
                            .and_then(|path| launcher::open_file_in_shell(hwnd, &path)),
                        None => Err("无法定位程序目录，无法生成 terminal.json".to_string()),
                    };
                    if let Err(err) = res {
                        with_app(|app| {
                            if app.notifications_enabled {
                                if let Some(tray) = &app.tray {
                                    tray.show_balloon("Gauge", &err, false, true);
                                }
                            }
                        });
                    }
                }
                CMD_TOGGLE_TRAY_HOVER => {
                    let restored_top = with_app(|app| {
                        app.tray_hover_mode = !app.tray_hover_mode;
                        app.hide_tray_hover_flyout();
                        if !app.tray_hover_mode {
                            app.pill_visible = true;
                            app.fullscreen_hidden = false;
                            app.pill_renderer.invalidate_position();
                        }
                        app.tray_pin_retries = 6;
                        app.sync_tray_taskbar_pin();
                        app.apply_pill_visibility();
                        app.sync_tray_and_alerts();
                        app.persist_and_sync(hwnd);
                        (!app.tray_hover_mode, app.topmost)
                    });
                    if let Some((true, top)) = restored_top {
                        set_pill_topmost_safe(top, false);
                    }
                    handled_topmost = true;
                }
                CMD_TOGGLE_PILL_VISIBLE => {
                    let restored_top = with_app(|app| {
                        if app.tray_hover_mode {
                            app.tray_hover_mode = false;
                            app.hide_tray_hover_flyout();
                            app.pill_visible = true;
                            app.fullscreen_hidden = false;
                            app.pill_renderer.invalidate_position();
                            app.tray_pin_retries = 6;
                            app.sync_tray_taskbar_pin();
                        } else {
                            app.pill_visible = !app.pill_visible;
                            if app.pill_visible {
                                app.fullscreen_hidden = false;
                            }
                        }
                        app.apply_pill_visibility();
                        app.sync_tray_and_alerts();
                        app.persist_and_sync(hwnd);
                        (app.pill_visible, app.topmost)
                    });
                    if let Some((true, top)) = restored_top {
                        set_pill_topmost_safe(top, false);
                    }
                    handled_topmost = true;
                }
                CMD_REFRESH => {
                    with_app(|app| app.refresh_tokens(true));
                }
                CMD_TOGGLE_LIGHT => {
                    let dh = with_app(|app| {
                        app.light_theme = !app.light_theme;
                        app.redraw_pill();
                        app.persist_and_sync(hwnd);
                        app.invalidate_dashboard();
                        app.dash_hwnd.and_then(|h| app.take_pending_win11_frame().map(|f| (h, f)))
                    })
                    .flatten();
                    if let Some((dh, (is_dark, caption_colorref))) = dh {
                        apply_win11_frame(dh, is_dark, caption_colorref);
                    }
                }
                CMD_TOGGLE_TOPMOST => {
                    set_pill_topmost_safe(!topmost, true);
                    handled_topmost = true;
                }
                CMD_TOGGLE_HIDE_FULLSCREEN => {
                    with_app(|app| {
                        app.hide_on_fullscreen = !app.hide_on_fullscreen;
                        app.fullscreen_probe.invalidate();
                        if !app.hide_on_fullscreen && app.fullscreen_hidden {
                            app.fullscreen_hidden = false;
                            app.apply_pill_visibility();
                        }
                        app.sync_timers();
                        app.persist_and_sync(hwnd);
                    });
                }
                CMD_TOGGLE_NOTIFICATIONS => {
                    with_app(|app| {
                        app.notifications_enabled = !app.notifications_enabled;
                        app.persist_and_sync(hwnd);
                    });
                }
                CMD_TOGGLE_AUTOSTART => {
                    let _ = set_autostart_enabled(!autostart);
                }
                CMD_TOGGLE_HUMAN => {
                    with_app(|app| {
                        app.human = !app.human;
                        app.redraw_pill();
                        app.persist_and_sync(hwnd);
                        app.invalidate_dashboard();
                    });
                }
                CMD_TOGGLE_PRIVACY => {
                    with_app(|app| {
                        app.privacy_mode = !app.privacy_mode;
                        if app.privacy_mode {
                            if let Some(dh) = app.dash_hwnd {
                                app.cancel_search_debounce(dh);
                            }
                        }
                        if let Some(view) = &mut app.dash_view {
                            view.privacy_mode = app.privacy_mode;
                            if app.privacy_mode {
                                view.search_query.clear();
                            }
                        }
                        if app.privacy_mode {
                            app.pricing_edits.set_search_text("");
                        }
                        app.persist_and_sync(hwnd);
                        app.invalidate_dashboard();
                    });
                }
                CMD_REDOCK => {
                    with_app(|app| {
                        let left_hover = app.tray_hover_mode;
                        app.tray_hover_mode = false;
                        app.hide_tray_hover_flyout();
                        if left_hover {
                            app.tray_pin_retries = 6;
                            app.sync_tray_taskbar_pin();
                        }
                        app.dock_anchor = DockAnchor::BottomRight;
                        app.top_peek_expanded = false;
                        app.top_peek_leave_since = None;
                        if !app.pill_hwnd.0.is_null() {
                            unsafe {
                                let _ = KillTimer(app.pill_hwnd, TIMER_TOP_AUTO_HIDE);
                            }
                        }
                        app.pill_visible = true;
                        app.fullscreen_hidden = false;
                        app.custom_pos = None;
                        app.pill_renderer.invalidate_position();
                        let redrew = app.apply_pill_visibility();
                        if !redrew {
                            app.redraw_pill();
                        }
                        app.sync_tray_and_alerts();
                        app.sync_timers();
                        app.persist_and_sync(hwnd);
                    });
                    if topmost {
                        set_pill_topmost_safe(true, false);
                        handled_topmost = true;
                    }
                }
                c if (CMD_DOCK_ANCHOR_BASE..CMD_DOCK_ANCHOR_BASE + DockAnchor::ALL.len() as u32)
                    .contains(&c) =>
                {
                    let idx = (c - CMD_DOCK_ANCHOR_BASE) as usize;
                    if let Some(&anchor) = DockAnchor::ALL.get(idx) {
                        with_app(|app| {
                            let left_hover = app.tray_hover_mode;
                            app.tray_hover_mode = false;
                            app.hide_tray_hover_flyout();
                            if left_hover {
                                app.tray_pin_retries = 6;
                                app.sync_tray_taskbar_pin();
                            }
                            app.dock_anchor = anchor;
                            app.custom_pos = None;
                            app.pill_visible = true;
                            app.fullscreen_hidden = false;
                            app.pill_renderer.invalidate_position();
                            if anchor.is_top() && app.top_auto_hide {
                                // Briefly show the newly docked top capsule before auto-collapsing.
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
                            let redrew = app.apply_pill_visibility();
                            if !redrew {
                                app.redraw_pill();
                            }
                            app.sync_tray_and_alerts();
                            app.sync_timers();
                            app.persist_and_sync(hwnd);
                        });
                        if topmost {
                            set_pill_topmost_safe(true, false);
                            handled_topmost = true;
                        }
                    }
                }
                CMD_TOGGLE_TOP_AUTO_HIDE => {
                    with_app(|app| {
                        app.top_auto_hide = !app.top_auto_hide;
                        if app.top_auto_hide {
                            let left_hover = app.tray_hover_mode;
                            app.tray_hover_mode = false;
                            app.hide_tray_hover_flyout();
                            if left_hover {
                                app.tray_pin_retries = 6;
                                app.sync_tray_taskbar_pin();
                            }
                            app.pill_visible = true;
                            app.fullscreen_hidden = false;
                            let scale = (app.pill_dpi / 96.0).max(0.5);
                            let sh = app.pill_renderer.shadow_px();
                            let work = get_work_area(app.monitor_index);
                            if !is_pill_top_docked(work, app.dock_anchor, app.custom_pos, sh, scale)
                            {
                                // Auto-dock to TopCenter so toggling top auto-hide gives instant feedback.
                                app.dock_anchor = DockAnchor::TopCenter;
                                app.custom_pos = None;
                            }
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
                        app.pill_renderer.invalidate_position();
                        let redrew = app.apply_pill_visibility();
                        if !redrew {
                            app.redraw_pill();
                        }
                        app.sync_tray_and_alerts();
                        app.sync_timers();
                        app.persist_and_sync(hwnd);
                    });
                    if topmost {
                        set_pill_topmost_safe(true, false);
                        handled_topmost = true;
                    }
                }
                CMD_OPEN_CONFIG_DIR => {
                    let dir_str = std::env::current_exe()
                        .ok()
                        .and_then(|p| p.parent().map(|d| d.to_string_lossy().into_owned()));
                    if let Some(dir) = dir_str {
                        let _ = launcher::open_workspace_folder(hwnd, &dir);
                    }
                }
                CMD_QUIT => {
                    with_app(|app| {
                        app.scanner.flush_archive();
                        if let Some(tray) = &mut app.tray {
                            tray.remove();
                        }
                    });
                    destroy_dashboard_safe();
                    unsafe {
                        PostQuitMessage(0);
                    }
                    handled_topmost = true;
                }
                CMD_PILL_ITEMS_RESET => {
                    with_app(|app| {
                        app.pill_items = PILL_ITEMS_DEFAULT;
                        app.pill_renderer.invalidate_position();
                        app.redraw_pill();
                        app.sync_timers();
                        app.persist_and_sync(hwnd);
                    });
                }
                c if (CMD_PILL_ITEM_BASE..CMD_PILL_ITEM_BASE + CMD_PILL_ITEM_COUNT)
                    .contains(&c) =>
                {
                    let bit = 1u32 << (c - CMD_PILL_ITEM_BASE);
                    with_app(|app| {
                        let next = (app.pill_items ^ bit) & PILL_ITEMS_ALL_MASK;
                        if next != 0 {
                            app.pill_items = next;
                            app.pill_renderer.invalidate_position();
                            app.redraw_pill();
                            app.sync_timers();
                            app.persist_and_sync(hwnd);
                        }
                    });
                }
                c if (CMD_MONITOR_BASE..CMD_MONITOR_BASE + CMD_MONITOR_MAX_COUNT).contains(&c) => {
                    with_app(|app| {
                        app.monitor_index = (c - CMD_MONITOR_BASE) as usize;
                        app.custom_pos = None;
                        app.pill_renderer.invalidate_position();
                        app.redraw_pill();
                        app.persist_and_sync(hwnd);
                    });
                    if topmost {
                        set_pill_topmost_safe(true, false);
                        handled_topmost = true;
                    }
                }
                _ => {}
            }
        }
        if !handled_topmost {
            ensure_pill_topmost_if_needed(true);
        }
    } else {
        with_app(|app| app.pill_menu_open = false);
    }
}

unsafe extern "system" fn pill_wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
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
                app.scanner.reload_session_meta();
                app.refresh_tokens(true);
            });
            LRESULT(0)
        }
        WM_APP_FILES_CHANGED => {
            with_app(|app| app.schedule_watcher_refresh(hwnd));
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
                    app.scanner.flush_archive();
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
                    if let Some(state) = parse_console_display_state(lparam) {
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
                with_app(|app| app.scanner.flush_archive());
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
                app.scanner.flush_archive();
                app.dir_watcher.take();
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

unsafe extern "system" fn dash_wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_GETMINMAXINFO => {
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
                app.scanner.reload_session_meta();
                app.refresh_tokens(true);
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
                            app.scanner.flush_archive();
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
                            if let Some(state) = parse_console_display_state(lparam) {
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
                with_app(|app| app.scanner.flush_archive());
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
                    app.scanner.flush_archive();
                    app.dir_watcher.take();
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

struct CliOpts {
    data_dirs: Vec<(stats::SourceKind, PathBuf)>,
    explicit_data_dir: bool,
    discovery_filter: stats::SourceDiscoveryFilter,
    pricing_path: Option<PathBuf>,
    no_archive: bool,
    mini: Option<bool>,
    tray_hover: Option<bool>,
    dock_anchor: Option<DockAnchor>,
    top_auto_hide: Option<bool>,
    light: Option<bool>,
    cost_mode: Option<bool>,
    privacy_mode: Option<bool>,
    open_detail: bool,
    dashboard_only: bool,
    start_tab: DashInitialTab,
    human: Option<bool>,
    monitor: Option<usize>,
    allow_multiple: bool,
    self_test: bool,
    self_test_dash: bool,
    self_test_quick: bool,
    show_help: bool,
    show_version: bool,
    forward_args: Vec<String>,
}

fn parse_args_from<I, S>(iter: I, discover_if_empty: bool) -> CliOpts
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let mut opts = CliOpts {
        data_dirs: Vec::new(),
        explicit_data_dir: false,
        discovery_filter: stats::SourceDiscoveryFilter::All,
        pricing_path: None,
        no_archive: false,
        mini: None,
        tray_hover: None,
        dock_anchor: None,
        top_auto_hide: None,
        light: None,
        cost_mode: None,
        privacy_mode: None,
        open_detail: false,
        dashboard_only: false,
        start_tab: DashInitialTab::Default,
        human: None,
        monitor: None,
        allow_multiple: false,
        self_test: false,
        self_test_dash: false,
        self_test_quick: false,
        show_help: false,
        show_version: false,
        forward_args: Vec::new(),
    };
    let mut agy_only = false;
    let mut agent_specs: Vec<String> = Vec::new();
    let mut args = iter.into_iter().map(Into::into);
    while let Some(arg) = args.next() {
        if let Some(csv) = arg
            .strip_prefix("--agents=")
            .or_else(|| arg.strip_prefix("--agent="))
        {
            agent_specs.push(csv.to_string());
            opts.forward_args.push(arg);
            continue;
        }
        if let Some(tab) = arg.strip_prefix("--tab=") {
            if tab.eq_ignore_ascii_case("sessions") {
                opts.start_tab = DashInitialTab::Sessions;
            } else if tab.eq_ignore_ascii_case("budget") || tab.eq_ignore_ascii_case("statusline") {
                opts.start_tab = DashInitialTab::Budget;
            }
            continue;
        }
        if let Some(dock) = arg.strip_prefix("--dock=") {
            if let Some(a) = DockAnchor::from_cli_str(dock) {
                opts.dock_anchor = Some(a);
            }
            continue;
        }
        match arg.as_str() {
            "-h" | "--help" => opts.show_help = true,
            "-V" | "--version" => opts.show_version = true,
            "--mini" => opts.mini = Some(true),
            "--tray-hover" => opts.tray_hover = Some(true),
            "--no-tray-hover" => opts.tray_hover = Some(false),
            "--dock" => {
                if let Some(v) = args.next() {
                    if let Some(a) = DockAnchor::from_cli_str(&v) {
                        opts.dock_anchor = Some(a);
                    }
                }
            }
            "--top-auto-hide" => opts.top_auto_hide = Some(true),
            "--no-top-auto-hide" => opts.top_auto_hide = Some(false),
            "--light" => opts.light = Some(true),
            "--dark" => opts.light = Some(false),
            "--cost" | "--usd" => opts.cost_mode = Some(true),
            "--tokens" => opts.cost_mode = Some(false),
            "--redact" | "--privacy" => opts.privacy_mode = Some(true),
            "--no-redact" => opts.privacy_mode = Some(false),
            "--no-archive" => {
                opts.no_archive = true;
                opts.forward_args.push(arg);
            }
            "--agy-only" => {
                agy_only = true;
                opts.forward_args.push(arg);
            }
            "--agents" | "--agent" => {
                if let Some(v) = args.next() {
                    opts.forward_args.push(arg);
                    opts.forward_args.push(v.clone());
                    agent_specs.push(v);
                }
            }
            "--open-detail" => opts.open_detail = true,
            "--dashboard-only" => opts.dashboard_only = true,
            "--tab" => {
                if let Some(v) = args.next() {
                    if v.eq_ignore_ascii_case("sessions") {
                        opts.start_tab = DashInitialTab::Sessions;
                    } else if v.eq_ignore_ascii_case("budget") || v.eq_ignore_ascii_case("statusline") {
                        opts.start_tab = DashInitialTab::Budget;
                    }
                }
            }
            "--exact" => opts.human = Some(false),
            "--allow-multiple" => opts.allow_multiple = true,
            "--self-test" => opts.self_test = true,
            "--self-test-dash" => opts.self_test_dash = true,
            "--self-test-quick" => opts.self_test_quick = true,
            "--monitor" => {
                if let Some(v) = args.next() {
                    opts.monitor = v.parse().ok();
                }
            }
            "--data-dir" => {
                if let Some(v) = args.next() {
                    opts.forward_args.push(arg);
                    opts.forward_args.push(v.clone());
                    let p = PathBuf::from(v);
                    let kind = stats::SourceKind::infer_from_path(&p);
                    opts.data_dirs.push((kind, p));
                    opts.explicit_data_dir = true;
                }
            }
            "--pricing" => {
                if let Some(v) = args.next() {
                    opts.forward_args.push(arg);
                    opts.forward_args.push(v.clone());
                    opts.pricing_path = Some(PathBuf::from(v));
                }
            }
            _ => {}
        }
    }
    opts.discovery_filter = if agy_only {
        stats::SourceDiscoveryFilter::AgyOnly
    } else if !agent_specs.is_empty() {
        stats::SourceDiscoveryFilter::parse_csv(&agent_specs.join(","))
            .unwrap_or(stats::SourceDiscoveryFilter::All)
    } else {
        stats::SourceDiscoveryFilter::All
    };
    if discover_if_empty && opts.data_dirs.is_empty() {
        opts.data_dirs = IncrementalScanner::discover_data_dirs(&opts.discovery_filter);
    }
    opts
}

fn parse_args() -> CliOpts {
    parse_args_from(std::env::args().skip(1), true)
}

struct ChildGuard(Option<Child>);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

struct DashChildReport {
    ready_ms: f64,
    dash_open_mb: f64,
    sessions: usize,
    total_tokens: u64,
}

fn parse_dash_child_ok_line(line: &str) -> Option<(usize, u64, f64)> {
    if !line.starts_with("SELF_TEST_DASH_OK ") {
        return None;
    }
    let mut sessions = None;
    let mut total_tokens = None;
    let mut dash_open_mb = None;
    for tok in line.split_whitespace().skip(1) {
        if let Some(v) = tok.strip_prefix("sessions=") {
            sessions = v.parse().ok();
        } else if let Some(v) = tok.strip_prefix("total_tokens=") {
            total_tokens = v.parse().ok();
        } else if let Some(v) = tok.strip_prefix("dash_open_mb=") {
            dash_open_mb = v.parse().ok();
        }
    }
    Some((sessions?, total_tokens?, dash_open_mb?))
}

fn run_self_test_dash_child(
    quick: bool,
    light_theme: bool,
    forward_args: &[String],
) -> Option<DashChildReport> {
    let exe = std::env::current_exe().ok()?;
    let mut cmd = Command::new(exe);
    cmd.arg("--dashboard-only")
        .arg("--self-test-dash")
        .arg("--allow-multiple")
        .arg(if light_theme { "--light" } else { "--dark" })
        .args(forward_args)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW);
    if quick {
        cmd.arg("--self-test-quick");
    }
    let t0 = Instant::now();
    let mut guard = ChildGuard(Some(cmd.spawn().ok()?));
    let stdout = guard.0.as_mut()?.stdout.take()?;
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    let mut ready_ms = None;
    let mut parsed_ok = None;
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {
                let trimmed = line.trim();
                if trimmed == "SELF_TEST_DASH_READY" && ready_ms.is_none() {
                    ready_ms = Some(t0.elapsed().as_secs_f64() * 1000.0);
                } else if let Some(ok) = parse_dash_child_ok_line(trimmed) {
                    parsed_ok = Some(ok);
                }
            }
            Err(_) => break,
        }
    }
    if let Some(mut child) = guard.0.take() {
        let _ = child.wait();
    }
    let (sessions, total_tokens, dash_open_mb) = parsed_ok?;
    Some(DashChildReport {
        ready_ms: ready_ms.unwrap_or_else(|| t0.elapsed().as_secs_f64() * 1000.0),
        dash_open_mb,
        sessions,
        total_tokens,
    })
}

fn exercise_all_dashboard_views() {
    for (cost_m, priv_m) in [(false, false), (true, false), (false, true)] {
        for tab in [
            Tab::Overview,
            Tab::Daily,
            Tab::Weekly,
            Tab::Models,
            Tab::Sessions,
            Tab::Calls,
            Tab::System,
        ] {
            with_app(|app| {
                if tab == Tab::System {
                    app.telemetry.refresh_self_private_mb();
                }
                let alert_lvl = app.alert_level_u8();
                if let (Some(factories), Some(fonts), Some(hwnd), Some(view)) =
                    (&app.factories, &app.fonts, app.dash_hwnd, &mut app.dash_view)
                {
                    view.cost_mode = cost_m;
                    view.privacy_mode = priv_m;
                    view.active_tab = tab;
                    let dpi = window_dpi_scale(hwnd) * 96.0;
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
                    if tab == Tab::Overview {
                        view.overview_top = OverviewTopMode::WeeklyCompare;
                        view.breakdown_mode = BreakdownMode::Workspace;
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
                        view.overview_top = OverviewTopMode::QuotaPace;
                        view.breakdown_mode = BreakdownMode::Tools;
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
                        view.breakdown_mode = BreakdownMode::Source;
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
                        view.breakdown_mode = BreakdownMode::Model;
                    }
                    if tab == Tab::Daily {
                        view.daily_view = DailyViewMode::Heatmap;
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
                        view.daily_view = DailyViewMode::Bars;
                    }
                    if tab == Tab::Models {
                        view.model_view = ModelViewMode::Pricing;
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
                        view.model_view = ModelViewMode::Budget;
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
                        view.model_view = ModelViewMode::CacheCompare;
                    }
                    if tab == Tab::Weekly {
                        view.weekly_mode = WeeklyMode::Monthly;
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
                        view.weekly_mode = WeeklyMode::Weekly;
                    }
                    if tab == Tab::Sessions {
                        view.scope = DateScope::Custom;
                        view.mark_data_dirty();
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
                        view.scope = DateScope::All;
                        view.mark_data_dirty();
                    }
                }
            });
        }
    }
}

#[link(name = "kernel32")]
extern "system" {
    fn AttachConsole(dw_process_id: u32) -> i32;
}

const ATTACH_PARENT_PROCESS: u32 = 0xFFFF_FFFF;

fn print_cli_help() {
    println!(
        "Gauge v{} - Windows 本地多 Agent Token / 费用 / 配额 / 系统负载仪表盘\n\
\n\
用法:\n\
  gauge.exe [选项]\n\
\n\
常用选项:\n\
  -h, --help                 显示此帮助并退出\n\
  -V, --version              显示版本号并退出\n\
  --open-detail              启动时自动打开详情面板\n\
  --tray-hover               托盘悬停模式（指针悬停托盘图标浮出胶囊）\n\
  --no-tray-hover            常驻桌面悬浮胶囊模式\n\
  --dock <位置>              指定停靠锚点（top-center|top-right|top-left|bottom-right|bottom-left）\n\
  --top-auto-hide            开启顶边自动隐藏（鼠标碰屏幕顶边展开）\n\
  --no-top-auto-hide         关闭顶边自动隐藏\n\
  --light / --dark           浅色纸感 (Warm Paper) / 暖炭黑 (Obsidian) 主题\n\
  --cost / --tokens          默认美元费用视图 / Token 数量视图\n\
  --redact / --no-redact     开启 / 关闭一键脱敏模式\n\
  --mini                     极简胶囊（隐藏 CPU / 内存段）\n\
  --exact                    显示完整数字（不使用 K/M 简写）\n\
  --monitor <索引>           指定停靠显示器索引（0 起）\n\
  --agy-only                 仅扫描 Antigravity 日志\n\
  --agents <列表>            按来源过滤（逗号分隔：agy,claude,codex,grok,gemini）\n\
  --data-dir <目录>          指定单个自定义只读日志目录\n\
  --pricing <文件>           指定自定义单价 JSON 路径\n\
  --no-archive               禁用同目录 archive.json 轻量归档",
        env!("CARGO_PKG_VERSION")
    );
}

fn run_app(opts: CliOpts) -> Result<()> {
    if opts.show_version || opts.show_help {
        unsafe {
            let _ = AttachConsole(ATTACH_PARENT_PROCESS);
        }
        if opts.show_version {
            println!("gauge {}", env!("CARGO_PKG_VERSION"));
        } else {
            print_cli_help();
        }
        return Ok(());
    }

    enable_dpi_awareness();
    let self_test_any = opts.self_test || opts.self_test_dash;

    let _guard = if !opts.allow_multiple && !self_test_any {
        if opts.dashboard_only {
            match SingleInstanceGuard::acquire_dashboard() {
                Some(g) => Some(g),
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
                    return Ok(());
                }
            }
        } else {
            match SingleInstanceGuard::acquire() {
                Some(g) => Some(g),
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
                    return Ok(());
                }
            }
        }
    } else {
        None
    };

    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }

    let (mut prefs, is_first_run) = if self_test_any {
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
        is_first_run && !opts.allow_multiple && !self_test_any && !opts.dashboard_only;
    if auto_open_first_run {
        save_user_prefs(&prefs);
    }

    let pricing_override = opts
        .pricing_path
        .clone()
        .or_else(pricing::PricingCatalog::default_override_path);
    let archive_enabled = !opts.no_archive && !self_test_any && !opts.explicit_data_dir;
    let session_meta_path = if self_test_any {
        None
    } else {
        session_meta::SessionMetaStore::default_path()
    };

    // In `--dashboard-only`, overlap full-turn transcript scanning on a worker thread with
    // Direct2D/DirectWrite initialization + DashFonts prewarm + Win32 window creation on the UI thread!
    // In pill mode, NEVER touch D2D/DirectWrite at all and scan in summary-only mode (drops turn vecs).
    let scan_thread = if opts.dashboard_only {
        let data_dirs = opts.data_dirs.clone();
        let pricing_ov = pricing_override.clone();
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

        let (scanner, snapshot) = if let Some(handle) = scan_thread {
            handle.join().unwrap_or_else(|_| {
                let mut sc = IncrementalScanner::new_multi(
                    opts.data_dirs.clone(),
                    pricing_override,
                    quota::StatuslineReader::default_path(),
                    quota::BudgetStore::default_path(),
                    archive::UsageArchive::default_path(),
                    archive_enabled,
                )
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
            scanner,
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

        APP.with(|cell| {
            *cell.borrow_mut() = Some(state);
        });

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
                APP.with(|cell| *cell.borrow_mut() = None);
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
                let _ = app.scanner.scan_if_changed(&mut app.snapshot);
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
            let summary = format!(
                "RUST_SELF_TEST_OK theme={} sessions={} total_tokens={} total_usd={:.2} cold_scan_ms={:.1} cached_ms={:.2} open1_ms={:.1} reopen_ms={:.1} pill_idle_mb={:.1} dash_open_mb={:.1} hide_priv_mb={:.1} hide_ws_mb={:.1} pill_plus_dash_mb={:.1}{}",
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
                parity_note,
            );
            let _ = writeln!(std::io::stdout(), "{summary}");
            let _ = std::io::stdout().flush();
            if !pill_hwnd.0.is_null() {
                let _ = DestroyWindow(pill_hwnd);
            }
            APP.with(|cell| *cell.borrow_mut() = None);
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

                let exe_dir = std::env::current_exe()
                    .ok()
                    .and_then(|p| p.parent().map(std::path::Path::to_path_buf));
                let watched: Vec<(PathBuf, bool)> = app
                    .scanner
                    .watched_dirs()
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
            app.scanner.flush_archive();
            app.dir_watcher.take();
            app.power_guard.take();
            if !app.wts_registered_hwnd.0.is_null() {
                unregister_session_notifications(app.wts_registered_hwnd);
                app.wts_registered_hwnd = HWND::default();
            }
        });
        APP.with(|cell| *cell.borrow_mut() = None);
        CoUninitialize();
    }

    Ok(())
}

fn main() {
    let opts = parse_args();
    let _ = run_app(opts);
}

#[cfg(test)]
mod tests {
    use super::*;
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
    }
}
