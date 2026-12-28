//! Independent click-through Toast notification window (`HWND`).
//!
//! Enforces strict non-activating styles (`WS_EX_NOACTIVATE | WS_EX_TRANSPARENT | WS_EX_TOPMOST |
//! WS_EX_TOOLWINDOW | WS_EX_LAYERED`), `SW_SHOWNOACTIVATE`, `WM_MOUSEACTIVATE -> MA_NOACTIVATE`,
//! and `WM_NCHITTEST -> HTTRANSPARENT` so notifications can never steal focus from a game.
//!
//! Renders a modern rounded card (`11 px` radius) with circular vector accent icon, refined
//! typography, subtle inner highlight, and smooth slide + fade appear/disappear animations.

use std::time::Instant;

use windows::core::PCWSTR;
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, CreateFontW, DeleteDC, DeleteObject, DrawTextW,
    SelectObject, SetBkColor, SetBkMode, SetTextColor, AC_SRC_ALPHA, AC_SRC_OVER,
    ANTIALIASED_QUALITY, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION, CLIP_DEFAULT_PRECIS,
    DEFAULT_CHARSET, DEFAULT_PITCH, DIB_RGB_COLORS, DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX,
    DT_SINGLELINE, DT_VCENTER, FF_SWISS, FW_NORMAL, FW_SEMIBOLD, HBITMAP, HGDIOBJ,
    OUT_DEFAULT_PRECIS, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetForegroundWindow, RegisterClassW,
    SetWindowPos, ShowWindow, UnregisterClassW, UpdateLayeredWindow, HTTRANSPARENT, HWND_TOPMOST,
    MA_NOACTIVATE, SWP_NOACTIVATE, SWP_SHOWWINDOW, SW_HIDE, SW_SHOWNOACTIVATE, ULW_ALPHA,
    WM_MOUSEACTIVATE, WM_NCHITTEST, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

use crate::platform::win32::{to_wide_null, Win32Error};
use crate::ui::window::{ease_out_cubic, monitor_rect_for_hwnd};

const TOAST_CLASS_NAME: &str = "ShadowRS_ClickThroughToast_v3";
const TOAST_BASE_WIDTH: i32 = 356;
const TOAST_SINGLE_LINE_HEIGHT: i32 = 54;
const TOAST_TWO_LINE_HEIGHT: i32 = 68;
const TOAST_MARGIN_PX: i32 = 18;
const TOAST_SLIDE_DISTANCE_PX: f32 = 22.0;

pub const TOAST_FADE_IN_MS: f32 = 180.0;
pub const TOAST_HOLD_MS: f32 = 2_200.0;
pub const TOAST_FADE_OUT_MS: f32 = 220.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToastKind {
    Info,
    Success,
    Warning,
    Error,
}

impl ToastKind {
    /// Foreground accent RGB color `(r, g, b)` for the circular icon glyph and subtle rim.
    pub const fn accent_rgb(self) -> (u8, u8, u8) {
        match self {
            Self::Info => (196, 204, 214),
            Self::Success => (118, 185, 0), // #76B900 NVIDIA green
            Self::Warning => (245, 166, 35),
            Self::Error => (235, 72, 68),
        }
    }

    /// Soft dark surface tint RGB for the circular icon badge behind the glyph.
    pub const fn badge_bg_rgb(self) -> (u8, u8, u8) {
        match self {
            Self::Info => (42, 44, 48),
            Self::Success => (32, 46, 16),
            Self::Warning => (52, 40, 18),
            Self::Error => (56, 24, 24),
        }
    }
}

/// Smooth cubic ease-in-out curve (`0.0..=1.0 -> 0.0..=1.0`) for soft disappear transitions.
#[inline]
pub fn ease_in_out_cubic(t: f32) -> f32 {
    let x = t.clamp(0.0, 1.0);
    if x < 0.5 {
        4.0 * x * x * x
    } else {
        1.0 - (-2.0 * x + 2.0).powi(3) * 0.5
    }
}

/// Evaluated visual state for a single animation frame of a toast.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToastFrame {
    pub alpha: u8,
    pub offset_x_px: i32,
}

