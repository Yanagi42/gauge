//! Native Win32 inline EDIT child controls for live pricing, budget, search, and custom dates.

use windows::core::w;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Gdi::{
    CreateFontW, CreateSolidBrush, DeleteObject, InvalidateRect, SetBkColor, SetTextColor,
    CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET, DEFAULT_PITCH, FF_MODERN, FW_NORMAL,
    HBRUSH, HDC, HFONT, HGDIOBJ, OUT_DEFAULT_PRECIS,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetFocus, SetFocus};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, GetWindowTextLengthW, GetWindowTextW, MoveWindow,
    SendMessageW, SetWindowTextW, ShowWindow, ES_AUTOHSCROLL, HMENU, SW_HIDE, SW_SHOW, WM_SETFONT,
    WS_CHILD, WS_TABSTOP, WS_VISIBLE,
};

use crate::commands::{
    IDC_DATE_EDIT_BASE, IDC_DATE_EDIT_COUNT, IDC_PRICING_EDIT_BASE, IDC_PRICING_EDIT_COUNT,
    IDC_SEARCH_EDIT,
};
use crate::telemetry::{to_wide_null, wide_pcwstr};

use super::{EM_SETCUEBANNER, EM_SETSEL};

pub(crate) const SEARCH_DEBOUNCE_MS: u32 = 70;

