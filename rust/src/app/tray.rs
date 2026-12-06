//! System tray icon/DPI resource management, hover flyout, tooltips, alert balloons, and quick-resume items.

use chrono::{Local, NaiveDate, Utc};
use std::time::{Duration, Instant};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::GetSystemMetricsForDpi;
use windows::Win32::UI::WindowsAndMessaging::{
    DestroyIcon, GetCursorPos, KillTimer, LoadImageW, SendMessageW, ShowWindow, HICON, ICON_BIG,
    ICON_SMALL, IMAGE_ICON, LR_DEFAULTCOLOR, SM_CXICON, SM_CXSMICON, SM_CYICON, SM_CYSMICON,
    SW_HIDE, SW_SHOWNOACTIVATE, WM_SETICON,
};

use crate::commands::{TIMER_PILL_SURFACE_IDLE, TIMER_TRAY_HOVER};
use crate::dashboard::{self, fmt_relative_time_cn};
use crate::launcher;
use crate::pill::QuickSessionMenuItem;
use crate::pricing;
use crate::quota;
use crate::stats::{self, ScanSnapshot};
use crate::telemetry::{
    apply_pill_topmost, dpi_for_point, is_cursor_in_tray_hover_zone, set_coalesced_timer,
    set_self_tray_icon_taskbar_promoted, TrayIcon, TrayPinResult, PILL_ITEM_CPU, PILL_ITEM_RAM,
};

use super::{AppState, RES_ICON_CRIT, RES_ICON_NORMAL, RES_ICON_WARN};

pub(crate) fn load_res_icon(res_id: u16, w_px: i32, h_px: i32) -> HICON {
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

pub(crate) fn system_icon_metrics_for_dpi(dpi: u32) -> ((i32, i32), (i32, i32)) {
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
pub(crate) struct AppIcons {
    pub(crate) class_sm_fallback: HICON,
    pub(crate) class_dpi: u32,
    pub(crate) tray_normal: HICON,
    pub(crate) tray_warn: Option<HICON>,
    pub(crate) tray_crit: Option<HICON>,
    pub(crate) tray_dpi: u32,
    pub(crate) owned_tray: Vec<HICON>,
    pub(crate) dash_big: Option<HICON>,
    pub(crate) dash_sm: Option<HICON>,
    pub(crate) dash_dpi: u32,
}

impl AppIcons {
    pub(crate) fn new(class_sm_fallback: HICON, sys_dpi: u32) -> Self {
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

    pub(crate) fn reload_tray_for_dpi(&mut self, dpi: u32) -> bool {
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

    pub(crate) fn tray_for_severity(&mut self, sev: quota::AlertSeverity) -> HICON {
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

    pub(crate) fn apply_dashboard_icons_for_dpi(&mut self, hwnd: HWND, dpi: u32) {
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

    pub(crate) fn clear_dashboard_icons_for_hwnd(&mut self, hwnd: Option<HWND>) {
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

    pub(crate) fn clear_dashboard_icons(&mut self) {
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

pub(crate) fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let mut cut: String = s.chars().take(max_chars.saturating_sub(1)).collect();
        cut.push('…');
        cut
    }
}

pub(crate) fn build_quick_session_menu_items(snapshot: &ScanSnapshot) -> Vec<QuickSessionMenuItem> {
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
pub(crate) struct TrayAlertSig {
    pub(crate) tray_hover_mode: bool,
    pub(crate) notifications_enabled: bool,
    pub(crate) tray_dpi: u32,
    pub(crate) today_date: NaiveDate,
    pub(crate) today_tokens: u64,
    pub(crate) today_calls: u64,
    pub(crate) today_usd_bits: u64,
    pub(crate) week_usd_bits: u64,
    pub(crate) budget_daily_bits: u64,
    pub(crate) budget_weekly_bits: u64,
    pub(crate) budget_warn_bits: u64,
    pub(crate) budget_crit_bits: u64,
    pub(crate) quota_warn_bits: u64,
    pub(crate) quota_crit_bits: u64,
    pub(crate) statusline_sig: Option<(i64, i64, usize, u64)>,
    pub(crate) health_sig: u64,
}

impl AppState {
    pub(crate) fn show_tray_hover_flyout(&mut self, icon_rect: RECT) {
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

    pub(crate) fn hide_tray_hover_flyout(&mut self) {
        if !self.tray_hover_shown {
            return;
        }
        self.tray_hover_shown = false;
        self.tray_hover_leave_since = None;
        self.pill_hovered = false;
        self.hide_pill_tooltip();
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

    pub(crate) fn tick_tray_hover_guard(&mut self) {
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

    pub(crate) fn sync_tray_taskbar_pin(&mut self) {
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

    pub(crate) fn build_tray_tooltip(&self) -> String {
        Self::format_tray_tooltip(self.tray_hover_mode, &self.cached_today_key, &self.snapshot)
    }

    pub(crate) fn format_tray_tooltip(tray_hover_mode: bool, today_key: &str, snapshot: &ScanSnapshot) -> String {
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
        if let Some(hint) = snapshot
            .active_health
            .as_ref()
            .and_then(|h| h.evaluate_live(now_utc).tray_hint())
        {
            tip.push_str(" · ");
            tip.push_str(&hint);
        }
        truncate_chars(&tip, 126)
    }

    pub(crate) fn compute_alert_events(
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

    pub(crate) fn compute_tray_alert_sig(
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
        let health_sig = snapshot
            .active_health
            .as_ref()
            .map_or(0u64, |h| {
                let now_t = Utc::now();
                let eval = h.evaluate_live(now_t);
                let mut x = 0xcbf2_9ce4_8422_2325u64;
                x ^= match eval.severity {
                    quota::AlertSeverity::Normal => 0,
                    quota::AlertSeverity::Warn => 1,
                    quota::AlertSeverity::Critical => 2,
                };
                x = x.wrapping_mul(0x0100_0000_01b3);
                if let Some(hint) = eval.tray_hint() {
                    for &byte in hint.as_bytes() {
                        x ^= byte as u64;
                        x = x.wrapping_mul(0x0100_0000_01b3);
                    }
                }
                x ^ (h.active_ttl_bucket(now_t) as u64)
            });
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
            health_sig,
        }
    }

    pub(crate) fn dispatch_alert_balloons(&mut self, events: Vec<quota::AlertEvent>) {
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

    pub(crate) fn sync_tray_and_alerts(&mut self) {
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
}