/// Pure timing, opacity, and slide state machine for toast notifications.
#[derive(Debug, Clone)]
pub struct ToastState {
    active: bool,
    title: String,
    subtitle: String,
    kind: ToastKind,
    shown_at: Instant,
    hold_ms: f32,
}

impl Default for ToastState {
    fn default() -> Self {
        Self::new()
    }
}

impl ToastState {
    pub fn new() -> Self {
        Self {
            active: false,
            title: String::new(),
            subtitle: String::new(),
            kind: ToastKind::Info,
            shown_at: Instant::now(),
            hold_ms: TOAST_HOLD_MS,
        }
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    pub fn trigger(
        &mut self,
        title: impl Into<String>,
        subtitle: impl Into<String>,
        kind: ToastKind,
        now: Instant,
    ) {
        self.active = true;
        self.title = title.into();
        self.subtitle = subtitle.into();
        self.kind = kind;
        self.shown_at = now;
        self.hold_ms = TOAST_HOLD_MS;
    }

    /// Evaluates current master alpha (`0..=255`) and horizontal slide offset (in physical px) at `now`.
    /// Returns `None` once the toast has finished fading out (caller should `SW_HIDE`).
    pub fn evaluate_frame(&mut self, now: Instant, slide_distance_px: f32) -> Option<ToastFrame> {
        if !self.active {
            return None;
        }
        let elapsed_ms = now.saturating_duration_since(self.shown_at).as_secs_f32() * 1000.0;
        let total_ms = TOAST_FADE_IN_MS + self.hold_ms + TOAST_FADE_OUT_MS;
        if elapsed_ms >= total_ms {
            self.active = false;
            return None;
        }

        let (alpha_norm, slide_norm) = if elapsed_ms < TOAST_FADE_IN_MS {
            let t = (elapsed_ms / TOAST_FADE_IN_MS).clamp(0.0, 1.0);
            let eased = ease_out_cubic(t);
            (eased, 1.0 - eased)
        } else if elapsed_ms < TOAST_FADE_IN_MS + self.hold_ms {
            (1.0, 0.0)
        } else {
            let out_t = ((elapsed_ms - TOAST_FADE_IN_MS - self.hold_ms) / TOAST_FADE_OUT_MS)
                .clamp(0.0, 1.0);
            let eased_out = ease_in_out_cubic(out_t);
            (1.0 - eased_out, eased_out)
        };

        Some(ToastFrame {
            alpha: (alpha_norm * 255.0).round().clamp(0.0, 255.0) as u8,
            offset_x_px: (slide_norm * slide_distance_px).round() as i32,
        })
    }
}

/// Independent Win32 click-through Toast `HWND` rendered via `UpdateLayeredWindow`.
pub struct ToastWindow {
    hwnd: HWND,
    hinstance: HINSTANCE,
    class_name_w: Vec<u16>,
    state: ToastState,
    cached_size: (i32, i32),
    cached_pos: (i32, i32),
    cached_scale: f32,
    cached_bgra: Vec<u8>,
    last_frame: Option<ToastFrame>,
    visible: bool,
    destroyed: bool,
}

impl ToastWindow {
    pub fn create() -> Result<Self, Win32Error> {
        let class_name_w = to_wide_null(TOAST_CLASS_NAME);
        let hmodule = unsafe { GetModuleHandleW(None) }
            .map_err(|e| Win32Error::from_windows_err("GetModuleHandleW", e))?;
        let hinstance = HINSTANCE(hmodule.0);

        let wc = WNDCLASSW {
            lpfnWndProc: Some(toast_wnd_proc),
            hInstance: hinstance,
            lpszClassName: PCWSTR(class_name_w.as_ptr()),
            ..Default::default()
        };

        let atom = unsafe { RegisterClassW(&wc) };
        if atom == 0 {
            return Err(Win32Error::from_last_error("RegisterClassW(Toast)"));
        }

        let ex_style = WS_EX_NOACTIVATE
            | WS_EX_TRANSPARENT
            | WS_EX_TOPMOST
            | WS_EX_TOOLWINDOW
            | WS_EX_LAYERED;

        let hwnd = unsafe {
            CreateWindowExW(
                ex_style,
                PCWSTR(class_name_w.as_ptr()),
                PCWSTR::null(),
                WS_POPUP,
                0,
                0,
                TOAST_BASE_WIDTH,
                TOAST_SINGLE_LINE_HEIGHT,
                None,
                None,
                Some(hinstance),
                None,
            )
        }
        .map_err(|e| {
            unsafe {
                let _ = UnregisterClassW(PCWSTR(class_name_w.as_ptr()), Some(hinstance));
            }
            Win32Error::from_windows_err("CreateWindowExW(Toast)", e)
        })?;

        Ok(Self {
            hwnd,
            hinstance,
            class_name_w,
            state: ToastState::new(),
            cached_size: (TOAST_BASE_WIDTH, TOAST_SINGLE_LINE_HEIGHT),
            cached_pos: (0, 0),
            cached_scale: 1.0,
            cached_bgra: Vec::new(),
            last_frame: None,
            visible: false,
            destroyed: false,
        })
    }