#[inline]
pub(crate) fn search_debounce_delay_ms(query: &str) -> Option<u32> {
    if query.is_empty() {
        None
    } else {
        Some(SEARCH_DEBOUNCE_MS)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EditTarget {
    Five(usize, u8),
    Search,
    Date(usize),
}

pub(crate) struct PricingEditControls {
    pub(crate) edits: [HWND; 5],
    pub(crate) search_edit: HWND,
    pub(crate) date_edits: [HWND; 2],
    pub(crate) font: HFONT,
    pub(crate) font_dpi: i32,
    pub(crate) bg_brush: HBRUSH,
    pub(crate) brush_light: bool,
    pub(crate) visible: bool,
    pub(crate) active_count: usize,
    pub(crate) editor_mode: u8, // 0 = none, 1 = pricing (5 fields), 2 = budget (4 fields)
    pub(crate) initialized_values: bool,
    pub(crate) last_rects_px: [(i32, i32, i32, i32); 5],
    pub(crate) search_visible: bool,
    pub(crate) suppress_search_change: bool,
    pub(crate) last_search_rect_px: (i32, i32, i32, i32),
    pub(crate) date_visible: bool,
    pub(crate) date_initialized: bool,
    pub(crate) last_date_rects_px: [(i32, i32, i32, i32); 2],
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
            let height = -((13.5 * dpi / 96.0).round() as i32).max(11);
            let font = CreateFontW(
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
            if font.0.is_null() {
                return;
            }
            for h in self.all_hwnds() {
                if !h.0.is_null() {
                    let _ = SendMessageW(h, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(1));
                }
            }
            let old = std::mem::replace(&mut self.font, font);
            self.font_dpi = dpi_i;
            if !old.0.is_null() {
                let _ = DeleteObject(HGDIOBJ(old.0));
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

    pub(crate) fn ensure_created(&mut self, parent: HWND, dpi: f32, light: bool) {
        self.ensure_brush(light);
        self.ensure_font(dpi);
        if !self.edits[0].0.is_null() {
            return;
        }
        for i in 0..IDC_PRICING_EDIT_COUNT {
            if let Some(h) = self.create_single_edit(parent, IDC_PRICING_EDIT_BASE + i) {
                self.edits[i] = h;
            }
        }
    }

    pub(crate) fn ensure_search_created(&mut self, parent: HWND, dpi: f32, light: bool) {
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

    pub(crate) fn ensure_date_created(&mut self, parent: HWND, dpi: f32, light: bool) {
        self.ensure_brush(light);
        self.ensure_font(dpi);
        if !self.date_edits[0].0.is_null() {
            return;
        }
        for i in 0..IDC_DATE_EDIT_COUNT {
            if let Some(h) = self.create_single_edit(parent, IDC_DATE_EDIT_BASE + i) {
                let cue = to_wide_null("YYYY-MM-DD");
                unsafe {
                    let _ = SendMessageW(h, EM_SETCUEBANNER, WPARAM(1), LPARAM(cue.as_ptr() as isize));
                }
                self.date_edits[i] = h;
            }
        }
    }

    pub(crate) fn sync_layout(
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

    pub(crate) fn sync_search_layout(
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

    pub(crate) fn sync_date_layout(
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

    pub(crate) fn hide_five_edits(&mut self, parent: HWND) {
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

    pub(crate) fn hide_all(&mut self, parent: HWND) {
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
    pub(crate) fn destroy_all_edits(&mut self, parent: HWND) {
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

    pub(crate) fn reset_handles(&mut self) {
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
    pub(crate) fn release_gdi(&mut self) {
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

    pub(crate) fn set_values(&mut self, vals: &[String; 5]) {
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

    pub(crate) fn set_budget_values(&mut self, vals: &[String; 4]) {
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

    pub(crate) fn read_values(&self) -> [String; 5] {
        std::array::from_fn(|i| Self::read_hwnd_text(self.edits[i]))
    }

    pub(crate) fn set_search_text(&mut self, val: &str) {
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

    pub(crate) fn read_search_text(&self) -> String {
        Self::read_hwnd_text(self.search_edit)
    }

    pub(crate) fn set_date_texts(&mut self, vals: &[String; 2]) {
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

    pub(crate) fn read_date_texts(&self) -> [String; 2] {
        [
            Self::read_hwnd_text(self.date_edits[0]),
            Self::read_hwnd_text(self.date_edits[1]),
        ]
    }

    pub(crate) fn focus_field(&self, idx: usize) {
        if let Some(&h) = self.edits.get(idx) {
            if !h.0.is_null() {
                unsafe {
                    let _ = SetFocus(h);
                    let _ = SendMessageW(h, EM_SETSEL, WPARAM(0), LPARAM(-1));
                }
            }
        }
    }

    pub(crate) fn focus_search(&self) {
        if !self.search_edit.0.is_null() {
            unsafe {
                let _ = SetFocus(self.search_edit);
                let _ = SendMessageW(self.search_edit, EM_SETSEL, WPARAM(0), LPARAM(-1));
            }
        }
    }

    pub(crate) fn focus_date(&self, idx: usize) {
        if let Some(&h) = self.date_edits.get(idx) {
            if !h.0.is_null() {
                unsafe {
                    let _ = SetFocus(h);
                    let _ = SendMessageW(h, EM_SETSEL, WPARAM(0), LPARAM(-1));
                }
            }
        }
    }

    pub(crate) fn index_of(&self, hwnd: HWND) -> Option<usize> {
        if hwnd.0.is_null() {
            return None;
        }
        let n = self.active_count.min(5);
        self.edits[..n].iter().position(|&h| h == hwnd)
    }

    pub(crate) fn is_search_hwnd(&self, hwnd: HWND) -> bool {
        !hwnd.0.is_null() && hwnd == self.search_edit
    }

    pub(crate) fn date_index_of(&self, hwnd: HWND) -> Option<usize> {
        if hwnd.0.is_null() {
            return None;
        }
        self.date_edits.iter().position(|&h| h == hwnd)
    }

    pub(crate) fn classify_hwnd(&self, hwnd: HWND) -> Option<EditTarget> {
        if let Some(idx) = self.index_of(hwnd) {
            Some(EditTarget::Five(idx, self.editor_mode))
        } else if self.is_search_hwnd(hwnd) {
            Some(EditTarget::Search)
        } else {
            self.date_index_of(hwnd).map(EditTarget::Date)
        }
    }

    pub(crate) fn handle_ctlcolor(&mut self, hdc: HDC, light: bool) -> LRESULT {
        self.ensure_brush(light);
        let (bg, fg) = Self::input_colors(light);
        unsafe {
            SetTextColor(hdc, fg);
            SetBkColor(hdc, bg);
        }
        LRESULT(self.bg_brush.0 as isize)
    }
}
