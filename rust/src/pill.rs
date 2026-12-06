//! Tactile, instrument-grade bottom-right floating capsule (iStat Menus / Teenage Engineering inspired).
//!
//! Features:
//!   - True per-pixel alpha capsule with soft feathered ambient shadow & 0.75px neutral hairline rim.
//!   - User-composable display segments (Today Total / Non-Cached Δ / Cache Hit% / Active Ctx / CPU / RAM)
//!     with exact DirectWrite text-metric dynamic sizing so every combination stays optically balanced.
//!   - Restrained Obsidian Charcoal or Warm Paper theme (zero AI neon cyan/purple/mint!).
//!   - No redundant hover popup: hovering smoothly illuminates the rim; left-click opens dashboard.

use std::f32::consts::PI;
use std::mem::{size_of, zeroed};
use std::ptr;

use chrono::Utc;
use windows::core::{w, Result, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HWND, POINT, RECT, SIZE};
use windows::Win32::Graphics::Direct2D::Common::D2D1_COLOR_F;
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, CreateFontW, DeleteDC, DeleteObject, ExtTextOutW,
    GdiFlush, GetTextExtentPoint32W, GetTextFaceW, SelectObject, SetBkColor, SetBkMode,
    SetTextColor, AC_SRC_ALPHA, AC_SRC_OVER, ANTIALIASED_QUALITY, BITMAPINFO, BITMAPINFOHEADER,
    BI_RGB, BLENDFUNCTION, CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET, DEFAULT_PITCH, DIB_RGB_COLORS,
    ETO_CLIPPED, ETO_OPAQUE, FF_DONTCARE, FW_MEDIUM, FW_SEMIBOLD, HBITMAP, HDC, HFONT, HGDIOBJ,
    OUT_DEFAULT_PRECIS, TRANSPARENT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, DestroyMenu, GetCursorPos, SetForegroundWindow, TrackPopupMenu,
    UpdateLayeredWindow, MF_CHECKED, MF_GRAYED, MF_POPUP, MF_SEPARATOR, MF_STRING, MF_UNCHECKED,
    TPM_LEFTALIGN, TPM_RETURNCMD, TPM_RIGHTBUTTON, ULW_ALPHA,
};

use crate::d2d::{load_color, rgba, theme_for, with_alpha, Theme};
use crate::health::{ActiveSessionHealth, HealthAssessment};
use crate::launcher::{
    TerminalAvailability, TerminalConfig, TerminalPreset, WtProfileEntry, WtProfileKind,
};
use crate::pricing::fmt_cost_compact;
use crate::quota::{select_primary_provider_bucket, AlertSeverity, QuotaProvenance};
use crate::stats::{fmt_compact, ScanSnapshot, TokenCounts};
use crate::telemetry::{
    clamp_pos_to_work_area, compute_dock_pos, compute_top_peek_pos, compute_tray_flyout_pos,
    get_monitors, get_work_area, monitor_index_for_point, to_wide_null, wide_pcwstr, DockAnchor,
    SystemTelemetry, PILL_ITEMS_ALL_MASK, PILL_ITEMS_DEFAULT, PILL_ITEM_ACTIVE_CTX,
    PILL_ITEM_CACHE_HIT, PILL_ITEM_COST, PILL_ITEM_CPU, PILL_ITEM_NON_CACHED, PILL_ITEM_QUOTA,
    PILL_ITEM_RAM, PILL_ITEM_TOTAL,
};

use crate::commands::{
    CMD_DOCK_ANCHOR_BASE, CMD_MONITOR_BASE, CMD_OPEN_BUDGET_BRIDGE, CMD_OPEN_CONFIG_DIR,
    CMD_OPEN_DETAIL, CMD_OPEN_SESSIONS_TAB, CMD_PILL_ITEMS_RESET, CMD_PILL_ITEM_BASE,
    CMD_QUICK_RESUME_BASE, CMD_QUIT, CMD_REFRESH, CMD_TERMINAL_NAMED_PROFILE_BASE,
    CMD_TERMINAL_OPEN_CONFIG, CMD_TERMINAL_PRESET_BASE, CMD_TERMINAL_TOGGLE_KEEP_OPEN,
    CMD_TERMINAL_TOGGLE_NEW_WIN, CMD_TERMINAL_WT_PROFILE_AUTO, CMD_TERMINAL_WT_PROFILE_BASE,
    CMD_TOGGLE_AUTOSTART, CMD_TOGGLE_HIDE_FULLSCREEN, CMD_TOGGLE_HUMAN, CMD_TOGGLE_LIGHT,
    CMD_TOGGLE_NOTIFICATIONS, CMD_TOGGLE_PILL_VISIBLE, CMD_TOGGLE_PRIVACY, CMD_TOGGLE_TOPMOST,
    CMD_TOGGLE_TOP_AUTO_HIDE, CMD_TOGGLE_TRAY_HOVER, MAX_TERMINAL_MENU_PROFILES,
};

#[derive(Debug, Clone)]
pub struct QuickSessionMenuItem {
    pub conversation_id: String,
    pub label: String,
}

const SHADOW_PAD: f32 = 10.0;
const PILL_H_STD: f32 = 30.0;

struct PillTokenSeg {
    text: String,
    width: f32,
    color: D2D1_COLOR_F,
    color_tag: u8,
}

const SEG_COL_TEXT: u8 = 0;
const SEG_COL_SUB: u8 = 1;
const SEG_COL_OUTPUT: u8 = 2;
const SEG_COL_MUTED: u8 = 3;
const SEG_COL_SAGE: u8 = 4;
const SEG_COL_WARN: u8 = 5;
const SEG_COL_DANGER: u8 = 6;

fn pill_hit_color(theme: &Theme, c: &TokenCounts) -> (D2D1_COLOR_F, u8) {
    if c.total_input() == 0 {
        (theme.muted, SEG_COL_MUTED)
    } else {
        let r = c.cache_hit_rate();
        if r >= 85.0 {
            (theme.sage, SEG_COL_SAGE)
        } else if r >= 60.0 {
            (theme.warn, SEG_COL_WARN)
        } else {
            (theme.danger, SEG_COL_DANGER)
        }
    }
}

fn severity_to_u8(s: AlertSeverity) -> u8 {
    match s {
        AlertSeverity::Normal => 0,
        AlertSeverity::Warn => 1,
        AlertSeverity::Critical => 2,
    }
}

fn quantize_spark_y(pct: f32) -> u8 {
    // Sparkline plot height is 14 DIP (PILL_H_STD - 16); 1.0 DIP buckets -> 0..=14.
    (pct.clamp(0.0, 100.0) * 0.14).round() as u8
}

fn cpu_color_band(pct: f32) -> u8 {
    if pct >= 85.0 {
        2
    } else if pct >= 60.0 {
        1
    } else {
        0
    }
}

fn ram_color_band(pct: f32) -> u8 {
    let ring = if pct >= 85.0 {
        2
    } else if pct >= 72.0 {
        1
    } else {
        0
    };
    let text = if pct >= 88.0 {
        2
    } else if pct >= 75.0 {
        1
    } else {
        0
    };
    (ring << 2) | text
}