    pub fn hwnd(&self) -> HWND {
        self.hwnd
    }

    pub fn is_active(&self) -> bool {
        self.state.is_active()
    }

    /// Shows a non-activating, click-through notification card in the top-right corner of the
    /// active monitor without stealing focus from any fullscreen/borderless game.
    pub fn show_toast(
        &mut self,
        title: impl Into<String>,
        subtitle: impl Into<String>,
        kind: ToastKind,
    ) {
        let now = Instant::now();
        self.state.trigger(title, subtitle, kind, now);

        let fg = unsafe { GetForegroundWindow() };
        let monitor = monitor_rect_for_hwnd(if fg != HWND::default() && fg != self.hwnd {
            Some(fg)
        } else {
            None
        });

        let dpi = unsafe { GetDpiForWindow(self.hwnd) }.max(96);
        let scale = (dpi as f32) / 96.0;
        let has_subtitle = !self.state.subtitle.trim().is_empty();
        let base_h = if has_subtitle {
            TOAST_TWO_LINE_HEIGHT
        } else {
            TOAST_SINGLE_LINE_HEIGHT
        };
        let w = ((TOAST_BASE_WIDTH as f32) * scale).round() as i32;
        let h = ((base_h as f32) * scale).round() as i32;
        let margin = ((TOAST_MARGIN_PX as f32) * scale).round() as i32;

        let x = monitor.right - w - margin;
        let y = monitor.top + margin;

        self.cached_size = (w, h);
        self.cached_pos = (x, y);
        self.cached_scale = scale;
        self.cached_bgra = render_toast_premultiplied_bgra(
            w as u32,
            h as u32,
            scale,
            &self.state.title,
            &self.state.subtitle,
            self.state.kind,
        );

        let initial_offset = (TOAST_SLIDE_DISTANCE_PX * scale).round() as i32;
        let init_frame = ToastFrame {
            alpha: 1,
            offset_x_px: initial_offset,
        };
        self.last_frame = Some(init_frame);

        self.present_layered(init_frame);
        unsafe {
            let _ = SetWindowPos(
                self.hwnd,
                Some(HWND_TOPMOST),
                x + initial_offset,
                y,
                w,
                h,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
            let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
        }
        self.visible = true;
    }

    /// Advances smooth slide + fade animation; hides window with `SW_HIDE` once expired so idle CPU = 0%.
    pub fn tick(&mut self) {
        if !self.state.is_active() {
            if self.visible {
                unsafe {
                    let _ = ShowWindow(self.hwnd, SW_HIDE);
                }
                self.visible = false;
            }
            return;
        }

        let slide_px = TOAST_SLIDE_DISTANCE_PX * self.cached_scale;
        match self.state.evaluate_frame(Instant::now(), slide_px) {
            Some(frame) => {
                if self.last_frame != Some(frame) {
                    self.present_layered(frame);
                    self.last_frame = Some(frame);
                }
            }
            None => {
                if self.visible {
                    unsafe {
                        let _ = ShowWindow(self.hwnd, SW_HIDE);
                    }
                    self.visible = false;
                }
                self.last_frame = None;
            }
        }
    }

    fn present_layered(&self, frame: ToastFrame) {
        let (w, h) = self.cached_size;
        if w <= 0 || h <= 0 || self.cached_bgra.len() < (w as usize) * (h as usize) * 4 {
            return;
        }

        unsafe {
            let mem_dc = CreateCompatibleDC(None);
            if mem_dc.is_invalid() || mem_dc.0.is_null() {
                return;
            }

            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    biHeight: -h,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };

            let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
            let hbmp: HBITMAP = match CreateDIBSection(
                Some(mem_dc),
                &bmi,
                DIB_RGB_COLORS,
                &mut bits,
                None,
                0,
            ) {
                Ok(b) if !b.is_invalid() && !bits.is_null() => b,
                _ => {
                    let _ = DeleteDC(mem_dc);
                    return;
                }
            };

            std::ptr::copy_nonoverlapping(
                self.cached_bgra.as_ptr(),
                bits as *mut u8,
                (w as usize) * (h as usize) * 4,
            );

            let old = SelectObject(mem_dc, HGDIOBJ(hbmp.0));
            let pt_dst = POINT {
                x: self.cached_pos.0 + frame.offset_x_px,
                y: self.cached_pos.1,
            };
            let size = SIZE { cx: w, cy: h };
            let pt_src = POINT { x: 0, y: 0 };
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: frame.alpha,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };

            let _ = UpdateLayeredWindow(
                self.hwnd,
                None,
                Some(&pt_dst),
                Some(&size),
                Some(mem_dc),
                Some(&pt_src),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            );

            SelectObject(mem_dc, old);
            let _ = DeleteObject(HGDIOBJ(hbmp.0));
            let _ = DeleteDC(mem_dc);
        }
    }

    pub fn destroy_now(&mut self) {
        if !self.destroyed && self.hwnd != HWND::default() {
            self.destroyed = true;
            unsafe {
                let _ = DestroyWindow(self.hwnd);
                let _ = UnregisterClassW(PCWSTR(self.class_name_w.as_ptr()), Some(self.hinstance));
            }
            self.hwnd = HWND::default();
        }
    }
}

impl Drop for ToastWindow {
    fn drop(&mut self) {
        self.destroy_now();
    }
}

unsafe extern "system" fn toast_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// Rasterizes a refined rounded (`11 px`) matte-charcoal notification card with crisp 1 px border,
/// circular tinted icon badge + analytically anti-aliased status glyph, title, and optional subtitle.
fn render_toast_premultiplied_bgra(
    width: u32,
    height: u32,
    scale: f32,
    title: &str,
    subtitle: &str,
    kind: ToastKind,
) -> Vec<u8> {
    let w = width as usize;
    let h = height as usize;
    let mut buf = vec![0u8; w * h * 4];
    let radius = (11.0 * scale).min(height as f32 * 0.45);
    let (ar, ag, ab) = kind.accent_rgb();
    let (br, bg, bb) = kind.badge_bg_rgb();

    // Circular icon badge geometry on the left side.
    let badge_cx = 26.0 * scale;
    let badge_cy = (height as f32) * 0.5;
    let badge_r = 13.5 * scale;

    for y in 0..h {
        for x in 0..w {
            let px = x as f32 + 0.5;
            let py = y as f32 + 0.5;
            let cov = rounded_rect_coverage(px, py, width as f32, height as f32, radius);
            if cov <= 0.0 {
                continue;
            }

            let dist_edge =
                signed_distance_rounded_rect(px, py, width as f32, height as f32, radius);
            let border_w = 1.15 * scale;
            let border_cov = ((dist_edge + border_w) / 1.0).clamp(0.0, 1.0);

            // Base subtle vertical depth gradient (#1D1D20 -> #171719) + crisp #36363C border.
            let v_grad = (py / (height as f32).max(1.0)).clamp(0.0, 1.0);
            let base_r = 28.0 - 4.0 * v_grad;
            let base_g = 28.0 - 4.0 * v_grad;
            let base_b = 31.0 - 4.0 * v_grad;

            let mut r = base_r * (1.0 - border_cov) + 56.0 * border_cov;
            let mut g = base_g * (1.0 - border_cov) + 56.0 * border_cov;
            let mut b = base_b * (1.0 - border_cov) + 62.0 * border_cov;

            // Subtle 1px top highlight inside the border for refined elevation.
            if py >= border_w && py <= border_w + 1.1 * scale && dist_edge < -border_w {
                r += 7.0;
                g += 7.0;
                b += 8.0;
            }

            // Circular accent icon badge.
            let dx = px - badge_cx;
            let dy = py - badge_cy;
            let d_badge = (dx * dx + dy * dy).sqrt() - badge_r;
            let badge_cov = (0.5 - d_badge).clamp(0.0, 1.0);
            if badge_cov > 0.0 {
                // Soft fill + thin accent ring.
                let ring_cov = ((d_badge + 1.2 * scale) / 1.0).clamp(0.0, 1.0) * 0.45;
                let fill_r = (br as f32) * (1.0 - ring_cov) + (ar as f32) * ring_cov;
                let fill_g = (bg as f32) * (1.0 - ring_cov) + (ag as f32) * ring_cov;
                let fill_b = (bb as f32) * (1.0 - ring_cov) + (ab as f32) * ring_cov;

                r = r * (1.0 - badge_cov) + fill_r * badge_cov;
                g = g * (1.0 - badge_cov) + fill_g * badge_cov;
                b = b * (1.0 - badge_cov) + fill_b * badge_cov;

                // Crisp vector icon glyph inside the circular badge.
                let glyph_cov = toast_glyph_coverage(dx / scale, dy / scale, kind);
                if glyph_cov > 0.0 {
                    r = r * (1.0 - glyph_cov) + (ar as f32) * glyph_cov;
                    g = g * (1.0 - glyph_cov) + (ag as f32) * glyph_cov;
                    b = b * (1.0 - glyph_cov) + (ab as f32) * glyph_cov;
                }
            }

            let alpha = (255.0 * cov).clamp(0.0, 255.0);
            let a_norm = alpha / 255.0;
            let idx = (y * w + x) * 4;
            buf[idx] = (b.clamp(0.0, 255.0) * a_norm).round() as u8;
            buf[idx + 1] = (g.clamp(0.0, 255.0) * a_norm).round() as u8;
            buf[idx + 2] = (r.clamp(0.0, 255.0) * a_norm).round() as u8;
            buf[idx + 3] = alpha.round() as u8;
        }
    }

    // 2. Render balanced Segoe UI title and optional subtitle cleanly to the right of the badge.
    let left_pad = (48.0 * scale).round() as i32;
    let right_pad = (width as i32) - (16.0 * scale).round() as i32;
    let sub_trimmed = subtitle.trim();
    if sub_trimmed.is_empty() {
        let title_rect = RECT {
            left: left_pad,
            top: 0,
            right: right_pad,
            bottom: height as i32,
        };
        composite_gdi_text(
            &mut buf,
            width,
            height,
            title,
            title_rect,
            (14.0 * scale).round() as i32,
            true,
            (245, 245, 247),
        );
    } else {
        let title_rect = RECT {
            left: left_pad,
            top: (10.0 * scale).round() as i32,
            right: right_pad,
            bottom: (34.0 * scale).round() as i32,
        };
        let sub_rect = RECT {
            left: left_pad,
            top: (34.0 * scale).round() as i32,
            right: right_pad,
            bottom: (height as i32) - (10.0 * scale).round() as i32,
        };
        composite_gdi_text(
            &mut buf,
            width,
            height,
            title,
            title_rect,
            (13.5 * scale).round() as i32,
            true,
            (245, 245, 247),
        );
        composite_gdi_text(
            &mut buf,
            width,
            height,
            sub_trimmed,
            sub_rect,
            (11.5 * scale).round() as i32,
            false,
            (164, 166, 174),
        );
    }

    buf
}