fn fmt_pct_buf(pct_round: u8, buf: &mut [u8; 8]) -> &str {
    let v = pct_round.min(100);
    let len = if v >= 100 {
        buf[0] = b'1';
        buf[1] = b'0';
        buf[2] = b'0';
        buf[3] = b'%';
        4
    } else if v >= 10 {
        buf[0] = b'0' + (v / 10);
        buf[1] = b'0' + (v % 10);
        buf[2] = b'%';
        3
    } else {
        buf[0] = b' ';
        buf[1] = b'0' + v;
        buf[2] = b'%';
        3
    };
    // Pure ASCII bytes.
    unsafe { std::str::from_utf8_unchecked(&buf[..len]) }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PillSegCacheKey {
    snapshot_gen: u64,
    pill_items: u32,
    light_theme: bool,
    dpi_i: i32,
    quota_minute_bucket: i64,
    health_bucket: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PillRenderKey {
    dpi_i: i32,
    win_pos: (i32, i32),
    px_size: (i32, i32),
    light_theme: bool,
    hovered: bool,
    dash_open: bool,
    recent_activity: bool,
    health_sev: u8,
    top_peek_collapsed: bool,
    alert_severity: u8,
    pill_items: u32,
    segs_gen: u64,
    cpu_pct_round: Option<u8>,
    cpu_band: u8,
    cpu_spark_len: u8,
    cpu_spark_quant: [u8; 16],
    ram_pct_round: Option<u8>,
    ram_band: u8,
}

fn segs_visually_equal(a: &[PillTokenSeg], b: &[PillTokenSeg]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b.iter())
            .all(|(x, y)| x.text == y.text && x.color_tag == y.color_tag)
}

const PILL_UTF16_STACK: usize = 64;

#[inline]
fn with_pill_utf16<R>(text: &str, f: impl FnOnce(&[u16]) -> R) -> R {
    let mut stack = [0u16; PILL_UTF16_STACK];
    let mut len = 0usize;
    let mut overflow = false;
    for u in text.encode_utf16() {
        if len < PILL_UTF16_STACK {
            stack[len] = u;
            len += 1;
        } else {
            overflow = true;
            break;
        }
    }
    if !overflow {
        f(&stack[..len])
    } else {
        let heap: Vec<u16> = text.encode_utf16().collect();
        f(&heap)
    }
}

unsafe fn create_bgra_dib_with_bits(dc: HDC, width_px: i32, height_px: i32) -> Result<(HBITMAP, *mut u32)> {
    let mut bi: BITMAPINFO = zeroed();
    bi.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
    bi.bmiHeader.biWidth = width_px;
    bi.bmiHeader.biHeight = -height_px;
    bi.bmiHeader.biPlanes = 1;
    bi.bmiHeader.biBitCount = 32;
    bi.bmiHeader.biCompression = BI_RGB.0;
    let mut bits: *mut core::ffi::c_void = ptr::null_mut();
    let bmp = CreateDIBSection(dc, &bi, DIB_RGB_COLORS, &mut bits, None, 0)?;
    if bits.is_null() {
        let _ = DeleteObject(bmp);
        return Err(windows::core::Error::from_win32());
    }
    Ok((bmp, bits as *mut u32))
}

/// Picks the best installed monospace font via pure GDI (`GetTextFaceW`, ~0.1 ms, zero DirectWrite/COM).
unsafe fn pick_gdi_mono_family(dc: HDC) -> PCWSTR {
    let candidates: &[(&str, PCWSTR)] = &[
        ("Maple Mono Normal NF CN", w!("Maple Mono Normal NF CN")),
        ("JetBrainsMonoNL Nerd Font", w!("JetBrainsMonoNL Nerd Font")),
        ("Cascadia Mono", w!("Cascadia Mono")),
        ("Consolas", w!("Consolas")),
    ];
    let mut face_buf = [0u16; 64];
    for &(expected, wide) in candidates {
        let hf = CreateFontW(
            -16,
            0,
            0,
            0,
            FW_SEMIBOLD.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET.0 as u32,
            OUT_DEFAULT_PRECIS.0 as u32,
            CLIP_DEFAULT_PRECIS.0 as u32,
            ANTIALIASED_QUALITY.0 as u32,
            (DEFAULT_PITCH.0 | FF_DONTCARE.0) as u32,
            wide,
        );
        if !hf.0.is_null() {
            let prev = SelectObject(dc, hf);
            let n = GetTextFaceW(dc, Some(&mut face_buf));
            let _ = SelectObject(dc, prev);
            let _ = DeleteObject(hf);
            if n > 0 {
                let actual = String::from_utf16_lossy(&face_buf[..(n as usize).saturating_sub(1)]);
                if actual.eq_ignore_ascii_case(expected) {
                    return wide;
                }
            }
        }
    }
    w!("Consolas")
}

/// Picks the best installed UI sans-serif font (CJK-capable) via pure GDI for hover tooltips.
/// Prioritizes `Microsoft YaHei UI` first because it natively contains both crisp CJK and Latin
/// glyphs under raw GDI `ExtTextOutW` without relying on variable-font GDI font-linking fallback.
///
/// # Safety
/// `dc` must be a valid GDI device context handle owned by the calling thread.
unsafe fn pick_gdi_ui_family(dc: HDC) -> PCWSTR {
    let candidates: &[(&str, PCWSTR)] = &[
        ("Microsoft YaHei UI", w!("Microsoft YaHei UI")),
        ("Segoe UI Variable Text", w!("Segoe UI Variable Text")),
        ("Segoe UI", w!("Segoe UI")),
    ];
    let mut face_buf = [0u16; 64];
    for &(expected, wide) in candidates {
        // SAFETY: `wide` is a static NUL-terminated UTF-16 literal (`w!(...)`); all GDI flags are valid constants.
        let hf = CreateFontW(
            -16,
            0,
            0,
            0,
            FW_MEDIUM.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET.0 as u32,
            OUT_DEFAULT_PRECIS.0 as u32,
            CLIP_DEFAULT_PRECIS.0 as u32,
            ANTIALIASED_QUALITY.0 as u32,
            (DEFAULT_PITCH.0 | FF_DONTCARE.0) as u32,
            wide,
        );
        if !hf.0.is_null() {
            // SAFETY: Caller guarantees `dc` is a valid thread-owned HDC; `hf` is non-null from `CreateFontW`,
            // `prev` is restored into `dc` before deleting `hf`, and `face_buf` is valid stack storage.
            let prev = SelectObject(dc, hf);
            let n = GetTextFaceW(dc, Some(&mut face_buf));
            let _ = SelectObject(dc, prev);
            let _ = DeleteObject(hf);
            if n > 0 {
                let len = (n as usize).min(face_buf.len()).saturating_sub(1);
                let actual = String::from_utf16_lossy(&face_buf[..len]);
                if actual.eq_ignore_ascii_case(expected) {
                    return wide;
                }
            }
        }
    }
    w!("Microsoft YaHei UI")
}

/// Zero-Direct2D / zero-DirectWrite / zero-WARP premultiplied-BGRA CPU-SDF surface +
/// 2×-supersampled GDI grayscale-AA text rasterizer for the floating corner capsule.
/// Keeps the resident pill process free of `d3d10warp.dll`, `d3d11.dll`, `dxgi.dll`,
/// and WARP threadpools (~1.6 MB graphics footprint, 4 threads total).
struct CpuPillSurface {
    dc: HDC,
    bmp: HBITMAP,
    old_obj: HGDIOBJ,
    bits: *mut u32,
    width_px: i32,
    height_px: i32,
    dpi: f32,

    text_dc: HDC,
    text_bmp: HBITMAP,
    text_old: HGDIOBJ,
    text_bits: *mut u32,
    text_w: i32,
    text_h: i32,
    mono_family: PCWSTR,
    font_tok_2x: HFONT,
    font_num_2x: HFONT,
    font_dpi_i: i32,
}

impl CpuPillSurface {
    fn new(width_px: i32, height_px: i32, dpi: f32) -> Result<Self> {
        Self::new_with_family(width_px, height_px, dpi, false)
    }

    fn new_with_family(width_px: i32, height_px: i32, dpi: f32, use_ui_font: bool) -> Result<Self> {
        let w = width_px.max(1);
        let h = height_px.max(1);
        let tw = (w * 2).max(2);
        let th = (h * 2).max(2);
        unsafe {
            let dc = CreateCompatibleDC(HDC::default());
            if dc.is_invalid() {
                return Err(windows::core::Error::from_win32());
            }
            let (bmp, bits) = match create_bgra_dib_with_bits(dc, w, h) {
                Ok(v) => v,
                Err(e) => {
                    let _ = DeleteDC(dc);
                    return Err(e);
                }
            };
            let old_obj = SelectObject(dc, bmp);

            let text_dc = CreateCompatibleDC(HDC::default());
            if text_dc.is_invalid() {
                let _ = SelectObject(dc, old_obj);
                let _ = DeleteObject(bmp);
                let _ = DeleteDC(dc);
                return Err(windows::core::Error::from_win32());
            }
            let (text_bmp, text_bits) = match create_bgra_dib_with_bits(text_dc, tw, th) {
                Ok(v) => v,
                Err(e) => {
                    let _ = DeleteDC(text_dc);
                    let _ = SelectObject(dc, old_obj);
                    let _ = DeleteObject(bmp);
                    let _ = DeleteDC(dc);
                    return Err(e);
                }
            };
            let text_old = SelectObject(text_dc, text_bmp);
            SetBkMode(text_dc, TRANSPARENT);
            SetBkColor(text_dc, COLORREF(0x0000_0000));
            SetTextColor(text_dc, COLORREF(0x00FF_FFFF));

            let mono_family = if use_ui_font {
                pick_gdi_ui_family(text_dc)
            } else {
                pick_gdi_mono_family(text_dc)
            };
            let mut surf = Self {
                dc,
                bmp,
                old_obj,
                bits,
                width_px: w,
                height_px: h,
                dpi,
                text_dc,
                text_bmp,
                text_old,
                text_bits,
                text_w: tw,
                text_h: th,
                mono_family,
                font_tok_2x: HFONT::default(),
                font_num_2x: HFONT::default(),
                font_dpi_i: 0,
            };
            surf.ensure_fonts(dpi);
            Ok(surf)
        }
    }

    fn ensure_fonts(&mut self, dpi: f32) {
        let dpi_i = dpi.round().max(96.0) as i32;
        if self.font_dpi_i == dpi_i && !self.font_tok_2x.0.is_null() && !self.font_num_2x.0.is_null() {
            return;
        }
        let scale = dpi / 96.0;
        let tok_h2 = -((12.0 * scale * 2.0).round() as i32).max(16);
        let num_h2 = -((10.5 * scale * 2.0).round() as i32).max(14);
        unsafe {
            if !self.font_tok_2x.0.is_null() {
                let _ = DeleteObject(self.font_tok_2x);
            }
            if !self.font_num_2x.0.is_null() {
                let _ = DeleteObject(self.font_num_2x);
            }
            self.font_tok_2x = CreateFontW(
                tok_h2,
                0,
                0,
                0,
                FW_SEMIBOLD.0 as i32,
                0,
                0,
                0,
                DEFAULT_CHARSET.0 as u32,
                OUT_DEFAULT_PRECIS.0 as u32,
                CLIP_DEFAULT_PRECIS.0 as u32,
                ANTIALIASED_QUALITY.0 as u32,
                (DEFAULT_PITCH.0 | FF_DONTCARE.0) as u32,
                self.mono_family,
            );
            self.font_num_2x = CreateFontW(
                num_h2,
                0,
                0,
                0,
                FW_MEDIUM.0 as i32,
                0,
                0,
                0,
                DEFAULT_CHARSET.0 as u32,
                OUT_DEFAULT_PRECIS.0 as u32,
                CLIP_DEFAULT_PRECIS.0 as u32,
                ANTIALIASED_QUALITY.0 as u32,
                (DEFAULT_PITCH.0 | FF_DONTCARE.0) as u32,
                self.mono_family,
            );
        }
        self.font_dpi_i = dpi_i;
    }

    fn resize(&mut self, width_px: i32, height_px: i32, dpi: f32) -> Result<()> {
        let w = width_px.max(1);
        let h = height_px.max(1);
        self.dpi = dpi;
        self.ensure_fonts(dpi);
        if self.width_px != w || self.height_px != h {
            unsafe {
                let (new_bmp, new_bits) = create_bgra_dib_with_bits(self.dc, w, h)?;
                let prev = SelectObject(self.dc, new_bmp);
                let _ = DeleteObject(prev);
                self.bmp = new_bmp;
                self.bits = new_bits;
                self.width_px = w;
                self.height_px = h;

                let tw = (w * 2).max(2);
                let th = (h * 2).max(2);
                if self.text_w < tw || self.text_h < th || self.text_w > tw + 128 {
                    let (nb, nbits) = create_bgra_dib_with_bits(self.text_dc, tw, th)?;
                    let prev_t = SelectObject(self.text_dc, nb);
                    let _ = DeleteObject(prev_t);
                    self.text_bmp = nb;
                    self.text_bits = nbits;
                    self.text_w = tw;
                    self.text_h = th;
                }
            }
        }
        Ok(())
    }

    fn size_px(&self) -> (i32, i32) {
        (self.width_px, self.height_px)
    }

    fn dpi(&self) -> f32 {
        self.dpi
    }

    fn measure_text_dip(&self, text: &str, is_num: bool, dpi: f32) -> f32 {
        if text.is_empty() {
            return 0.0;
        }
        let scale = (dpi / 96.0).max(0.5);
        let hf = if is_num { self.font_num_2x } else { self.font_tok_2x };
        with_pill_utf16(text, |wide| unsafe {
            let prev = SelectObject(self.text_dc, hf);
            let mut sz = SIZE::default();
            let ok = GetTextExtentPoint32W(self.text_dc, wide, &mut sz).as_bool();
            let _ = SelectObject(self.text_dc, prev);
            if ok && sz.cx > 0 {
                (sz.cx as f32 / (2.0 * scale)).ceil()
            } else {
                (text.chars().count() as f32 * 7.2).ceil()
            }
        })
    }

    #[inline]
    fn pixels_mut(&mut self) -> &mut [u32] {
        unsafe { std::slice::from_raw_parts_mut(self.bits, (self.width_px * self.height_px) as usize) }
    }

    /// Fills a nearly-invisible hit-test band (`alpha = 1/255`) so `UpdateLayeredWindow` routes
    /// hover events reliably without visually obscuring app titlebars underneath.
    fn fill_hit_band(&mut self, x0: f32, y0: f32, w: f32, h: f32) {
        let s = self.dpi / 96.0;
        let ix0 = (x0 * s).floor().max(0.0) as i32;
        let iy0 = (y0 * s).floor().max(0.0) as i32;
        let ix1 = ((x0 + w) * s).ceil().min(self.width_px as f32) as i32;
        let iy1 = ((y0 + h) * s).ceil().min(self.height_px as f32) as i32;
        if ix1 <= ix0 || iy1 <= iy0 {
            return;
        }
        unsafe {
            for py in iy0..iy1 {
                let row = self.bits.add((py * self.width_px) as usize);
                for px in ix0..ix1 {
                    let dst = row.add(px as usize);
                    if (*dst >> 24) == 0 {
                        *dst = 0x0100_0000;
                    }
                }
            }
        }
    }

    fn clear_transparent(&mut self) {
        self.pixels_mut().fill(0);
    }

    /// Premultiplied-BGRA Porter-Duff `SrcOver` pixel composite (`r,g,b <= a` invariant guaranteed).
    #[inline]
    fn blend_px(&mut self, x: i32, y: i32, col: D2D1_COLOR_F, cov: f32) {
        if x < 0 || y < 0 || x >= self.width_px || y >= self.height_px {
            return;
        }
        let sa = (col.a * cov).clamp(0.0, 1.0);
        if sa <= 1.0 / 512.0 {
            return;
        }
        let idx = (y * self.width_px + x) as usize;
        let dst = unsafe { *self.bits.add(idx) };
        let da = ((dst >> 24) & 0xFF) as f32 * (1.0 / 255.0);
        let dr = ((dst >> 16) & 0xFF) as f32 * (1.0 / 255.0);
        let dg = ((dst >> 8) & 0xFF) as f32 * (1.0 / 255.0);
        let db = (dst & 0xFF) as f32 * (1.0 / 255.0);
        let inv = 1.0 - sa;
        let oa = (sa + da * inv).clamp(0.0, 1.0);
        let or = (col.r * sa + dr * inv).clamp(0.0, oa);
        let og = (col.g * sa + dg * inv).clamp(0.0, oa);
        let ob = (col.b * sa + db * inv).clamp(0.0, oa);
        let pa = (oa * 255.0 + 0.5) as u32;
        let pr = ((or * 255.0 + 0.5) as u32).min(pa);
        let pg = ((og * 255.0 + 0.5) as u32).min(pa);
        let pb = ((ob * 255.0 + 0.5) as u32).min(pa);
        unsafe {
            *self.bits.add(idx) = (pa << 24) | (pr << 16) | (pg << 8) | pb;
        }
    }

    #[inline]
    fn sdf_round_box(px: f32, py: f32, cx: f32, cy: f32, hx: f32, hy: f32, rad: f32) -> f32 {
        let r = rad.min(hx).min(hy).max(0.0);
        let qx = (px - cx).abs() - (hx - r);
        let qy = (py - cy).abs() - (hy - r);
        qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - r
    }

    fn fill_soft_shadow_round_rect(
        &mut self,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        rad: f32,
        blur_dip: f32,
        col: D2D1_COLOR_F,
    ) {
        let s = self.dpi / 96.0;
        let cx = (x + w * 0.5) * s;
        let cy = (y + h * 0.5) * s;
        let hx = (w * 0.5) * s;
        let hy = (h * 0.5) * s;
        let r = rad * s;
        let blur = (blur_dip * s).max(1.0);
        let x0 = ((x - blur_dip) * s).floor().max(0.0) as i32;
        let y0 = ((y - blur_dip) * s).floor().max(0.0) as i32;
        let x1 = ((x + w + blur_dip) * s).ceil().min(self.width_px as f32) as i32;
        let y1 = ((y + h + blur_dip) * s).ceil().min(self.height_px as f32) as i32;
        for py in y0..y1 {
            let fy = py as f32 + 0.5;
            for px in x0..x1 {
                let fx = px as f32 + 0.5;
                let d = Self::sdf_round_box(fx, fy, cx, cy, hx, hy, r);
                if d < blur {
                    let t = ((blur - d) / (blur + 1.0)).clamp(0.0, 1.0);
                    let smooth = t * t * (3.0 - 2.0 * t);
                    self.blend_px(px, py, col, smooth);
                }
            }
        }
    }

    fn fill_round_rect_vgrad(
        &mut self,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        rad: f32,
        top: D2D1_COLOR_F,
        bot: D2D1_COLOR_F,
    ) {
        let s = self.dpi / 96.0;
        let cx = (x + w * 0.5) * s;
        let cy = (y + h * 0.5) * s;
        let hx = (w * 0.5) * s;
        let hy = (h * 0.5) * s;
        let r = rad * s;
        let y_top_px = y * s;
        let inv_h_px = 1.0 / (h * s).max(1.0);
        let x0 = (x * s - 1.5).floor().max(0.0) as i32;
        let y0 = (y * s - 1.5).floor().max(0.0) as i32;
        let x1 = ((x + w) * s + 1.5).ceil().min(self.width_px as f32) as i32;
        let y1 = ((y + h) * s + 1.5).ceil().min(self.height_px as f32) as i32;
        for py in y0..y1 {
            let fy = py as f32 + 0.5;
            let t = ((fy - y_top_px) * inv_h_px).clamp(0.0, 1.0);
            let col = D2D1_COLOR_F {
                r: top.r + (bot.r - top.r) * t,
                g: top.g + (bot.g - top.g) * t,
                b: top.b + (bot.b - top.b) * t,
                a: top.a + (bot.a - top.a) * t,
            };
            for px in x0..x1 {
                let fx = px as f32 + 0.5;
                let d = Self::sdf_round_box(fx, fy, cx, cy, hx, hy, r);
                if d < 0.75 {
                    let cov = (0.5 - d).clamp(0.0, 1.0);
                    self.blend_px(px, py, col, cov);
                }
            }
        }
    }

    fn stroke_round_rect(
        &mut self,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        rad: f32,
        col: D2D1_COLOR_F,
        stroke_dip: f32,
    ) {
        let s = self.dpi / 96.0;
        let cx = (x + w * 0.5) * s;
        let cy = (y + h * 0.5) * s;
        let hx = (w * 0.5) * s;
        let hy = (h * 0.5) * s;
        let r = rad * s;
        let half_sw = (stroke_dip * s * 0.5).max(0.35);
        let pad = half_sw + 1.5;
        let x0 = (x * s - pad).floor().max(0.0) as i32;
        let y0 = (y * s - pad).floor().max(0.0) as i32;
        let x1 = ((x + w) * s + pad).ceil().min(self.width_px as f32) as i32;
        let y1 = ((y + h) * s + pad).ceil().min(self.height_px as f32) as i32;
        for py in y0..y1 {
            let fy = py as f32 + 0.5;
            for px in x0..x1 {
                let fx = px as f32 + 0.5;
                let d = Self::sdf_round_box(fx, fy, cx, cy, hx, hy, r).abs();
                if d < half_sw + 0.75 {
                    let cov = (half_sw + 0.5 - d).clamp(0.0, 1.0);
                    self.blend_px(px, py, col, cov);
                }
            }
        }
    }

    fn fill_circle(&mut self, cx_dip: f32, cy_dip: f32, r_dip: f32, col: D2D1_COLOR_F) {
        let s = self.dpi / 96.0;
        let cx = cx_dip * s;
        let cy = cy_dip * s;
        let r = r_dip * s;
        let x0 = (cx - r - 1.5).floor().max(0.0) as i32;
        let y0 = (cy - r - 1.5).floor().max(0.0) as i32;
        let x1 = (cx + r + 1.5).ceil().min(self.width_px as f32) as i32;
        let y1 = (cy + r + 1.5).ceil().min(self.height_px as f32) as i32;
        for py in y0..y1 {
            let dy = py as f32 + 0.5 - cy;
            for px in x0..x1 {
                let dx = px as f32 + 0.5 - cx;
                let d = dx.hypot(dy) - r;
                if d < 0.75 {
                    let cov = (0.5 - d).clamp(0.0, 1.0);
                    self.blend_px(px, py, col, cov);
                }
            }
        }
    }

    fn draw_line_aa(
        &mut self,
        x0_dip: f32,
        y0_dip: f32,
        x1_dip: f32,
        y1_dip: f32,
        col: D2D1_COLOR_F,
        width_dip: f32,
    ) {
        let s = self.dpi / 96.0;
        let ax = x0_dip * s;
        let ay = y0_dip * s;
        let bx = x1_dip * s;
        let by = y1_dip * s;
        let half_w = (width_dip * s * 0.5).max(0.4);
        let pad = half_w + 1.5;
        let min_x = (ax.min(bx) - pad).floor().max(0.0) as i32;
        let max_x = (ax.max(bx) + pad).ceil().min(self.width_px as f32) as i32;
        let min_y = (ay.min(by) - pad).floor().max(0.0) as i32;
        let max_y = (ay.max(by) + pad).ceil().min(self.height_px as f32) as i32;
        let abx = bx - ax;
        let aby = by - ay;
        let len2 = abx * abx + aby * aby;
        for py in min_y..max_y {
            let fy = py as f32 + 0.5;
            for px in min_x..max_x {
                let fx = px as f32 + 0.5;
                let t = if len2 > 1e-6 {
                    (((fx - ax) * abx + (fy - ay) * aby) / len2).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let dx = fx - (ax + abx * t);
                let dy = fy - (ay + aby * t);
                let d = dx.hypot(dy) - half_w;
                if d < 0.75 {
                    let cov = (0.5 - d).clamp(0.0, 1.0);
                    self.blend_px(px, py, col, cov);
                }
            }
        }
    }

    fn draw_area_series(
        &mut self,
        pts: &[(f32, f32)],
        y_base_dip: f32,
        y_top_dip: f32,
        line_col: D2D1_COLOR_F,
        stroke_dip: f32,
        fill_alpha: f32,
    ) {
        if pts.len() < 2 {
            return;
        }
        let s = self.dpi / 96.0;
        if fill_alpha > 0.0 {
            let yb = y_base_dip * s;
            let yt = y_top_dip * s;
            let inv_span = 1.0 / (yb - yt).max(1.0);
            let x0 = (pts[0].0 * s).floor().max(0.0) as i32;
            let x1 = (pts[pts.len() - 1].0 * s).ceil().min(self.width_px as f32) as i32;
            let y0 = yt.floor().max(0.0) as i32;
            let y1 = yb.ceil().min(self.height_px as f32) as i32;
            let mut seg = 0usize;
            for px in x0..x1 {
                let fx = px as f32 + 0.5;
                while seg + 2 < pts.len() && pts[seg + 1].0 * s < fx {
                    seg += 1;
                }
                let ax = pts[seg].0 * s;
                let ay = pts[seg].1 * s;
                let bx = pts[seg + 1].0 * s;
                let by = pts[seg + 1].1 * s;
                let t = if (bx - ax).abs() > 1e-4 {
                    ((fx - ax) / (bx - ax)).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let curve_y = ay + (by - ay) * t;
                for py in y0..y1 {
                    let fy = py as f32 + 0.5;
                    if fy >= curve_y - 0.5 && fy <= yb {
                        let edge = (fy - curve_y + 0.5).clamp(0.0, 1.0);
                        let grad = (1.0 - ((fy - yt) * inv_span).clamp(0.0, 1.0)) * fill_alpha;
                        self.blend_px(px, py, with_alpha(line_col, grad), edge);
                    }
                }
            }
        }
        for seg in pts.windows(2) {
            self.draw_line_aa(seg[0].0, seg[0].1, seg[1].0, seg[1].1, line_col, stroke_dip);
        }
    }

    /// Exact analytical circular track + rounded-cap clockwise arc gauge (12 o'clock start).
    #[allow(clippy::too_many_arguments)]
    fn draw_ring_gauge(
        &mut self,
        cx_dip: f32,
        cy_dip: f32,
        r_dip: f32,
        stroke_dip: f32,
        pct: f32,
        track_col: D2D1_COLOR_F,
        arc_col: D2D1_COLOR_F,
    ) {
        let s = self.dpi / 96.0;
        let cx = cx_dip * s;
        let cy = cy_dip * s;
        let r = r_dip * s;
        let half_sw = (stroke_dip * s * 0.5).max(0.5);
        let pad = r + half_sw + 1.5;
        let x0 = (cx - pad).floor().max(0.0) as i32;
        let y0 = (cy - pad).floor().max(0.0) as i32;
        let x1 = (cx + pad).ceil().min(self.width_px as f32) as i32;
        let y1 = (cy + pad).ceil().min(self.height_px as f32) as i32;

        let frac = (pct / 100.0).clamp(0.0, 1.0);
        let sweep = frac * 2.0 * PI;
        let cap0_x = cx;
        let cap0_y = cy - r;
        let cap1_x = cx + r * sweep.sin();
        let cap1_y = cy - r * sweep.cos();

        for py in y0..y1 {
            let fy = py as f32 + 0.5;
            let dy = fy - cy;
            for px in x0..x1 {
                let fx = px as f32 + 0.5;
                let dx = fx - cx;
                let dist_c = dx.hypot(dy);
                let d_ring = (dist_c - r).abs() - half_sw;
                if d_ring < 0.75 {
                    let track_cov = (0.5 - d_ring).clamp(0.0, 1.0);
                    self.blend_px(px, py, track_col, track_cov);
                }
                if frac > 0.004 {
                    let d_arc = if frac >= 0.996 {
                        d_ring
                    } else {
                        // Clockwise angle from 12 o'clock (0..2*PI).
                        let ang = (dy.atan2(dx) + PI * 0.5).rem_euclid(2.0 * PI);
                        let d_cap0 = (fx - cap0_x).hypot(fy - cap0_y) - half_sw;
                        let d_cap1 = (fx - cap1_x).hypot(fy - cap1_y) - half_sw;
                        let d_caps = d_cap0.min(d_cap1);
                        if ang <= sweep {
                            d_ring.min(d_caps)
                        } else {
                            d_caps
                        }
                    };
                    if d_arc < 0.75 {
                        let cov = (0.5 - d_arc).clamp(0.0, 1.0);
                        self.blend_px(px, py, arc_col, cov);
                    }
                }
            }
        }
    }

    /// Renders grayscale-antialiased text at 2× supersampling via GDI `ExtTextOutW` into the
    /// scratch mask DIB and 2×2 box-downsamples coverage into the premultiplied BGRA surface.
    #[allow(clippy::too_many_arguments)]
    fn draw_text_2x(
        &mut self,
        text: &str,
        is_num: bool,
        x_dip: f32,
        y_dip: f32,
        w_dip: f32,
        h_dip: f32,
        col: D2D1_COLOR_F,
        is_dark_bg: bool,
    ) {
        if text.is_empty() || w_dip <= 0.0 || h_dip <= 0.0 {
            return;
        }
        let s2 = (self.dpi / 96.0) * 2.0;
        let bx0 = ((x_dip * s2).floor() as i32).clamp(0, self.text_w);
        let by0 = ((y_dip * s2).floor() as i32).clamp(0, self.text_h);
        let bx1 = (((x_dip + w_dip) * s2).ceil() as i32).clamp(bx0, self.text_w);
        let by1 = (((y_dip + h_dip) * s2).ceil() as i32).clamp(by0, self.text_h);
        if bx1 <= bx0 || by1 <= by0 {
            return;
        }
        let hf = if is_num { self.font_num_2x } else { self.font_tok_2x };
        let clip_rc = RECT {
            left: bx0,
            top: by0,
            right: bx1,
            bottom: by1,
        };
        with_pill_utf16(text, |wide| unsafe {
            let prev = SelectObject(self.text_dc, hf);
            let mut sz = SIZE::default();
            let _ = GetTextExtentPoint32W(self.text_dc, wide, &mut sz);
            let ty2 = (y_dip * s2 + ((h_dip * s2) - sz.cy as f32) * 0.5).round() as i32;
            let tx2 = (x_dip * s2).round() as i32;
            let _ = ExtTextOutW(
                self.text_dc,
                tx2,
                ty2,
                ETO_OPAQUE | ETO_CLIPPED,
                Some(&clip_rc),
                PCWSTR(wide.as_ptr()),
                wide.len() as u32,
                None,
            );
            let _ = SelectObject(self.text_dc, prev);
            let _ = GdiFlush();
        });

        let dx0 = (bx0 / 2).clamp(0, self.width_px);
        let dy0 = (by0 / 2).clamp(0, self.height_px);
        let dx1 = ((bx1 + 1) / 2).clamp(dx0, self.width_px);
        let dy1 = ((by1 + 1) / 2).clamp(dy0, self.height_px);
        let gamma = if is_dark_bg { 0.86_f32 } else { 0.92_f32 };
        let tw = self.text_w as usize;
        for py in dy0..dy1 {
            let sy0 = (py * 2).min(self.text_h - 1) as usize;
            let sy1 = (py * 2 + 1).min(self.text_h - 1) as usize;
            for px in dx0..dx1 {
                let sx0 = (px * 2).min(self.text_w - 1) as usize;
                let sx1 = (px * 2 + 1).min(self.text_w - 1) as usize;
                let sum = unsafe {
                    ((*self.text_bits.add(sy0 * tw + sx0)) & 0xFF)
                        + ((*self.text_bits.add(sy0 * tw + sx1)) & 0xFF)
                        + ((*self.text_bits.add(sy1 * tw + sx0)) & 0xFF)
                        + ((*self.text_bits.add(sy1 * tw + sx1)) & 0xFF)
                };
                if sum > 0 {
                    let cov = (sum as f32 * (1.0 / 1020.0)).powf(gamma);
                    self.blend_px(px, py, col, cov);
                }
            }
        }
    }

    fn present_to_layered(&self, hwnd: HWND, x: i32, y: i32) {
        let dst_pt = POINT { x, y };
        let sz = SIZE {
            cx: self.width_px,
            cy: self.height_px,
        };
        let src_pt = POINT { x: 0, y: 0 };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        unsafe {
            let _ = UpdateLayeredWindow(
                hwnd,
                HDC::default(),
                Some(&dst_pt),
                Some(&sz),
                self.dc,
                Some(&src_pt),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            );
        }
    }
}

impl Drop for CpuPillSurface {
    fn drop(&mut self) {
        unsafe {
            if !self.font_tok_2x.0.is_null() {
                let _ = DeleteObject(self.font_tok_2x);
            }
            if !self.font_num_2x.0.is_null() {
                let _ = DeleteObject(self.font_num_2x);
            }
            let _ = SelectObject(self.text_dc, self.text_old);
            let _ = DeleteObject(self.text_bmp);
            let _ = DeleteDC(self.text_dc);
            let _ = SelectObject(self.dc, self.old_obj);
            let _ = DeleteObject(self.bmp);
            let _ = DeleteDC(self.dc);
        }
    }
}

pub struct PillRenderer {
    surface: Option<CpuPillSurface>,
    pos_cache_key: Option<(usize, DockAnchor, Option<(i32, i32)>, i32, i32, i32)>,
    cached_pos: (i32, i32),
    flyout_pos_cache: Option<(RECT, i32, i32, i32, (i32, i32))>,
    seg_width_cache: Vec<((String, i32), f32)>,
    cached_seg_key: Option<PillSegCacheKey>,
    cached_today_key: String,
    cached_segs: Vec<PillTokenSeg>,
    cached_health_sev: AlertSeverity,
    cached_segs_w: f32,
    cached_segs_gen: u64,
    last_render_key: Option<PillRenderKey>,
}

impl PillRenderer {
    pub fn new() -> Self {
        Self {
            surface: None,
            pos_cache_key: None,
            cached_pos: (0, 0),
            flyout_pos_cache: None,
            seg_width_cache: Vec::new(),
            cached_seg_key: None,
            cached_today_key: String::new(),
            cached_segs: Vec::new(),
            cached_health_sev: AlertSeverity::Normal,
            cached_segs_w: 0.0,
            cached_segs_gen: 0,
            last_render_key: None,
        }
    }

    pub fn invalidate_position(&mut self) {
        self.pos_cache_key = None;
        self.flyout_pos_cache = None;
    }

    pub fn invalidate_render(&mut self) {
        self.last_render_key = None;
        self.cached_seg_key = None;
    }

    /// Releases the software Direct2D DC render target + backing DIB + text-width/segment caches
    /// when the pill is hidden or idle in tray-hover mode. Returns `true` if a surface was held.
    pub fn release_surface(&mut self) -> bool {
        let had = self.surface.take().is_some();
        self.last_render_key = None;
        self.cached_seg_key = None;
        self.cached_today_key.clear();
        self.cached_today_key.shrink_to_fit();
        self.cached_segs.clear();
        self.cached_segs.shrink_to_fit();
        self.cached_health_sev = AlertSeverity::Normal;
        self.cached_segs_w = 0.0;
        self.seg_width_cache.clear();
        self.seg_width_cache.shrink_to_fit();
        had
    }

    pub fn size_px(&self) -> (i32, i32) {
        self.surface.as_ref().map(|s| s.size_px()).unwrap_or((1, 1))
    }

    pub fn shadow_px(&self) -> i32 {
        let scale = self.surface.as_ref().map(|s| s.dpi() / 96.0).unwrap_or(1.0);
        (SHADOW_PAD * scale).round() as i32
    }

    fn measure_seg_width_with(
        cache: &mut Vec<((String, i32), f32)>,
        text: &str,
        dpi_i: i32,
        min_w: f32,
        measure_fn: &mut impl FnMut(&str) -> f32,
    ) -> f32 {
        if let Some((_, cached)) = cache
            .iter()
            .find(|((k, d), _)| *d == dpi_i && k.as_str() == text)
        {
            return cached.max(min_w) + 2.0;
        }
        let measured = measure_fn(text);
        if cache.len() >= 64 {
            cache.clear();
        }
        cache.push(((text.to_string(), dpi_i), measured));
        measured.max(min_w) + 2.0
    }

    /// Refreshes cached formatted token segments only when `snapshot_gen`, `pill_items`,
    /// `light_theme`, `dpi_i`, `today_key`, or the quota staleness minute changes.
    /// Returns `true` if segments were rebuilt (cache miss) and `false` on the zero-alloc fast path.
    #[allow(clippy::too_many_arguments)]
    fn ensure_token_segs_with(
        &mut self,
        snapshot_gen: u64,
        items: u32,
        has_sys: bool,
        light_theme: bool,
        dpi_i: i32,
        today_key: &str,
        snapshot: &ScanSnapshot,
        mut measure_fn: impl FnMut(&str) -> f32,
    ) -> bool {
        let show_quota = (items & PILL_ITEM_QUOTA) != 0;
        let need_clock = snapshot.active_health.is_some()
            || (show_quota
                && (snapshot.statusline.is_some() || !snapshot.quota_providers.is_empty()));
        let now_utc = need_clock.then(Utc::now);
        let quota_minute_bucket = if show_quota
            && (snapshot.statusline.is_some() || !snapshot.quota_providers.is_empty())
        {
            now_utc.map(|t| t.timestamp() / 60).unwrap_or(0)
        } else {
            0
        };
        let health_bucket = match (snapshot.active_health.as_ref(), now_utc) {
            (Some(h), Some(now_t)) => h.active_ttl_bucket(now_t),
            _ => 0,
        };
        let seg_key = PillSegCacheKey {
            snapshot_gen,
            pill_items: items,
            light_theme,
            dpi_i,
            quota_minute_bucket,
            health_bucket,
        };
        if self.cached_seg_key == Some(seg_key) && self.cached_today_key == today_key {
            return false;
        }

        let theme = theme_for(light_theme);
        let today_c: TokenCounts = snapshot
            .agg
            .by_day
            .get(today_key)
            .copied()
            .unwrap_or_default();

        let health_eval: Option<HealthAssessment> = match (snapshot.active_health.as_ref(), now_utc) {
            (Some(h), Some(now_t)) => Some(h.evaluate_live(now_t)),
            _ => None,
        };

        let mut segs: Vec<PillTokenSeg> = Vec::with_capacity(7);
        let mut health_sev = health_eval.map_or(AlertSeverity::Normal, |e| e.severity);

        if (items & PILL_ITEM_TOTAL) != 0 {
            let text = fmt_compact(today_c.total_tokens());
            let width =
                Self::measure_seg_width_with(&mut self.seg_width_cache, &text, dpi_i, 16.0, &mut measure_fn);
            segs.push(PillTokenSeg {
                text,
                width,
                color: theme.text,
                color_tag: SEG_COL_TEXT,
            });
        }
        if (items & PILL_ITEM_COST) != 0 {
            let text = fmt_cost_compact(&today_c.cost, today_c.calls);
            let width =
                Self::measure_seg_width_with(&mut self.seg_width_cache, &text, dpi_i, 24.0, &mut measure_fn);
            let day_sev = if snapshot.budget.daily_usd > 0.0 {
                snapshot
                    .budget
                    .classify_usage_pct((today_c.cost.total_usd() / snapshot.budget.daily_usd) * 100.0)
            } else {
                AlertSeverity::Normal
            };
            let (color, color_tag) = match day_sev {
                AlertSeverity::Critical => (theme.danger, SEG_COL_DANGER),
                AlertSeverity::Warn => (theme.warn, SEG_COL_WARN),
                AlertSeverity::Normal => {
                    if segs.is_empty() {
                        (theme.text, SEG_COL_TEXT)
                    } else {
                        (theme.output, SEG_COL_OUTPUT)
                    }
                }
            };
            segs.push(PillTokenSeg {
                text,
                width,
                color,
                color_tag,
            });
        }
        if show_quota {
            let model_hint = snapshot.active_antigravity_model_hint();
            let official_seg = now_utc.and_then(|now_t| {
                let picked = select_primary_provider_bucket(
                    &snapshot.quota_providers,
                    snapshot.preferred_quota_provider(),
                    model_hint,
                    now_t,
                )
                .map(|(_, b)| b)
                .or_else(|| {
                    snapshot
                        .statusline
                        .as_ref()
                        .filter(|s| s.provenance(now_t) != QuotaProvenance::LocalEstimate)
                        .and_then(|sl| sl.primary_bucket(model_hint))
                });
                picked
                    .and_then(|b| b.effective_remaining_pct().map(|rp| (rp, b.is_projected())))
                    .map(|(rem_pct, is_proj)| {
                        let sev = snapshot.budget.classify_quota_remaining(rem_pct);
                        let (c, tag) = match sev {
                            AlertSeverity::Critical => (theme.danger, SEG_COL_DANGER),
                            AlertSeverity::Warn => (theme.warn, SEG_COL_WARN),
                            AlertSeverity::Normal => (theme.sage, SEG_COL_SAGE),
                        };
                        let txt = if is_proj {
                            format!("Q ~{:.0}%", rem_pct)
                        } else {
                            format!("Q {:.0}%", rem_pct)
                        };
                        (txt, c, tag)
                    })
            });
            // Only show the official quota segment when `/statusline` reports active buckets;
            // fall back to a quiet `Q --` placeholder only if it is the sole enabled pill item.
            let maybe_seg = official_seg.or_else(|| {
                let only_quota_enabled = (items & !PILL_ITEM_QUOTA) == 0 && !has_sys;
                only_quota_enabled.then(|| ("Q --".to_string(), theme.muted, SEG_COL_MUTED))
            });
            if let Some((text, color, color_tag)) = maybe_seg {
                let width = Self::measure_seg_width_with(
                    &mut self.seg_width_cache,
                    &text,
                    dpi_i,
                    28.0,
                    &mut measure_fn,
                );
                segs.push(PillTokenSeg {
                    text,
                    width,
                    color,
                    color_tag,
                });
            }
        }
        if (items & PILL_ITEM_NON_CACHED) != 0 {
            let text = format!("Δ{}", fmt_compact(today_c.non_cached_tokens()));
            let width =
                Self::measure_seg_width_with(&mut self.seg_width_cache, &text, dpi_i, 20.0, &mut measure_fn);
            let (color, color_tag) = if segs.is_empty() {
                (theme.text, SEG_COL_TEXT)
            } else {
                (theme.sub, SEG_COL_SUB)
            };
            segs.push(PillTokenSeg {
                text,
                width,
                color,
                color_tag,
            });
        }
        if (items & PILL_ITEM_CACHE_HIT) != 0 {
            let text = if today_c.total_input() > 0 {
                format!("{:.1}%", today_c.cache_hit_rate())
            } else {
                "--%".to_string()
            };
            let width =
                Self::measure_seg_width_with(&mut self.seg_width_cache, &text, dpi_i, 26.0, &mut measure_fn);
            let (color, color_tag) = pill_hit_color(theme, &today_c);
            segs.push(PillTokenSeg {
                text,
                width,
                color,
                color_tag,
            });
        }
        if (items & PILL_ITEM_ACTIVE_CTX) != 0 {
            let ctx = snapshot
                .active_health
                .as_ref()
                .map(|h| h.latest_context)
                .or_else(|| snapshot.sessions.first().map(|s| s.latest_context()))
                .unwrap_or(0);
            if ctx >= 400_000 {
                health_sev = health_sev.max(AlertSeverity::Warn);
            }
            let text = format!("C {}", fmt_compact(ctx));
            let width =
                Self::measure_seg_width_with(&mut self.seg_width_cache, &text, dpi_i, 24.0, &mut measure_fn);
            let (color, color_tag) = match health_sev {
                AlertSeverity::Critical => (theme.danger, SEG_COL_DANGER),
                AlertSeverity::Warn => (theme.warn, SEG_COL_WARN),
                AlertSeverity::Normal => {
                    if segs.is_empty() {
                        (theme.text, SEG_COL_TEXT)
                    } else {
                        (theme.sub, SEG_COL_SUB)
                    }
                }
            };
            segs.push(PillTokenSeg {
                text,
                width,
                color,
                color_tag,
            });
        }
        // Restrained active-session avalanche guard badge (ONLY appears when Warn/Critical!)
        if let Some(badge) = health_eval.as_ref().and_then(HealthAssessment::pill_badge_text) {
            let width = Self::measure_seg_width_with(
                &mut self.seg_width_cache,
                &badge,
                dpi_i,
                34.0,
                &mut measure_fn,
            );
            let (color, color_tag) = if health_sev == AlertSeverity::Critical {
                (theme.danger, SEG_COL_DANGER)
            } else {
                (theme.warn, SEG_COL_WARN)
            };
            segs.push(PillTokenSeg {
                text: badge,
                width,
                color,
                color_tag,
            });
        }

        let mut segs_w = 0.0_f32;
        for (i, seg) in segs.iter().enumerate() {
            if i > 0 {
                segs_w += 12.0; // Subtle dot separator
            }
            segs_w += seg.width;
        }

        let prev_theme_dpi = self.cached_seg_key.map(|k| (k.light_theme, k.dpi_i));
        let visual_changed = self.cached_seg_key.is_none()
            || prev_theme_dpi != Some((light_theme, dpi_i))
            || self.cached_health_sev != health_sev
            || !segs_visually_equal(&self.cached_segs, &segs);
        if visual_changed {
            self.cached_segs_gen = self.cached_segs_gen.wrapping_add(1);
        }
        self.cached_segs = segs;
        self.cached_health_sev = health_sev;
        self.cached_segs_w = segs_w;
        self.cached_seg_key = Some(seg_key);
        if self.cached_today_key != today_key {
            self.cached_today_key.clear();
            self.cached_today_key.push_str(today_key);
        }
        true
    }

    #[allow(clippy::too_many_arguments)]
    fn build_render_key(
        &self,
        dpi_i: i32,
        win_pos: (i32, i32),
        px_size: (i32, i32),
        light_theme: bool,
        hovered: bool,
        dash_open: bool,
        recent_activity: bool,
        top_peek_collapsed: bool,
        max_severity: AlertSeverity,
        items: u32,
        show_cpu: bool,
        show_ram: bool,
        telemetry: &SystemTelemetry,
    ) -> PillRenderKey {
        let tel = telemetry.latest;
        let (cpu_pct_round, cpu_band, cpu_spark_len, cpu_spark_quant) = if show_cpu && !top_peek_collapsed {
            let mut q = [0u8; 16];
            let hist_len = telemetry.history.len();
            let q_len = if hist_len >= 2 {
                let n = hist_len.min(16);
                let start = hist_len - n;
                for (i, s) in telemetry.history.iter().skip(start).take(n).enumerate() {
                    q[i] = quantize_spark_y(s.cpu_pct);
                }
                n as u8
            } else {
                q[0] = quantize_spark_y(tel.cpu_pct);
                1
            };
            (
                Some(tel.cpu_pct.clamp(0.0, 100.0).round() as u8),
                cpu_color_band(tel.cpu_pct),
                q_len,
                q,
            )
        } else {
            (None, 0, 0, [0u8; 16])
        };
        let (ram_pct_round, ram_band) = if show_ram && !top_peek_collapsed {
            (
                Some(tel.mem_pct.clamp(0.0, 100.0).round() as u8),
                ram_color_band(tel.mem_pct),
            )
        } else {
            (None, 0)
        };

        PillRenderKey {
            dpi_i,
            win_pos,
            px_size,
            light_theme,
            hovered,
            dash_open,
            recent_activity,
            health_sev: severity_to_u8(self.cached_health_sev),
            top_peek_collapsed,
            alert_severity: severity_to_u8(max_severity),
            pill_items: if top_peek_collapsed { 0 } else { items },
            segs_gen: if top_peek_collapsed { 0 } else { self.cached_segs_gen },
            cpu_pct_round,
            cpu_band,
            cpu_spark_len,
            cpu_spark_quant,
            ram_pct_round,
            ram_band,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn render(
        &mut self,
        hwnd: HWND,
        dpi: f32,
        monitor_index: usize,
        dock_anchor: DockAnchor,
        custom_pos: Option<(i32, i32)>,
        flyout_anchor: Option<RECT>,
        top_peek_collapsed: bool,
        light_theme: bool,
        hovered: bool,
        dash_open: bool,
        recent_activity: bool,
        pill_items: u32,
        today_key: &str,
        max_severity: AlertSeverity,
        snapshot_gen: u64,
        snapshot: &ScanSnapshot,
        telemetry: &SystemTelemetry,
    ) -> Result<(i32, i32)> {
        let scale = dpi / 96.0;
        let dpi_i = dpi.round() as i32;
        let theme = theme_for(light_theme);
        let items = {
            let m = pill_items & PILL_ITEMS_ALL_MASK;
            if m != 0 { m } else { PILL_ITEMS_DEFAULT }
        };

        let show_cpu = (items & PILL_ITEM_CPU) != 0;
        let show_ram = (items & PILL_ITEM_RAM) != 0;
        let has_sys = show_cpu || show_ram;

        // Ensure a lightweight GDI font/DC exists before measuring pill text segments (0 D2D/DWrite).
        if self.surface.is_none() {
            self.surface = Some(CpuPillSurface::new(16, 16, dpi)?);
        } else if let Some(s) = &mut self.surface {
            s.ensure_fonts(dpi);
        }
        let surface_opt = self.surface.take();
        self.ensure_token_segs_with(
            snapshot_gen,
            items,
            has_sys,
            light_theme,
            dpi_i,
            today_key,
            snapshot,
            |text| {
                surface_opt
                    .as_ref()
                    .map(|s| s.measure_text_dip(text, false, dpi))
                    .unwrap_or_else(|| (text.chars().count() as f32 * 7.2).ceil())
            },
        );
        self.surface = surface_opt;

        let mut content_w = 23.0 + self.cached_segs_w; // Left dot zone + cached token segments
        if !self.cached_segs.is_empty() && has_sys {
            content_w += 14.0; // Hairline vertical divider
        }
        if show_cpu {
            content_w += 63.0; // 28px sparkline + 5px gap + 30px %
        }
        if show_cpu && show_ram {
            content_w += 12.0; // Subtle dot separator
        }
        if show_ram {
            content_w += 47.0; // 13px ring + 4px gap + 30px %
        }
        content_w += 12.0; // Right padding

        let pw = content_w.max(68.0);
        let ph = PILL_H_STD;
        let dip_w = pw + SHADOW_PAD * 2.0;
        let dip_h = ph + SHADOW_PAD * 2.0;
        let exp_px_w = (dip_w * scale).round() as i32;
        let exp_px_h = (dip_h * scale).round() as i32;

        // Cache monitor placement (both docked and tray-hover flyout) so 1s ticks never re-enumerate monitors.
        let shadow_px = (SHADOW_PAD * scale).round() as i32;
        let exp_pos = if let Some(icon_rect) = flyout_anchor {
            if let Some((ir, w, h, d, pos)) = self.flyout_pos_cache {
                if ir == icon_rect && w == exp_px_w && h == exp_px_h && d == dpi_i {
                    pos
                } else {
                    let computed = compute_tray_flyout_pos(icon_rect, exp_px_w, exp_px_h, shadow_px, scale);
                    self.flyout_pos_cache = Some((icon_rect, exp_px_w, exp_px_h, dpi_i, computed));
                    computed
                }
            } else {
                let computed = compute_tray_flyout_pos(icon_rect, exp_px_w, exp_px_h, shadow_px, scale);
                self.flyout_pos_cache = Some((icon_rect, exp_px_w, exp_px_h, dpi_i, computed));
                computed
            }
        } else {
            let key = (monitor_index, dock_anchor, custom_pos, exp_px_w, exp_px_h, dpi_i);
            if self.pos_cache_key == Some(key) {
                self.cached_pos
            } else {
                let computed = if let Some((cx, cy)) = custom_pos {
                    if monitor_index_for_point(cx + exp_px_w / 2, cy + exp_px_h / 2).is_some() {
                        // Always clamp visible capsule inside that monitor's work area (never behind taskbar!)
                        clamp_pos_to_work_area(cx, cy, exp_px_w, exp_px_h, shadow_px)
                    } else {
                        let work = get_work_area(monitor_index);
                        compute_dock_pos(work, dock_anchor, exp_px_w, exp_px_h, shadow_px, scale)
                    }
                } else {
                    let work = get_work_area(monitor_index);
                    compute_dock_pos(work, dock_anchor, exp_px_w, exp_px_h, shadow_px, scale)
                };
                self.pos_cache_key = Some(key);
                self.cached_pos = computed;
                computed
            }
        };

        let peek_active = top_peek_collapsed && flyout_anchor.is_none();
        let (final_dip_w, final_dip_h, px_w, px_h, win_x, win_y) = if peek_active {
            let peek_w_dip = (pw * 0.56).clamp(76.0, 132.0);
            let peek_h_dip = 9.0_f32;
            let p_px_w = (peek_w_dip * scale).round().max(16.0) as i32;
            let p_px_h = (peek_h_dip * scale).round().max(6.0) as i32;
            let mon_idx = monitor_index_for_point(exp_pos.0 + exp_px_w / 2, exp_pos.1 + exp_px_h / 2)
                .unwrap_or(monitor_index);
            let work = get_work_area(mon_idx);
            let (px, py) = compute_top_peek_pos(work, exp_pos, exp_px_w, p_px_w, shadow_px);
            (peek_w_dip, peek_h_dip, p_px_w, p_px_h, px, py)
        } else {
            (dip_w, dip_h, exp_px_w, exp_px_h, exp_pos.0, exp_pos.1)
        };

        // Stack-only Copy dirty-check key: zero heap allocations when unchanged on 1s ticks.
        let render_key = self.build_render_key(
            dpi_i,
            (win_x, win_y),
            (px_w, px_h),
            light_theme,
            hovered,
            dash_open,
            recent_activity,
            peek_active,
            max_severity,
            items,
            show_cpu,
            show_ram,
            telemetry,
        );

        if self.surface.as_ref().is_some_and(|s| s.size_px() == (px_w, px_h))
            && self.last_render_key == Some(render_key)
        {
            return Ok((win_x, win_y));
        }

        if let Some(s) = &mut self.surface {
            s.resize(px_w, px_h, dpi)?;
        } else {
            self.surface = Some(CpuPillSurface::new(px_w, px_h, dpi)?);
        }

        let segs = &self.cached_segs;
        let health_sev = self.cached_health_sev;
        if let Some(surface) = &mut self.surface {
            if peek_active {
                draw_top_peek_strip_cpu(
                    surface,
                    theme,
                    final_dip_w,
                    final_dip_h,
                    recent_activity,
                    health_sev,
                    max_severity,
                );
            } else {
                draw_pill_capsule_cpu(
                    surface,
                    theme,
                    final_dip_w,
                    final_dip_h,
                    hovered,
                    dash_open,
                    recent_activity,
                    health_sev,
                    max_severity,
                    segs,
                    show_cpu,
                    show_ram,
                    telemetry,
                );
            }
            surface.present_to_layered(hwnd, win_x, win_y);
            self.last_render_key = Some(render_key);
        }
        Ok((win_x, win_y))
    }

    /// Renders a sample pill directly to an in-memory premultiplied BGRA buffer (no HWND needed)
    /// for unit-test invariant verification and visual PNG inspection.
    #[cfg(test)]
    pub fn render_to_bgra_for_test(
        &mut self,
        dpi: f32,
        light_theme: bool,
        hovered: bool,
        dash_open: bool,
        recent_activity: bool,
        pill_items: u32,
        today_key: &str,
        max_severity: AlertSeverity,
        snapshot_gen: u64,
        snapshot: &ScanSnapshot,
        telemetry: &SystemTelemetry,
    ) -> Result<(i32, i32, Vec<u8>)> {
        let scale = dpi / 96.0;
        let dpi_i = dpi.round() as i32;
        let theme = theme_for(light_theme);
        let items = {
            let m = pill_items & PILL_ITEMS_ALL_MASK;
            if m != 0 { m } else { PILL_ITEMS_DEFAULT }
        };
        let show_cpu = (items & PILL_ITEM_CPU) != 0;
        let show_ram = (items & PILL_ITEM_RAM) != 0;
        let has_sys = show_cpu || show_ram;

        if self.surface.is_none() {
            self.surface = Some(CpuPillSurface::new(16, 16, dpi)?);
        } else if let Some(s) = &mut self.surface {
            s.ensure_fonts(dpi);
        }
        let surface_opt = self.surface.take();
        self.ensure_token_segs_with(
            snapshot_gen,
            items,
            has_sys,
            light_theme,
            dpi_i,
            today_key,
            snapshot,
            |text| {
                surface_opt
                    .as_ref()
                    .map(|s| s.measure_text_dip(text, false, dpi))
                    .unwrap_or_else(|| (text.chars().count() as f32 * 7.2).ceil())
            },
        );
        self.surface = surface_opt;

        let mut content_w = 23.0 + self.cached_segs_w;
        if !self.cached_segs.is_empty() && has_sys {
            content_w += 14.0;
        }
        if show_cpu {
            content_w += 63.0;
        }
        if show_cpu && show_ram {
            content_w += 12.0;
        }
        if show_ram {
            content_w += 47.0;
        }
        content_w += 12.0;

        let pw = content_w.max(68.0);
        let ph = PILL_H_STD;
        let dip_w = pw + SHADOW_PAD * 2.0;
        let dip_h = ph + SHADOW_PAD * 2.0;
        let px_w = (dip_w * scale).round() as i32;
        let px_h = (dip_h * scale).round() as i32;
        if let Some(s) = &mut self.surface {
            s.resize(px_w, px_h, dpi)?;
        }
        let segs = &self.cached_segs;
        let health_sev = self.cached_health_sev;
        let surf = self.surface.as_mut().expect("surface");
        draw_pill_capsule_cpu(
            surf,
            theme,
            dip_w,
            dip_h,
            hovered,
            dash_open,
            recent_activity,
            health_sev,
            max_severity,
            segs,
            show_cpu,
            show_ram,
            telemetry,
        );
        let slice = unsafe {
            std::slice::from_raw_parts(surf.bits as *const u8, (px_w * px_h * 4) as usize)
        };
        Ok((px_w, px_h, slice.to_vec()))
    }
}

/// Draws the ultra-slim top-edge auto-hide peek strip (a restrained 4.2 DIP rounded pill tab
/// plus a 7 DIP invisible hover target band so bumping the monitor top edge expands smoothly).
fn draw_top_peek_strip_cpu(
    surf: &mut CpuPillSurface,
    theme: &Theme,
    dip_w: f32,
    dip_h: f32,
    recent_activity: bool,
    health_sev: AlertSeverity,
    alert_severity: AlertSeverity,
) {
    surf.clear_transparent();
    let hit_h = (dip_h - 1.5).max(5.0);
    surf.fill_hit_band(0.0, 0.0, dip_w, hit_h);

    let bar_x = 4.0;
    let bar_w = (dip_w - 8.0).max(24.0);
    let bar_h = 4.4_f32;
    let radius = bar_h * 0.5;

    surf.fill_round_rect_vgrad(bar_x, 0.0, bar_w, bar_h, radius, theme.pill_bg_top, theme.pill_bg_bot);
    surf.stroke_round_rect(
        bar_x + 0.4,
        0.2,
        bar_w - 0.8,
        bar_h - 0.5,
        (radius - 0.3).max(0.5),
        theme.pill_rim_hover,
        0.75,
    );

    let eff_sev = alert_severity.max(health_sev);
    let accent_col = if eff_sev == AlertSeverity::Critical {
        theme.danger
    } else if eff_sev == AlertSeverity::Warn {
        theme.warn
    } else if recent_activity {
        theme.accent
    } else {
        theme.sage
    };
    let ind_w = (bar_w * 0.34).clamp(18.0, 36.0);
    let ind_x = bar_x + (bar_w - ind_w) * 0.5;
    let ind_h = 2.0_f32;
    surf.fill_round_rect_vgrad(
        ind_x,
        1.1,
        ind_w,
        ind_h,
        ind_h * 0.5,
        accent_col,
        accent_col,
    );
}

#[allow(clippy::too_many_arguments)]
fn draw_pill_capsule_cpu(
    surf: &mut CpuPillSurface,
    theme: &Theme,
    dip_w: f32,
    dip_h: f32,
    hovered: bool,
    dash_open: bool,
    recent_activity: bool,
    health_sev: AlertSeverity,
    alert_severity: AlertSeverity,
    segs: &[PillTokenSeg],
    show_cpu: bool,
    show_ram: bool,
    telemetry: &SystemTelemetry,
) {
    surf.clear_transparent();

    let pw = dip_w - SHADOW_PAD * 2.0;
    let ph = dip_h - SHADOW_PAD * 2.0;
    let x = SHADOW_PAD;
    let y = SHADOW_PAD;
    let radius = ph * 0.5;

    // Smooth feathered ambient shadow (analytical SDF falloff — zero banding!)
    surf.fill_soft_shadow_round_rect(
        x,
        y + 2.2,
        pw,
        ph,
        radius,
        6.0,
        rgba(0, 0, 0, 0.24 * theme.shadow_alpha),
    );
    surf.fill_soft_shadow_round_rect(
        x,
        y + 1.0,
        pw,
        ph,
        radius,
        2.6,
        rgba(0, 0, 0, 0.16 * theme.shadow_alpha),
    );

    // Smooth neutral obsidian / warm paper capsule surface
    let (bg_t, bg_b) = if hovered {
        (theme.pill_bg_hover_top, theme.pill_bg_hover_bot)
    } else {
        (theme.pill_bg_top, theme.pill_bg_bot)
    };
    surf.fill_round_rect_vgrad(x, y, pw, ph, radius, bg_t, bg_b);

    // Ultra-crisp hairline rim (subtly tinted when hovered or dashboard is open)
    let rim = if hovered || dash_open {
        theme.pill_rim_hover
    } else {
        theme.pill_rim
    };
    surf.stroke_round_rect(x + 0.5, y + 0.5, pw - 1.0, ph - 1.0, radius - 0.5, rim, 0.9);

    let cy = y + ph * 0.5;
    let dot_x = x + 13.0;
    let eff_sev = alert_severity.max(health_sev);
    let dot_col = if eff_sev == AlertSeverity::Critical {
        theme.danger
    } else if eff_sev == AlertSeverity::Warn {
        theme.warn
    } else if recent_activity {
        theme.accent
    } else {
        theme.sage
    };
    if eff_sev != AlertSeverity::Normal || recent_activity || hovered || dash_open {
        surf.fill_circle(dot_x, cy, 5.0, with_alpha(dot_col, 0.24));
    }
    surf.fill_circle(dot_x, cy, 2.6, dot_col);

    let mut cur_x = x + 23.0;

    // Composable Token segments (Total / Non-Cached Δ / Cache Hit% / Active Ctx)
    for (i, seg) in segs.iter().enumerate() {
        if i > 0 {
            surf.fill_circle(cur_x + 6.0, cy, 1.2, theme.muted);
            cur_x += 12.0;
        }
        surf.draw_text_2x(&seg.text, false, cur_x, y, seg.width + 2.0, ph, seg.color, theme.is_dark);
        cur_x += seg.width;
    }

    let has_sys = show_cpu || show_ram;
    if !segs.is_empty() && has_sys {
        let div_x = cur_x + 7.0;
        surf.draw_line_aa(div_x, y + 8.0, div_x, y + ph - 8.0, theme.border, 1.0);
        cur_x += 14.0;
    }

    let tel = telemetry.latest;

    // Live 16-sample micro CPU sparkline + % (zero heap allocations)
    if show_cpu {
        let wave_l = cur_x;
        let wave_w = 28.0;
        let wave_t = y + 8.0;
        let wave_b = y + ph - 8.0;

        surf.draw_line_aa(wave_l, wave_b, wave_l + wave_w, wave_b, theme.grid, 0.8);
        let hist_len = telemetry.history.len();
        if hist_len >= 2 {
            let n = hist_len.min(16);
            let start = hist_len - n;
            let mut pts = [(0.0_f32, 0.0_f32); 16];
            let denom = (n - 1).max(1) as f32;
            for (i, s) in telemetry.history.iter().skip(start).take(n).enumerate() {
                let px = wave_l + (i as f32 / denom) * wave_w;
                let py = wave_b - (s.cpu_pct.clamp(0.0, 100.0) / 100.0) * (wave_b - wave_t);
                pts[i] = (px, py);
            }
            surf.draw_area_series(&pts[..n], wave_b, wave_t, theme.accent, 1.3, 0.22);
        } else {
            let py = wave_b - (tel.cpu_pct.clamp(0.0, 100.0) / 100.0) * (wave_b - wave_t);
            surf.draw_line_aa(wave_l, py, wave_l + wave_w, py, theme.accent, 1.3);
        }

        let cpu_col = load_color(theme, tel.cpu_pct, 60.0, 85.0);
        let mut cpu_buf = [0u8; 8];
        let cpu_str = fmt_pct_buf(tel.cpu_pct.clamp(0.0, 100.0).round() as u8, &mut cpu_buf);
        surf.draw_text_2x(cpu_str, true, wave_l + wave_w + 5.0, y, 30.0, ph, cpu_col, theme.is_dark);
        cur_x += 63.0;
    }

    if show_cpu && show_ram {
        surf.fill_circle(cur_x + 6.0, cy, 1.2, theme.muted);
        cur_x += 12.0;
    }

    // Crisp radial RAM ring gauge + %
    if show_ram {
        let ring_cx = cur_x + 6.5;
        let ram_col = if tel.mem_pct >= 85.0 {
            theme.danger
        } else if tel.mem_pct >= 72.0 {
            theme.warn
        } else {
            theme.ram
        };
        surf.draw_ring_gauge(ring_cx, cy, 5.5, 2.0, tel.mem_pct, theme.border, ram_col);
        let mut ram_buf = [0u8; 8];
        let ram_str = fmt_pct_buf(tel.mem_pct.clamp(0.0, 100.0).round() as u8, &mut ram_buf);
        surf.draw_text_2x(
            ram_str,
            true,
            cur_x + 17.0,
            y,
            30.0,
            ph,
            load_color(theme, tel.mem_pct, 75.0, 88.0),
            theme.is_dark,
        );
    }
}

type TooltipRenderSig = (i32, bool, u8, Vec<String>, (i32, i32));

/// Computes the layered window `(win_x, win_y)` for the hover tooltip anchored above (or below when
/// top-docked) `pill_pos` / `pill_size_px`, strictly clamped inside the pill's own monitor `work`
/// area so the tooltip never clips off-screen or jumps to an adjacent monitor.
#[allow(clippy::too_many_arguments)]
pub fn compute_tooltip_pos_in_work_area(
    work: RECT,
    pill_pos: (i32, i32),
    pill_size_px: (i32, i32),
    pill_shadow_px: i32,
    tip_px_w: i32,
    tip_px_h: i32,
    tip_shadow_px: i32,
    scale: f32,
) -> (i32, i32) {
    let margin = (4.0 * scale).round().max(2.0) as i32;
    let gap_px = (6.0 * scale).round().max(4.0) as i32;
    let pill_cx = pill_pos.0 + pill_size_px.0 / 2;
    let pill_vis_top = pill_pos.1 + pill_shadow_px;
    let pill_vis_bot = pill_pos.1 + pill_size_px.1 - pill_shadow_px;
    let tip_vis_h = (tip_px_h - tip_shadow_px * 2).max(1);

    let cand_x = pill_cx - tip_px_w / 2;
    let above_y = pill_vis_top - gap_px - tip_vis_h - tip_shadow_px;
    let below_y = pill_vis_bot + gap_px - tip_shadow_px;
    let fits_above = above_y + tip_shadow_px >= work.top + margin;
    let fits_below = below_y + tip_px_h - tip_shadow_px <= work.bottom - margin;
    let cand_y = if fits_above {
        above_y
    } else if fits_below {
        below_y
    } else {
        // Pick whichever side has more room inside `work`.
        let space_above = pill_vis_top - work.top;
        let space_below = work.bottom - pill_vis_bot;
        if space_above >= space_below {
            above_y
        } else {
            below_y
        }
    };

    let min_x = work.left - tip_shadow_px + margin;
    let max_x = (work.right - tip_px_w + tip_shadow_px - margin).max(min_x);
    let min_y = work.top - tip_shadow_px + margin;
    let max_y = (work.bottom - tip_px_h + tip_shadow_px - margin).max(min_y);
    (cand_x.clamp(min_x, max_x), cand_y.clamp(min_y, max_y))
}

fn ellipsize_tooltip_line(
    surf: &CpuPillSurface,
    text: &str,
    is_num: bool,
    dpi: f32,
    max_dip: f32,
) -> String {
    if surf.measure_text_dip(text, is_num, dpi) <= max_dip {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    if chars.is_empty() {
        return String::new();
    }
    let mut lo = 0usize;
    let mut hi = chars.len();
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        let mut cand: String = chars[..mid].iter().collect();
        cand.push('…');
        if surf.measure_text_dip(&cand, is_num, dpi) <= max_dip {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    let mut out: String = chars[..lo].iter().collect();
    out.push('…');
    out
}

/// Zero-D2D / zero-idle-RAM floating tooltip renderer for the active-session avalanche guard radar.
/// Lazily allocates its GDI DIB only while the user hovers an alerted pill, and releases it on hide.
pub struct PillTooltipRenderer {
    surface: Option<CpuPillSurface>,
    last_sig: Option<TooltipRenderSig>,
}

impl PillTooltipRenderer {
    pub fn new() -> Self {
        Self {
            surface: None,
            last_sig: None,
        }
    }

    pub fn release_surface(&mut self) -> bool {
        self.last_sig = None;
        self.surface.take().is_some()
    }

    /// Renders `lines` to `hwnd` anchored neatly above (or below, if top-docked) `pill_pos` / `pill_size_px`,
    /// clamped inside the pill's own monitor work area.
    #[allow(clippy::too_many_arguments)]
    pub fn render(
        &mut self,
        hwnd: HWND,
        dpi: f32,
        light_theme: bool,
        severity: AlertSeverity,
        lines: &[String],
        pill_pos: (i32, i32),
        pill_size_px: (i32, i32),
        pill_shadow_px: i32,
        monitor_index: usize,
    ) -> Result<()> {
        if lines.is_empty() {
            return Ok(());
        }
        let scale = (dpi / 96.0).max(0.5);
        let dpi_i = dpi.round() as i32;
        if self.surface.is_none() {
            self.surface = Some(CpuPillSurface::new_with_family(32, 32, dpi, true)?);
        } else if let Some(s) = &mut self.surface {
            s.ensure_fonts(dpi);
        }

        let pill_cx = pill_pos.0 + pill_size_px.0 / 2;
        let mon_idx = monitor_index_for_point(pill_cx, pill_pos.1 + pill_size_px.1 / 2)
            .unwrap_or(monitor_index);
        let work = get_work_area(mon_idx);
        let work_w_dip = ((work.right - work.left).max(260) as f32 / scale - 24.0).max(220.0);
        let max_box_w = 480.0_f32.min(work_w_dip);

        let max_line_dip = self
            .surface
            .as_ref()
            .map(|s| {
                lines
                    .iter()
                    .enumerate()
                    .map(|(i, line)| s.measure_text_dip(line, i > 0, dpi))
                    .fold(180.0_f32, f32::max)
            })
            .unwrap_or(280.0);

        let pad_x = 12.0_f32;
        let pad_y = 9.0_f32;
        let line_h = 17.0_f32;
        let box_w = (max_line_dip + pad_x * 2.0 + 8.0).clamp(210.0, max_box_w);
        let box_h = pad_y * 2.0 + (lines.len() as f32) * line_h;
        let dip_w = box_w + SHADOW_PAD * 2.0;
        let dip_h = box_h + SHADOW_PAD * 2.0;
        let px_w = (dip_w * scale).round().max(32.0) as i32;
        let px_h = (dip_h * scale).round().max(32.0) as i32;
        let sh_px = (SHADOW_PAD * scale).round() as i32;

        let (win_x, win_y) = compute_tooltip_pos_in_work_area(
            work,
            pill_pos,
            pill_size_px,
            pill_shadow_px,
            px_w,
            px_h,
            sh_px,
            scale,
        );

        let sig = (dpi_i, light_theme, severity_to_u8(severity), lines.to_vec(), (win_x, win_y));
        if self.surface.as_ref().is_some_and(|s| s.size_px() == (px_w, px_h))
            && self.last_sig.as_ref() == Some(&sig)
        {
            return Ok(());
        }

        if let Some(surf) = &mut self.surface {
            surf.resize(px_w, px_h, dpi)?;
            draw_pill_tooltip_cpu(surf, theme_for(light_theme), dip_w, dip_h, dpi, severity, lines);
            surf.present_to_layered(hwnd, win_x, win_y);
            self.last_sig = Some(sig);
        }
        Ok(())
    }

    #[cfg(test)]
    pub fn render_to_bgra_for_test(
        &mut self,
        dpi: f32,
        light_theme: bool,
        severity: AlertSeverity,
        lines: &[String],
    ) -> Result<(i32, i32, Vec<u8>)> {
        let scale = (dpi / 96.0).max(0.5);
        if self.surface.is_none() {
            self.surface = Some(CpuPillSurface::new_with_family(32, 32, dpi, true)?);
        } else if let Some(s) = &mut self.surface {
            s.ensure_fonts(dpi);
        }
        let max_line_dip = self
            .surface
            .as_ref()
            .map(|s| {
                lines
                    .iter()
                    .enumerate()
                    .map(|(i, line)| s.measure_text_dip(line, i > 0, dpi))
                    .fold(180.0_f32, f32::max)
            })
            .unwrap_or(280.0);
        let box_w = (max_line_dip + 32.0).clamp(210.0, 480.0);
        let box_h = 18.0 + (lines.len() as f32) * 17.0;
        let dip_w = box_w + SHADOW_PAD * 2.0;
        let dip_h = box_h + SHADOW_PAD * 2.0;
        let px_w = (dip_w * scale).round().max(32.0) as i32;
        let px_h = (dip_h * scale).round().max(32.0) as i32;
        let surf = self.surface.as_mut().expect("tooltip surface");
        surf.resize(px_w, px_h, dpi)?;
        draw_pill_tooltip_cpu(surf, theme_for(light_theme), dip_w, dip_h, dpi, severity, lines);
        let byte_len = (px_w as usize) * (px_h as usize) * 4;
        // SAFETY: `surf.resize(px_w, px_h, dpi)?` succeeded, so `surf.bits` is non-null, byte-aligned,
        // points to an initialized `CreateDIBSection` buffer of `px_w * px_h` u32 BGRA pixels (`byte_len`
        // bytes, well below `isize::MAX`), and `GdiFlush()` completed in `draw_text_2x` with no concurrent
        // writers during the lifetime of `slice`.
        let slice = unsafe { std::slice::from_raw_parts(surf.bits as *const u8, byte_len) };
        Ok((px_w, px_h, slice.to_vec()))
    }
}

fn draw_pill_tooltip_cpu(
    surf: &mut CpuPillSurface,
    theme: &Theme,
    dip_w: f32,
    dip_h: f32,
    dpi: f32,
    severity: AlertSeverity,
    lines: &[String],
) {
    surf.clear_transparent();
    let x = SHADOW_PAD;
    let y = SHADOW_PAD;
    let bw = dip_w - SHADOW_PAD * 2.0;
    let bh = dip_h - SHADOW_PAD * 2.0;
    let radius = 9.0_f32;

    surf.fill_soft_shadow_round_rect(
        x,
        y + 2.5,
        bw,
        bh,
        radius,
        6.5,
        rgba(0, 0, 0, 0.28 * theme.shadow_alpha),
    );
    surf.fill_round_rect_vgrad(x, y, bw, bh, radius, theme.pill_bg_hover_top, theme.pill_bg_hover_bot);
    let accent = if severity == AlertSeverity::Critical {
        theme.danger
    } else {
        theme.warn
    };
    surf.stroke_round_rect(
        x + 0.5,
        y + 0.5,
        bw - 1.0,
        bh - 1.0,
        radius - 0.5,
        with_alpha(accent, 0.55),
        1.0,
    );
    // Subtle left status bar accent inside the tooltip card
    surf.fill_round_rect_vgrad(x + 6.0, y + 9.0, 2.5, (bh - 18.0).max(8.0), 1.25, accent, accent);

    let tx = x + 14.0;
    let tw = (bw - 22.0).max(60.0);
    let mut ty = y + 9.0;
    for (idx, line) in lines.iter().enumerate() {
        let col = if idx == 0 {
            accent
        } else if idx + 1 == lines.len() {
            theme.text
        } else {
            theme.sub
        };
        let fitted = ellipsize_tooltip_line(surf, line, idx > 0, dpi, tw);
        surf.draw_text_2x(&fitted, idx > 0, tx, ty, tw, 17.0, col, theme.is_dark);
        ty += 17.0;
    }
}

/// Formats active-session tooltip lines (privacy-aware) when the active session radar has a live alert.
pub fn active_health_tooltip_lines(
    snapshot: &ScanSnapshot,
    privacy_mode: bool,
) -> Option<(AlertSeverity, Vec<String>)> {
    let h: &ActiveSessionHealth = snapshot.active_health.as_ref()?;
    let eval = h.evaluate_live(Utc::now());
    if eval.severity == AlertSeverity::Normal {
        return None;
    }
    let display_title = if privacy_mode {
        "当前活跃会话"
    } else if h.title.trim().is_empty() {
        "活跃会话"
    } else {
        h.title.trim()
    };
    Some((eval.severity, eval.tooltip_lines(h, display_title)))
}

#[allow(clippy::too_many_arguments)]
pub fn show_context_menu(
    hwnd: HWND,
    dash_open: bool,
    pill_visible: bool,
    tray_hover_mode: bool,
    dock_anchor: DockAnchor,
    has_custom_pos: bool,
    top_auto_hide: bool,
    light_theme: bool,
    topmost: bool,
    human: bool,
    privacy_mode: bool,
    notifications_enabled: bool,
    hide_on_fullscreen: bool,
    autostart_enabled: bool,
    current_monitor: usize,
    pill_items: u32,
    quick_sessions: &[QuickSessionMenuItem],
    terminal_cfg: &TerminalConfig,
    terminal_avail: &TerminalAvailability,
    wt_profiles: &[WtProfileEntry],
) -> Option<u32> {
    unsafe {
        let menu = CreatePopupMenu().ok()?;
        let _ = AppendMenuW(
            menu,
            MF_STRING,
            CMD_OPEN_DETAIL as usize,
            if dash_open { w!("关闭详细统计") } else { w!("打开详细统计") },
        );
        let _ = AppendMenuW(
            menu,
            MF_STRING,
            CMD_OPEN_BUDGET_BRIDGE as usize,
            w!("官方配额桥接 (/statusline)..."),
        );

        let mut quick_menu = None;
        if let Ok(qm) = CreatePopupMenu() {
            if privacy_mode {
                let _ = AppendMenuW(qm, MF_STRING | MF_GRAYED, 0, w!("脱敏模式已隐藏"));
            } else if quick_sessions.is_empty() {
                let _ = AppendMenuW(qm, MF_STRING | MF_GRAYED, 0, w!("暂无可继续的 CLI 会话"));
            } else {
                for (idx, item) in quick_sessions.iter().take(5).enumerate() {
                    let wide = to_wide_null(&item.label);
                    let _ = AppendMenuW(
                        qm,
                        MF_STRING,
                        (CMD_QUICK_RESUME_BASE as usize) + idx,
                        wide_pcwstr(&wide),
                    );
                }
            }
            let _ = AppendMenuW(qm, MF_SEPARATOR, 0, None);
            let _ = AppendMenuW(qm, MF_STRING, CMD_OPEN_SESSIONS_TAB as usize, w!("打开会话管理…"));
            let _ = AppendMenuW(menu, MF_POPUP, qm.0 as usize, w!("最近会话"));
            quick_menu = Some(qm);
        }

        let mut term_menu = None;
        let mut wt_prof_menu = None;
        if let Ok(tm) = CreatePopupMenu() {
            let active_named = terminal_cfg.active_profile.as_deref();
            if !terminal_cfg.profiles.is_empty() {
                for (idx, prof) in terminal_cfg
                    .profiles
                    .iter()
                    .take(MAX_TERMINAL_MENU_PROFILES)
                    .enumerate()
                {
                    let checked = active_named == Some(prof.name.as_str());
                    let label = format!("[配置] {}", prof.name);
                    let wide = to_wide_null(&label);
                    let flag = MF_STRING | if checked { MF_CHECKED } else { MF_UNCHECKED };
                    let _ = AppendMenuW(
                        tm,
                        flag,
                        (CMD_TERMINAL_NAMED_PROFILE_BASE as usize) + idx,
                        wide_pcwstr(&wide),
                    );
                }
                let _ = AppendMenuW(tm, MF_SEPARATOR, 0, None);
            }
            for (idx, &preset) in TerminalPreset::ALL.iter().enumerate() {
                let checked = active_named.is_none() && preset == terminal_cfg.preset;
                let optional_external = matches!(
                    preset,
                    TerminalPreset::WtPwsh
                        | TerminalPreset::WtDirect
                        | TerminalPreset::WezTerm
                        | TerminalPreset::Alacritty
                        | TerminalPreset::GitBash
                );
                let detected = terminal_avail.is_available(preset);
                if optional_external && !detected && !checked {
                    continue;
                }
                let label = if optional_external && !detected {
                    format!("{} (未检测到)", preset.menu_label())
                } else {
                    preset.menu_label().to_string()
                };
                let wide = to_wide_null(&label);
                let flag = MF_STRING | if checked { MF_CHECKED } else { MF_UNCHECKED };
                let _ = AppendMenuW(
                    tm,
                    flag,
                    (CMD_TERMINAL_PRESET_BASE as usize) + idx,
                    wide_pcwstr(&wide),
                );
            }
            if terminal_avail.wt {
                let _ = AppendMenuW(tm, MF_SEPARATOR, 0, None);
                if let Ok(wm) = CreatePopupMenu() {
                    let cur_wt = terminal_cfg.wt_profile.as_deref();
                    let auto_checked = cur_wt.is_none();
                    let _ = AppendMenuW(
                        wm,
                        MF_STRING | if auto_checked { MF_CHECKED } else { MF_UNCHECKED },
                        CMD_TERMINAL_WT_PROFILE_AUTO as usize,
                        w!("自动匹配 (跟随默认)"),
                    );
                    let matched_in_list = cur_wt.is_some_and(|cur| {
                        wt_profiles
                            .iter()
                            .take(MAX_TERMINAL_MENU_PROFILES)
                            .any(|p| p.name.eq_ignore_ascii_case(cur))
                    });
                    if let Some(cur) = cur_wt {
                        if !matched_in_list {
                            let label = format!("当前指定: {cur}");
                            let wide = to_wide_null(&label);
                            let _ = AppendMenuW(
                                wm,
                                MF_STRING | MF_CHECKED | MF_GRAYED,
                                0,
                                wide_pcwstr(&wide),
                            );
                        }
                    }
                    if !wt_profiles.is_empty() {
                        let _ = AppendMenuW(wm, MF_SEPARATOR, 0, None);
                        for (idx, wp) in wt_profiles
                            .iter()
                            .take(MAX_TERMINAL_MENU_PROFILES)
                            .enumerate()
                        {
                            let checked = cur_wt.is_some_and(|c| wp.name.eq_ignore_ascii_case(c));
                            let mut label = wp.name.clone();
                            if wp.is_default {
                                label.push_str(" (默认)");
                            }
                            if wp.elevate {
                                label.push_str(" (管理员)");
                            }
                            if terminal_cfg.preset == TerminalPreset::WtPwsh
                                && wp.kind != WtProfileKind::PowerShell
                            {
                                label.push_str(" (仅外观/环境)");
                            }
                            let wide = to_wide_null(&label);
                            let flag = MF_STRING | if checked { MF_CHECKED } else { MF_UNCHECKED };
                            let _ = AppendMenuW(
                                wm,
                                flag,
                                (CMD_TERMINAL_WT_PROFILE_BASE as usize) + idx,
                                wide_pcwstr(&wide),
                            );
                        }
                    }
                    let _ = AppendMenuW(tm, MF_POPUP, wm.0 as usize, w!("Windows Terminal Profile"));
                    wt_prof_menu = Some(wm);
                }
            }
            let _ = AppendMenuW(tm, MF_SEPARATOR, 0, None);
            let _ = AppendMenuW(
                tm,
                MF_STRING | if terminal_cfg.wt_new_window { MF_CHECKED } else { MF_UNCHECKED },
                CMD_TERMINAL_TOGGLE_NEW_WIN as usize,
                w!("Windows Terminal 开新窗口"),
            );
            let _ = AppendMenuW(
                tm,
                MF_STRING | if terminal_cfg.keep_shell_open { MF_CHECKED } else { MF_UNCHECKED },
                CMD_TERMINAL_TOGGLE_KEEP_OPEN as usize,
                w!("退出会话后保留 Shell"),
            );
            let _ = AppendMenuW(tm, MF_SEPARATOR, 0, None);
            let _ = AppendMenuW(
                tm,
                MF_STRING,
                CMD_TERMINAL_OPEN_CONFIG as usize,
                w!("打开 / 生成 terminal.json..."),
            );
            let _ = AppendMenuW(menu, MF_POPUP, tm.0 as usize, w!("恢复终端"));
            term_menu = Some(tm);
        }
        let _ = AppendMenuW(
            menu,
            MF_STRING | if tray_hover_mode { MF_CHECKED } else { MF_UNCHECKED },
            CMD_TOGGLE_TRAY_HOVER as usize,
            w!("托盘悬停模式 (悬停图标显示胶囊)"),
        );
        let _ = AppendMenuW(
            menu,
            MF_STRING,
            CMD_TOGGLE_PILL_VISIBLE as usize,
            if tray_hover_mode {
                w!("恢复常驻悬浮胶囊")
            } else if pill_visible {
                w!("隐藏悬浮胶囊 (托盘保活)")
            } else {
                w!("显示悬浮胶囊")
            },
        );
        let _ = AppendMenuW(menu, MF_STRING, CMD_REFRESH as usize, w!("立即刷新"));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);

        let mut items_menu = None;
        if let Ok(im) = CreatePopupMenu() {
            for (bit_idx, bit, lbl) in [
                (0usize, PILL_ITEM_TOTAL, w!("今日总 Token")),
                (6usize, PILL_ITEM_COST, w!("今日估算费用 ($)")),
                (8usize, PILL_ITEM_QUOTA, w!("官方配额 (Q · AGY)")),
                (1usize, PILL_ITEM_NON_CACHED, w!("今日非缓存增量 (Δ)")),
                (2usize, PILL_ITEM_CACHE_HIT, w!("今日缓存命中率 (%)")),
                (3usize, PILL_ITEM_ACTIVE_CTX, w!("活跃会话上下文 (Ctx)")),
            ] {
                let flag = MF_STRING | if (pill_items & bit) != 0 { MF_CHECKED } else { MF_UNCHECKED };
                let _ = AppendMenuW(im, flag, (CMD_PILL_ITEM_BASE as usize) + bit_idx, lbl);
            }
            let _ = AppendMenuW(im, MF_SEPARATOR, 0, None);
            for (bit_idx, bit, lbl) in [
                (4usize, PILL_ITEM_CPU, w!("CPU 波形")),
                (5usize, PILL_ITEM_RAM, w!("内存环")),
            ] {
                let flag = MF_STRING | if (pill_items & bit) != 0 { MF_CHECKED } else { MF_UNCHECKED };
                let _ = AppendMenuW(im, flag, (CMD_PILL_ITEM_BASE as usize) + bit_idx, lbl);
            }
            let _ = AppendMenuW(im, MF_SEPARATOR, 0, None);
            let _ = AppendMenuW(im, MF_STRING, CMD_PILL_ITEMS_RESET as usize, w!("恢复默认显示"));
            let _ = AppendMenuW(menu, MF_POPUP, im.0 as usize, w!("胶囊显示内容"));
            items_menu = Some(im);
        }

        let _ = AppendMenuW(
            menu,
            MF_STRING | if light_theme { MF_CHECKED } else { MF_UNCHECKED },
            CMD_TOGGLE_LIGHT as usize,
            w!("浅色纸感主题 (Warm Paper)"),
        );
        let _ = AppendMenuW(
            menu,
            MF_STRING | if topmost { MF_CHECKED } else { MF_UNCHECKED },
            CMD_TOGGLE_TOPMOST as usize,
            w!("始终置顶"),
        );
        let _ = AppendMenuW(
            menu,
            MF_STRING | if hide_on_fullscreen { MF_CHECKED } else { MF_UNCHECKED },
            CMD_TOGGLE_HIDE_FULLSCREEN as usize,
            w!("全屏应用自动隐藏胶囊"),
        );
        let _ = AppendMenuW(
            menu,
            MF_STRING | if notifications_enabled { MF_CHECKED } else { MF_UNCHECKED },
            CMD_TOGGLE_NOTIFICATIONS as usize,
            w!("预算与配额系统通知"),
        );
        let _ = AppendMenuW(
            menu,
            MF_STRING | if human { MF_CHECKED } else { MF_UNCHECKED },
            CMD_TOGGLE_HUMAN as usize,
            w!("简写数字 (K/M)"),
        );
        let _ = AppendMenuW(
            menu,
            MF_STRING | if privacy_mode { MF_CHECKED } else { MF_UNCHECKED },
            CMD_TOGGLE_PRIVACY as usize,
            w!("脱敏模式 (隐藏隐私)"),
        );
        let _ = AppendMenuW(
            menu,
            MF_STRING | if autostart_enabled { MF_CHECKED } else { MF_UNCHECKED },
            CMD_TOGGLE_AUTOSTART as usize,
            w!("开机自动启动"),
        );

        let monitors = get_monitors();
        let mut sub_menu = None;
        if monitors.len() > 1 {
            if let Ok(sub) = CreatePopupMenu() {
                for (idx, m) in monitors.iter().enumerate() {
                    let wide = to_wide_null(&m.label);
                    let flag = MF_STRING | if idx == current_monitor { MF_CHECKED } else { MF_UNCHECKED };
                    let _ = AppendMenuW(sub, flag, (CMD_MONITOR_BASE as usize) + idx, wide_pcwstr(&wide));
                }
                let _ = AppendMenuW(menu, MF_POPUP, sub.0 as usize, w!("切换显示屏幕"));
                sub_menu = Some(sub);
            }
        }

        let mut dock_menu = None;
        if let Ok(dm) = CreatePopupMenu() {
            for (idx, &anchor) in DockAnchor::ALL.iter().enumerate() {
                let checked = !tray_hover_mode && !has_custom_pos && anchor == dock_anchor;
                let wide = to_wide_null(anchor.menu_label());
                let flag = MF_STRING | if checked { MF_CHECKED } else { MF_UNCHECKED };
                let _ = AppendMenuW(
                    dm,
                    flag,
                    (CMD_DOCK_ANCHOR_BASE as usize) + idx,
                    wide_pcwstr(&wide),
                );
            }
            let _ = AppendMenuW(dm, MF_SEPARATOR, 0, None);
            let _ = AppendMenuW(
                dm,
                MF_STRING | if top_auto_hide { MF_CHECKED } else { MF_UNCHECKED },
                CMD_TOGGLE_TOP_AUTO_HIDE as usize,
                w!("顶边自动隐藏 (鼠标碰顶展开)"),
            );
            let _ = AppendMenuW(menu, MF_POPUP, dm.0 as usize, w!("停靠位置"));
            dock_menu = Some(dm);
        }

        let _ = AppendMenuW(menu, MF_STRING, CMD_OPEN_CONFIG_DIR as usize, w!("打开程序与配置目录"));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
        let ver_wide = to_wide_null(concat!("Gauge v", env!("CARGO_PKG_VERSION")));
        let _ = AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, wide_pcwstr(&ver_wide));
        let _ = AppendMenuW(menu, MF_STRING, CMD_QUIT as usize, w!("退出"));

        let mut pt = windows::Win32::Foundation::POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_LEFTALIGN | TPM_RIGHTBUTTON,
            pt.x,
            pt.y,
            0,
            hwnd,
            None,
        );
        if let Some(sub) = sub_menu {
            let _ = DestroyMenu(sub);
        }
        if let Some(dm) = dock_menu {
            let _ = DestroyMenu(dm);
        }
        if let Some(im) = items_menu {
            let _ = DestroyMenu(im);
        }
        if let Some(qm) = quick_menu {
            let _ = DestroyMenu(qm);
        }
        if let Some(wm) = wt_prof_menu {
            let _ = DestroyMenu(wm);
        }
        if let Some(tm) = term_menu {
            let _ = DestroyMenu(tm);
        }
        let _ = DestroyMenu(menu);
        if cmd.0 != 0 {
            Some(cmd.0 as u32)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_fmt_pct_buf_and_quantize() {
        let mut buf = [0u8; 8];
        assert_eq!(fmt_pct_buf(0, &mut buf), " 0%");
        assert_eq!(fmt_pct_buf(9, &mut buf), " 9%");
        assert_eq!(fmt_pct_buf(42, &mut buf), "42%");
        assert_eq!(fmt_pct_buf(100, &mut buf), "100%");
        assert_eq!(fmt_pct_buf(255, &mut buf), "100%");

        assert_eq!(quantize_spark_y(0.0), 0);
        assert_eq!(quantize_spark_y(50.0), 7);
        assert_eq!(quantize_spark_y(52.0), 7); // sub-1.0 DIP jitter stays in same bucket
        assert_eq!(quantize_spark_y(100.0), 14);
        assert_eq!(quantize_spark_y(-5.0), 0);
        assert_eq!(quantize_spark_y(140.0), 14);
    }

    #[test]
    fn test_pill_renderer_zero_alloc_fast_path_and_invalidation() {
        use std::collections::HashMap;
        use std::path::PathBuf;

        let mut snap = ScanSnapshot {
            data_dir: PathBuf::from("."),
            data_dirs: Vec::new(),
            sessions: Vec::new(),
            agg: crate::stats::aggregate_sessions(&[]),
            active_health: None,
            statusline: None,
            statusline_changed: false,
            quota_providers: Vec::new(),
            budget: crate::quota::BudgetConfig::default(),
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
        };
        let mut today_c = TokenCounts::default();
        today_c.input_tokens = 12_000;
        today_c.output_tokens = 3_000;
        snap.agg.by_day.insert("2026-11-27".to_string(), today_c);

        let mut renderer = PillRenderer::new();
        let mut measure_calls = 0usize;
        let items = PILL_ITEM_TOTAL | PILL_ITEM_CPU | PILL_ITEM_RAM;

        // First build populates segment & width caches.
        let rebuilt1 = renderer.ensure_token_segs_with(
            1,
            items,
            true,
            false,
            96,
            "2026-11-27",
            &snap,
            |s| {
                measure_calls += 1;
                s.len() as f32 * 7.0
            },
        );
        assert!(rebuilt1);
        assert_eq!(measure_calls, 1);
        let gen1 = renderer.cached_segs_gen;

        // Unchanged tick hits cache with 0 rebuilds and 0 width measurements.
        let rebuilt2 = renderer.ensure_token_segs_with(
            1,
            items,
            true,
            false,
            96,
            "2026-11-27",
            &snap,
            |_| {
                measure_calls += 1;
                0.0
            },
        );
        assert!(!rebuilt2);
        assert_eq!(measure_calls, 1);
        assert_eq!(renderer.cached_segs_gen, gen1);

        // Snapshot bump whose formatted pill text is identical still hits width cache
        // and keeps segs_gen unchanged so D2D repaint is skipped.
        let rebuilt3 = renderer.ensure_token_segs_with(
            2,
            items,
            true,
            false,
            96,
            "2026-11-27",
            &snap,
            |_| {
                measure_calls += 1;
                0.0
            },
        );
        assert!(rebuilt3);
        assert_eq!(measure_calls, 1);
        assert_eq!(renderer.cached_segs_gen, gen1);

        // Changing today's tokens updates segs_gen and measures the new string once.
        snap.agg.by_day.get_mut("2026-11-27").unwrap().output_tokens = 500_000;
        let rebuilt4 = renderer.ensure_token_segs_with(
            3,
            items,
            true,
            false,
            96,
            "2026-11-27",
            &snap,
            |s| {
                measure_calls += 1;
                s.len() as f32 * 7.0
            },
        );
        assert!(rebuilt4);
        assert_eq!(measure_calls, 2);
        assert_ne!(renderer.cached_segs_gen, gen1);

        // Stack-only Copy PillRenderKey detects telemetry changes and matches when unchanged.
        let mut tel = SystemTelemetry::new(16);
        tel.latest.cpu_pct = 20.0;
        tel.latest.mem_pct = 55.0;
        let k1 = renderer.build_render_key(
            96,
            (100, 200),
            (180, 50),
            false,
            false,
            false,
            false,
            false,
            AlertSeverity::Normal,
            items,
            true,
            true,
            &tel,
        );
        let k2 = renderer.build_render_key(
            96,
            (100, 200),
            (180, 50),
            false,
            false,
            false,
            false,
            false,
            AlertSeverity::Normal,
            items,
            true,
            true,
            &tel,
        );
        assert_eq!(k1, k2);
        tel.latest.cpu_pct = 45.0;
        let k3 = renderer.build_render_key(
            96,
            (100, 200),
            (180, 50),
            false,
            false,
            false,
            false,
            false,
            AlertSeverity::Normal,
            items,
            true,
            true,
            &tel,
        );
        assert_ne!(k1, k3);
        let k4 = renderer.build_render_key(
            96,
            (100, 200),
            (180, 50),
            false,
            false,
            false,
            false,
            true,
            AlertSeverity::Normal,
            items,
            true,
            true,
            &tel,
        );
        assert_ne!(k3, k4);
    }

    #[test]
    fn test_top_peek_strip_premultiplied_and_hit_band() {
        let mut surf = CpuPillSurface::new(100, 12, 96.0).expect("peek surface");
        let theme = theme_for(false);
        draw_top_peek_strip_cpu(&mut surf, theme, 100.0, 9.0, true, AlertSeverity::Normal, AlertSeverity::Normal);
        let slice = unsafe {
            std::slice::from_raw_parts(surf.bits as *const u8, (100 * 12 * 4) as usize)
        };
        let mut visible_px = 0usize;
        let mut hit_px = 0usize;
        for px in slice.chunks_exact(4) {
            let (b, g, r, a) = (px[0], px[1], px[2], px[3]);
            assert!(b <= a && g <= a && r <= a, "premul violated ({r},{g},{b},{a})");
            if a >= 180 {
                visible_px += 1;
            }
            if a >= 1 {
                hit_px += 1;
            }
        }
        assert!(visible_px > 120, "peek strip body missing");
        assert!(hit_px > visible_px, "hover hit band missing");
    }

    #[test]
    fn test_cpu_pill_render_obsidian_and_paper_premultiplied_invariants() {
        use std::collections::HashMap;
        use std::path::PathBuf;

        let mut snap = ScanSnapshot {
            data_dir: PathBuf::from("."),
            data_dirs: Vec::new(),
            sessions: Vec::new(),
            agg: crate::stats::aggregate_sessions(&[]),
            active_health: None,
            statusline: None,
            statusline_changed: false,
            quota_providers: Vec::new(),
            budget: crate::quota::BudgetConfig::default(),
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
        };
        let mut tc = TokenCounts::default();
        tc.input_tokens = 18_000_000;
        tc.cache_read_tokens = 160_000_000;
        tc.output_tokens = 3_680_000;
        tc.calls = 142;
        tc.cost.input_usd = 24.5;
        tc.cost.cache_read_usd = 18.2;
        tc.cost.output_usd = 32.46;
        snap.agg.by_day.insert("2026-11-28".to_string(), tc);

        let mut tel = SystemTelemetry::new(16);
        for (i, pct) in [18.0, 22.0, 35.0, 28.0, 44.0, 52.0, 38.0, 26.0, 31.0, 24.0].iter().enumerate() {
            let mut s = tel.latest;
            s.timestamp += i as f64;
            s.cpu_pct = *pct;
            s.mem_pct = 54.0;
            tel.history.push_back(s);
            tel.latest = s;
        }

        let items = PILL_ITEM_TOTAL | PILL_ITEM_COST | PILL_ITEM_CPU | PILL_ITEM_RAM;
        let mut renderer = PillRenderer::new();
        let dump_dir = std::env::var("GAUGE_DUMP_PILL_DIR").ok();
        for (light, name) in [(false, "obsidian"), (true, "paper")] {
            let (w, h, bgra) = renderer
                .render_to_bgra_for_test(
                    120.0,
                    light,
                    false,
                    false,
                    false,
                    items,
                    "2026-11-28",
                    AlertSeverity::Normal,
                    1,
                    &snap,
                    &tel,
                )
                .expect("cpu pill render");
            assert!(w > 180 && h > 40, "{name}: {w}x{h}");
            assert_eq!(bgra.len(), (w * h * 4) as usize);
            // Corner pixel must be transparent; center must be opaque; every pixel must obey premultiplied invariant.
            assert_eq!(bgra[3], 0, "{name} corner must be transparent");
            let mut opaque_count = 0usize;
            for px in bgra.chunks_exact(4) {
                let (b, g, r, a) = (px[0], px[1], px[2], px[3]);
                assert!(b <= a && g <= a && r <= a, "{name}: premul violated ({r},{g},{b},{a})");
                if a >= 200 {
                    opaque_count += 1;
                }
            }
            assert!(opaque_count > (w * h / 4) as usize, "{name} capsule body missing");

            // Optional raw BGRA dump for visual PNG inspection when GAUGE_DUMP_PILL_DIR is set.
            if let Some(ref dir) = dump_dir {
                let path = std::path::Path::new(dir).join(format!("pill_{name}_{w}x{h}.bgra"));
                let _ = std::fs::write(path, &bgra);
            }
        }
        assert!(renderer.release_surface());
        assert!(!renderer.release_surface());
    }

    #[test]
    fn test_pill_radar_badge_and_tooltip_premultiplied_invariants() {
        use crate::health::ActiveSessionHealth;
        use crate::pricing::{CostBreakdown, PricingCatalog};
        use crate::stats::{intern_str, intern_str_id, SessionInfo, SourceKind, TurnRecord};
        use chrono::Duration;
        use std::collections::{BTreeSet, HashMap};
        use std::path::PathBuf;
        use std::sync::Arc;

        let pricing = PricingCatalog::new(None);
        let now = Utc::now();
        let mut turns = Vec::new();
        for i in 0..7i64 {
            turns.push(TurnRecord::new(
                i + 1,
                Some(now - Duration::seconds((7 - i) * 15)),
                intern_str_id("claude-sonnet-4"),
                false,
                4_000,
                136_000,
                0,
                0,
                240,
                0,
                0,
                0,
                0,
                None,
                CostBreakdown::default(),
            ));
        }
        let mut counts = TokenCounts::default();
        for t in &turns {
            counts.add_call(
                t.input_tokens(),
                t.cache_read_tokens(),
                t.cache_write_tokens(),
                t.output_tokens(),
            );
        }
        let sess = SessionInfo {
            conversation_id: "radar-pill-test".to_string(),
            title: "Secret Project Auth Fix".to_string(),
            workspace: r"C:\secret\proj".to_string(),
            source: SourceKind::ClaudeCode,
            is_archived: false,
            is_subagent: false,
            parent_id: None,
            parent_title: String::new(),
            turns: Arc::from(turns),
            tool_pool: Arc::from([]),
            counts,
            models: BTreeSet::from(["claude-sonnet-4".to_string()]),
            first_time: Some((now - Duration::seconds(120)).with_timezone(&chrono::Local)),
            last_time: Some((now - Duration::seconds(15)).with_timezone(&chrono::Local)),
            last_file_mtime_utc: Some(now - Duration::seconds(15)),
            is_running_hint: true,
            primary_model: intern_str("claude-sonnet-4"),
            active_duration_secs: 105,
            compaction_count: 0,
            thinking_turns: 0,
        };
        let health = ActiveSessionHealth::from_session(&sess, &pricing).expect("active health");
        let snap = ScanSnapshot {
            data_dir: PathBuf::from("."),
            data_dirs: Vec::new(),
            sessions: vec![sess],
            agg: crate::stats::aggregate_sessions(&[]),
            active_health: Some(health),
            statusline: None,
            statusline_changed: false,
            quota_providers: Vec::new(),
            budget: crate::quota::BudgetConfig::default(),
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
        };

        let mut renderer = PillRenderer::new();
        renderer.ensure_token_segs_with(
            1,
            PILL_ITEMS_DEFAULT,
            true,
            false,
            96,
            "2026-12-06",
            &snap,
            |s| s.len() as f32 * 7.0,
        );
        assert!(
            renderer.cached_segs.iter().any(|s| s.text.starts_with("LOOP -")),
            "expected compact LOOP radar badge in pill segments, got {:?}",
            renderer.cached_segs.iter().map(|s| &s.text).collect::<Vec<_>>()
        );
        assert_ne!(renderer.cached_health_sev, AlertSeverity::Normal);

        // Privacy mode must redact session title in hover tooltip lines
        let (sev, priv_lines) = active_health_tooltip_lines(&snap, true).expect("tooltip lines");
        assert_ne!(sev, AlertSeverity::Normal);
        assert!(priv_lines.iter().all(|l| !l.contains("Secret Project")));

        let mut tip = PillTooltipRenderer::new();
        let (tw, th, bgra) = tip
            .render_to_bgra_for_test(144.0, false, sev, &priv_lines)
            .expect("tooltip render at 150% DPI");
        assert!(tw > 260 && th > 80);
        let mut bright_text_px = 0usize;
        for px in bgra.as_chunks::<4>().0 {
            let (b, g, r, a) = (px[0], px[1], px[2], px[3]);
            assert!(b <= a && g <= a && r <= a, "tooltip premul violated ({r},{g},{b},{a})");
            if a > 200 && (r > 180 || g > 140) {
                bright_text_px += 1;
            }
        }
        assert!(bright_text_px > 200, "CJK tooltip must render visible glyph ink, got {bright_text_px}px");
        assert!(tip.release_surface());

        // Verify tooltip placement across all 5 dock anchors, dual monitor, and 150% DPI:
        // must never clip outside `work` and must never overlap the pill visible rect!
        let dual_right_work = RECT {
            left: 1920,
            top: 0,
            right: 3840,
            bottom: 1032,
        };
        let pill_sz = (240, 44);
        let pill_sh = 12;
        let tip_sz = (480, 118);
        let tip_sh = 12;
        let anchors = [
            (1920 + 840, 0),            // top-center
            (1920 + 8, 0),              // top-left
            (3840 - 248, 0),            // top-right
            (1920 + 8, 1032 - 44),      // bottom-left
            (3840 - 248, 1032 - 44),    // bottom-right (and tray-hover zone)
        ];
        for (px, py) in anchors {
            let (tx, ty) = compute_tooltip_pos_in_work_area(
                dual_right_work,
                (px, py),
                pill_sz,
                pill_sh,
                tip_sz.0,
                tip_sz.1,
                tip_sh,
                1.5,
            );
            let vis_l = tx + tip_sh;
            let vis_r = tx + tip_sz.0 - tip_sh;
            let vis_t = ty + tip_sh;
            let vis_b = ty + tip_sz.1 - tip_sh;
            assert!(vis_l >= dual_right_work.left && vis_r <= dual_right_work.right, "clipped X at ({px},{py}): [{vis_l},{vis_r}]");
            assert!(vis_t >= dual_right_work.top && vis_b <= dual_right_work.bottom, "clipped Y at ({px},{py}): [{vis_t},{vis_b}]");
            let p_top = py + pill_sh;
            let p_bot = py + pill_sz.1 - pill_sh;
            assert!(vis_b <= p_top || vis_t >= p_bot, "tooltip overlapped pill vertically at ({px},{py})");
        }
    }
}