/// Analytically anti-aliased SDF glyph coverage in logical coordinates relative to badge center.
fn toast_glyph_coverage(x: f32, y: f32, kind: ToastKind) -> f32 {
    let d = match kind {
        ToastKind::Success => {
            // Crisp checkmark
            let d1 = dist_point_segment(x, y, -4.4, 0.3, -1.2, 3.5);
            let d2 = dist_point_segment(x, y, -1.2, 3.5, 4.8, -3.2);
            d1.min(d2) - 1.05
        }
        ToastKind::Warning => {
            // Exclamation bar + dot
            let bar = dist_point_segment(x, y, 0.0, -4.2, 0.0, 1.0) - 1.05;
            let dot = ((x * x + (y - 3.8).powi(2)).sqrt()) - 1.15;
            bar.min(dot)
        }
        ToastKind::Error => {
            // Crisp X cross
            let d1 = dist_point_segment(x, y, -3.5, -3.5, 3.5, 3.5);
            let d2 = dist_point_segment(x, y, 3.5, -3.5, -3.5, 3.5);
            d1.min(d2) - 1.05
        }
        ToastKind::Info => {
            // Clean "i" stem + dot
            let dot = ((x * x + (y + 3.6).powi(2)).sqrt()) - 1.1;
            let stem = dist_point_segment(x, y, 0.0, -0.8, 0.0, 4.2) - 1.05;
            dot.min(stem)
        }
    };
    (0.65 - d).clamp(0.0, 1.0)
}

#[inline]
fn dist_point_segment(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let abx = bx - ax;
    let aby = by - ay;
    let apx = px - ax;
    let apy = py - ay;
    let denom = abx * abx + aby * aby;
    let t = if denom <= 1e-6 {
        0.0
    } else {
        ((apx * abx + apy * aby) / denom).clamp(0.0, 1.0)
    };
    let dx = apx - abx * t;
    let dy = apy - aby * t;
    (dx * dx + dy * dy).sqrt()
}

#[allow(clippy::too_many_arguments)]
fn composite_gdi_text(
    dst_bgra: &mut [u8],
    width: u32,
    height: u32,
    text: &str,
    mut rect: RECT,
    font_px: i32,
    bold: bool,
    rgb: (u8, u8, u8),
) {
    if text.is_empty() || width == 0 || height == 0 {
        return;
    }

    unsafe {
        let dc = CreateCompatibleDC(None);
        if dc.is_invalid() || dc.0.is_null() {
            return;
        }

        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width as i32,
                biHeight: -(height as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };

        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        let hbmp = match CreateDIBSection(Some(dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
            Ok(b) if !b.is_invalid() && !bits.is_null() => b,
            _ => {
                let _ = DeleteDC(dc);
                return;
            }
        };

        let byte_len = (width as usize) * (height as usize) * 4;
        std::ptr::write_bytes(bits as *mut u8, 0, byte_len);

        let face_w = to_wide_null("Segoe UI");
        let font = CreateFontW(
            -font_px.max(10),
            0,
            0,
            0,
            if bold { FW_SEMIBOLD.0 as i32 } else { FW_NORMAL.0 as i32 },
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            ANTIALIASED_QUALITY,
            (DEFAULT_PITCH.0 | FF_SWISS.0) as u32,
            PCWSTR(face_w.as_ptr()),
        );

        let old_bmp = SelectObject(dc, HGDIOBJ(hbmp.0));
        let old_font = SelectObject(dc, HGDIOBJ(font.0));
        let _ = SetBkMode(dc, TRANSPARENT);
        let _ = SetBkColor(dc, COLORREF(0));
        let _ = SetTextColor(dc, COLORREF(0x00FF_FFFF));

        let mut text_w: Vec<u16> = text.encode_utf16().collect();
        let _ = DrawTextW(
            dc,
            &mut text_w,
            &mut rect,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
        );

        let mask = std::slice::from_raw_parts(bits as *const u8, byte_len);
        let (tr, tg, tb) = rgb;

        for (dst_px, mask_px) in dst_bgra
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(mask.as_chunks::<4>().0.iter())
        {
            let cov = mask_px[2];
            if cov == 0 {
                continue;
            }
            let sa = (cov as f32) / 255.0;
            let inv_sa = 1.0 - sa;

            let out_b = (tb as f32) * sa + (dst_px[0] as f32) * inv_sa;
            let out_g = (tg as f32) * sa + (dst_px[1] as f32) * inv_sa;
            let out_r = (tr as f32) * sa + (dst_px[2] as f32) * inv_sa;
            let out_a = 255.0 * sa + (dst_px[3] as f32) * inv_sa;

            dst_px[0] = out_b.round().clamp(0.0, 255.0) as u8;
            dst_px[1] = out_g.round().clamp(0.0, 255.0) as u8;
            dst_px[2] = out_r.round().clamp(0.0, 255.0) as u8;
            dst_px[3] = out_a.round().clamp(0.0, 255.0) as u8;
        }

        SelectObject(dc, old_font);
        SelectObject(dc, old_bmp);
        let _ = DeleteObject(HGDIOBJ(font.0));
        let _ = DeleteObject(HGDIOBJ(hbmp.0));
        let _ = DeleteDC(dc);
    }
}

fn signed_distance_rounded_rect(px: f32, py: f32, w: f32, h: f32, radius: f32) -> f32 {
    let half_w = w * 0.5;
    let half_h = h * 0.5;
    let dx = (px - half_w).abs() - (half_w - radius);
    let dy = (py - half_h).abs() - (half_h - radius);
    let out_dist = (dx.max(0.0).powi(2) + dy.max(0.0).powi(2)).sqrt();
    let in_dist = dx.max(dy).min(0.0);
    out_dist + in_dist - radius
}

fn rounded_rect_coverage(px: f32, py: f32, w: f32, h: f32, radius: f32) -> f32 {
    let d = signed_distance_rounded_rect(px, py, w, h, radius);
    (0.5 - d).clamp(0.0, 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn toast_state_animates_slide_and_fade_smoothly_then_becomes_idle() {
        let t0 = Instant::now();
        let mut toast = ToastState::new();
        assert!(!toast.is_active());
        assert_eq!(toast.evaluate_frame(t0, 22.0), None);

        toast.trigger("Повтор сохранён", "clip.mp4", ToastKind::Success, t0);
        assert!(toast.is_active());

        // Start of slide-in: high positive x offset, low alpha.
        let f_start = toast
            .evaluate_frame(t0 + Duration::from_millis(20), 22.0)
            .unwrap();
        assert!(f_start.offset_x_px > 0 && f_start.offset_x_px <= 22);
        assert!(f_start.alpha > 0 && f_start.alpha < 255);

        // Midpoint of slide-in: moving closer to 0, alpha rising.
        let f_mid = toast
            .evaluate_frame(t0 + Duration::from_millis(90), 22.0)
            .unwrap();
        assert!(f_mid.offset_x_px < f_start.offset_x_px);
        assert!(f_mid.alpha > f_start.alpha);

        // Hold plateau: resting at offset 0 and full opacity 255.
        let f_hold = toast
            .evaluate_frame(t0 + Duration::from_millis(500), 22.0)
            .unwrap();
        assert_eq!(f_hold.alpha, 255);
        assert_eq!(f_hold.offset_x_px, 0);

        // Midpoint of fade-out: sliding back out right and fading down.
        let fade_out_mid_ms = (TOAST_FADE_IN_MS + TOAST_HOLD_MS + TOAST_FADE_OUT_MS * 0.5) as u64;
        let f_out = toast
            .evaluate_frame(t0 + Duration::from_millis(fade_out_mid_ms), 22.0)
            .unwrap();
        assert!(f_out.alpha > 0 && f_out.alpha < 255);
        assert!(f_out.offset_x_px > 0);

        // Expired -> None & inactive (0% CPU idle).
        let expired_ms = (TOAST_FADE_IN_MS + TOAST_HOLD_MS + TOAST_FADE_OUT_MS) as u64 + 50;
        assert_eq!(
            toast.evaluate_frame(t0 + Duration::from_millis(expired_ms), 22.0),
            None
        );
        assert!(!toast.is_active());
    }
}
