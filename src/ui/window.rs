//! Native Win32 Overlay window host (`WS_POPUP`, `WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_LAYERED`),
//! PerMonitorV2 DPI awareness, 100% solid opaque NVIDIA-style frame (`DWMSBT_NONE`), single unified
//! panel + modal player modes, click-outside auto-close (`WM_ACTIVATE`), ~150 ms ease-out fade/slide
//! animation, honest focus restoration, and Win32 -> `egui::RawInput` bridge.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

use egui::{
    Event, Key, Modifiers, MouseWheelSource, MouseWheelUnit, PointerButton, Pos2, RawInput, Rect,
    Vec2,
};
use windows::core::{BOOL, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DwmSetWindowAttribute, DWMSBT_NONE, DWMWA_SYSTEMBACKDROP_TYPE, DWMWA_USE_IMMERSIVE_DARK_MODE,
    DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND, DWMWCP_ROUND,
};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{
    GetDpiForWindow, SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, ReleaseCapture, SetCapture, VIRTUAL_KEY, VK_BACK, VK_CONTROL, VK_DELETE, VK_DOWN,
    VK_END, VK_ESCAPE, VK_F1, VK_F12, VK_HOME, VK_INSERT, VK_LEFT, VK_MENU, VK_NEXT, VK_PRIOR,
    VK_RETURN, VK_RIGHT, VK_SHIFT, VK_SPACE, VK_TAB, VK_UP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetClientRect, GetForegroundWindow,
    GetWindowLongPtrW, LoadCursorW, LoadIconW, PostMessageW, PostQuitMessage, RegisterClassW,
    SetForegroundWindow, SetLayeredWindowAttributes, SetWindowLongPtrW, SetWindowPos, ShowWindow,
    UnregisterClassW, CS_HREDRAW, CS_VREDRAW, GWLP_USERDATA, HWND_TOPMOST, IDC_ARROW, LWA_ALPHA,
    SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SW_HIDE, SW_SHOW, WA_INACTIVE, WM_ACTIVATE, WM_CHAR,
    WM_CLOSE, WM_DESTROY, WM_DPICHANGED, WM_KEYDOWN, WM_KEYUP, WM_KILLFOCUS, WM_LBUTTONDOWN,
    WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL,
    WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SETFOCUS, WM_SIZE, WM_SYSKEYDOWN, WM_SYSKEYUP, WM_TIMER,
    WNDCLASSW, WS_EX_LAYERED, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};

use crate::config::{MOD_ALT_FLAG, MOD_CONTROL_FLAG, MOD_NOREPEAT_FLAG, MOD_SHIFT_FLAG};
use crate::engine::WM_ENGINE_WAKE;
use crate::logging::Subsystem;
use crate::platform::single_instance::{activate_window_message_id, INSTANCE_WINDOW_CLASS};
use crate::platform::tray::{taskbar_created_message_id, TRAY_CALLBACK_MSG};
use crate::platform::win32::{bring_hwnd_to_front, to_wide_null, Win32Error, WM_HOTKEY_WAKE};

pub const AUTO_EXIT_TIMER_ID: usize = 9001;

/// Duration of the overlay fade/slide animation in milliseconds (~150 ms).
pub const OVERLAY_ANIM_DURATION_MS: f32 = 150.0;
/// Horizontal slide-in distance from the left edge in logical pixels during panel open/close.
pub const OVERLAY_SLIDE_PX: f32 = 24.0;
/// Outer margin from monitor edges in logical pixels for the docked panel (0 = flush full-height).
pub const OVERLAY_OUTER_MARGIN_PX: f32 = 0.0;
/// 100% solid opaque window opacity (non-transparent overlay).
pub const OVERLAY_TARGET_ALPHA: u8 = 255;

/// Logical width for the single unified NVIDIA-style panel (fits 3 crisp 16:9 mini-gallery clips).
pub const PANEL_LOGICAL_WIDTH: f32 = 640.0;
pub const PLAYER_CENTERED_LOGICAL_WIDTH: f32 = 1320.0;
pub const PLAYER_CENTERED_LOGICAL_HEIGHT: f32 = 820.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverlayPanelMode {
    /// Single solid opaque left-docked NVIDIA-style panel hosting all screens (Home, Settings, Audio, Gallery).
    Panel,
    /// Dedicated centered video player & clip editor modal.
    PlayerCentered,
    /// Edge-to-edge fullscreen video player covering the active monitor.
    PlayerFullscreen,
}

/// Computes the physical Win32 `RECT` for the active `OverlayPanelMode` on `monitor`,
/// respecting Per-Monitor V2 DPI and guaranteeing valid non-clipped screen bounds.
pub fn compute_panel_rect(
    monitor: RECT,
    mode: OverlayPanelMode,
    pixels_per_point: f32,
) -> RECT {
    let mon_w = (monitor.right - monitor.left).max(360);
    let mon_h = (monitor.bottom - monitor.top).max(360);
    let ppp = if pixels_per_point.is_finite() && pixels_per_point > 0.25 {
        pixels_per_point
    } else {
        1.0
    };

    match mode {
        OverlayPanelMode::PlayerFullscreen => monitor,
        OverlayPanelMode::PlayerCentered => {
            let margin = (24.0 * ppp).round() as i32;
            let max_w = (mon_w - margin * 2).max(480);
            let max_h = (mon_h - margin * 2).max(360);
            let target_w = ((PLAYER_CENTERED_LOGICAL_WIDTH * ppp).round() as i32)
                .min(((mon_w as f32) * 0.86).round() as i32)
                .min(max_w)
                .max((680.0 * ppp).round() as i32)
                .min(max_w);
            let target_h = ((PLAYER_CENTERED_LOGICAL_HEIGHT * ppp).round() as i32)
                .min(((mon_h as f32) * 0.86).round() as i32)
                .min(max_h)
                .max((480.0 * ppp).round() as i32)
                .min(max_h);
            let left = monitor.left + (mon_w - target_w) / 2;
            let top = monitor.top + (mon_h - target_h) / 2;
            RECT {
                left,
                top,
                right: left + target_w,
                bottom: top + target_h,
            }
        }
        OverlayPanelMode::Panel => {
            let desired_px = (PANEL_LOGICAL_WIDTH * ppp).round() as i32;
            let max_px = ((mon_w as f32) * 0.55).round() as i32;
            let min_px = (360.0 * ppp).round() as i32;
            let panel_w = desired_px.min(max_px.max(min_px)).min(mon_w).max(320);

            // Flush edge-to-edge full monitor height with zero top/bottom/left margin.
            RECT {
                left: monitor.left,
                top: monitor.top,
                right: monitor.left + panel_w,
                bottom: monitor.bottom,
            }
        }
    }
}

/// Enables Per-Monitor V2 DPI awareness for the entire process.
pub fn enable_per_monitor_v2_dpi() {
    if let Err(err) =
        unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) }
    {
        crate::log_debug!(
            Subsystem::Ui,
            "SetProcessDpiAwarenessContext(PerMonitorV2) returned: {err}"
        );
    }
}

/// Smooth cubic ease-out curve (`0.0..=1.0 -> 0.0..=1.0`).
#[inline]
pub fn ease_out_cubic(t: f32) -> f32 {
    let clamped = t.clamp(0.0, 1.0);
    let inv = 1.0 - clamped;
    1.0 - inv * inv * inv
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverlayPhase {
    Hidden,
    Opening,
    Visible,
    Closing,
}

/// Pure animation state machine for the ~150 ms ease-out fade/slide transition.
#[derive(Debug, Clone)]
pub struct OverlayAnimation {
    phase: OverlayPhase,
    progress: f32,
    last_tick: Instant,
}

impl Default for OverlayAnimation {
    fn default() -> Self {
        Self::new()
    }
}

impl OverlayAnimation {
    pub fn new() -> Self {
        Self {
            phase: OverlayPhase::Hidden,
            progress: 0.0,
            last_tick: Instant::now(),
        }
    }

    pub fn phase(&self) -> OverlayPhase {
        self.phase
    }

    pub fn is_active_or_visible(&self) -> bool {
        self.phase != OverlayPhase::Hidden
    }

    pub fn is_animating(&self) -> bool {
        matches!(self.phase, OverlayPhase::Opening | OverlayPhase::Closing)
    }

    pub fn start_open(&mut self, now: Instant) {
        self.phase = OverlayPhase::Opening;
        self.last_tick = now;
    }

    pub fn start_close(&mut self, now: Instant) {
        if self.phase != OverlayPhase::Hidden {
            self.phase = OverlayPhase::Closing;
            self.last_tick = now;
        }
    }

    /// Advances animation clock. Returns `true` when a closing transition just finished
    /// and the window should now be hidden (`SW_HIDE`).
    pub fn tick(&mut self, now: Instant) -> bool {
        let dt_ms = now
            .saturating_duration_since(self.last_tick)
            .as_secs_f32()
            * 1000.0;
        self.last_tick = now;
        let step = (dt_ms / OVERLAY_ANIM_DURATION_MS).clamp(0.0, 1.0);

        match self.phase {
            OverlayPhase::Opening => {
                self.progress = (self.progress + step).min(1.0);
                if self.progress >= 1.0 {
                    self.phase = OverlayPhase::Visible;
                }
                false
            }
            OverlayPhase::Closing => {
                self.progress = (self.progress - step).max(0.0);
                if self.progress <= 0.0 {
                    self.phase = OverlayPhase::Hidden;
                    return true;
                }
                false
            }
            OverlayPhase::Visible | OverlayPhase::Hidden => false,
        }
    }

    /// Returns eased window opacity `0..=OVERLAY_TARGET_ALPHA` (255 = 100% solid opaque).
    pub fn alpha_u8(&self) -> u8 {
        (ease_out_cubic(self.progress) * (OVERLAY_TARGET_ALPHA as f32))
            .round()
            .clamp(0.0, OVERLAY_TARGET_ALPHA as f32) as u8
    }

    /// Returns horizontal slide-in offset in pixels (from `-OVERLAY_SLIDE_PX` on the left to `0`).
    pub fn slide_offset_px(&self, pixels_per_point: f32) -> i32 {
        let eased = ease_out_cubic(self.progress);
        (-OVERLAY_SLIDE_PX * (1.0 - eased) * pixels_per_point).round() as i32
    }
}

/// Raw Win32 key press captured for Settings hotkey rebinding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CapturedKeyChord {
    pub modifiers: u32,
    pub vk: u32,
}

/// Events forwarded from Win32 `WndProc` up to the application coordinator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowEvent {
    ActivateInstance,
    TrayMessage(u32),
    TaskbarCreated,
    CloseRequested,
    AutoExitTimer,
    Deactivated,
    Resized { width: u32, height: u32 },
    DpiChanged(u32),
    CapturedHotkey(CapturedKeyChord),
}

struct SharedWindowInbox {
    egui_events: Vec<Event>,
    window_events: VecDeque<WindowEvent>,
    pixels_per_point: f32,
    capture_hotkey_mode: bool,
    held_mouse_buttons: u8,
    activate_msg_id: u32,
    taskbar_created_msg_id: u32,
}

/// Native Win32 solid opaque Overlay window with click-outside close and honest focus restoration.
pub struct OverlayWindow {
    hwnd: HWND,
    hinstance: HINSTANCE,
    class_name_w: Vec<u16>,
    inbox: Box<RefCell<SharedWindowInbox>>,
    animation: OverlayAnimation,
    prev_foreground_hwnd: Option<HWND>,
    restore_focus_on_close: bool,
    shown_at: Instant,
    monitor_rect: RECT,
    base_rect: RECT,
    panel_mode: OverlayPanelMode,
    client_size: (u32, u32),
    dpi: u32,
    start_time: Instant,
    destroyed: bool,
}

impl OverlayWindow {
    /// Creates the hidden Overlay `HWND` (also serving as the single-instance sentinel window
    /// and system-tray owner window).
    pub fn create() -> Result<Self, Win32Error> {
        let class_name_w = to_wide_null(INSTANCE_WINDOW_CLASS);
        let title_w = to_wide_null("ShadowRS");

        let hmodule = unsafe { GetModuleHandleW(None) }
            .map_err(|e| Win32Error::from_windows_err("GetModuleHandleW", e))?;
        let hinstance = HINSTANCE(hmodule.0);

        let cursor = unsafe { LoadCursorW(None, IDC_ARROW) }.unwrap_or_default();
        let app_icon = unsafe {
            LoadIconW(Some(hinstance), PCWSTR(std::ptr::without_provenance(1)))
        }
        .unwrap_or_default();

        let wc = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(overlay_wnd_proc),
            hInstance: hinstance,
            hIcon: app_icon,
            hCursor: cursor,
            lpszClassName: PCWSTR(class_name_w.as_ptr()),
            ..Default::default()
        };

        let atom = unsafe { RegisterClassW(&wc) };
        if atom == 0 {
            return Err(Win32Error::from_last_error("RegisterClassW(Overlay)"));
        }

        let monitor_rect = monitor_rect_for_hwnd(None);
        let init_rect = compute_panel_rect(monitor_rect, OverlayPanelMode::Panel, 1.0);
        let init_w = (init_rect.right - init_rect.left).max(320);
        let init_h = (init_rect.bottom - init_rect.top).max(480);

        let ex_style = WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_LAYERED;
        let style = WS_POPUP;

        let hwnd = unsafe {
            CreateWindowExW(
                ex_style,
                PCWSTR(class_name_w.as_ptr()),
                PCWSTR(title_w.as_ptr()),
                style,
                init_rect.left,
                init_rect.top,
                init_w,
                init_h,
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
            Win32Error::from_windows_err("CreateWindowExW(Overlay)", e)
        })?;

        apply_dwm_opaque_frame(hwnd, false);
        let _ = unsafe { SetLayeredWindowAttributes(hwnd, COLORREF(0), 0, LWA_ALPHA) };

        let dpi = query_window_dpi(hwnd);
        let ppp = (dpi as f32) / 96.0;

        let inbox = Box::new(RefCell::new(SharedWindowInbox {
            egui_events: Vec::with_capacity(64),
            window_events: VecDeque::with_capacity(16),
            pixels_per_point: ppp,
            capture_hotkey_mode: false,
            held_mouse_buttons: 0,
            activate_msg_id: activate_window_message_id(),
            taskbar_created_msg_id: taskbar_created_message_id(),
        }));

        let inbox_ptr: *const RefCell<SharedWindowInbox> = &*inbox;
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, inbox_ptr as isize);
        }

        let client_size = query_client_size(hwnd);
        let now = Instant::now();

        Ok(Self {
            hwnd,
            hinstance,
            class_name_w,
            inbox,
            animation: OverlayAnimation::new(),
            prev_foreground_hwnd: None,
            restore_focus_on_close: true,
            shown_at: now,
            monitor_rect,
            base_rect: init_rect,
            panel_mode: OverlayPanelMode::Panel,
            client_size,
            dpi,
            start_time: now,
            destroyed: false,
        })
    }

    pub fn hwnd(&self) -> HWND {
        self.hwnd
    }

    /// Returns the window handle that had focus right before the overlay was opened.
    pub fn prev_foreground_hwnd(&self) -> Option<HWND> {
        self.prev_foreground_hwnd
    }

    pub fn client_size(&self) -> (u32, u32) {
        self.client_size
    }

    pub fn pixels_per_point(&self) -> f32 {
        (self.dpi as f32) / 96.0
    }

    pub fn is_visible_or_animating(&self) -> bool {
        self.animation.is_active_or_visible()
    }

    pub fn is_open_or_opening(&self) -> bool {
        matches!(
            self.animation.phase(),
            OverlayPhase::Opening | OverlayPhase::Visible
        )
    }

    pub fn elapsed_since_shown(&self) -> Duration {
        self.shown_at.elapsed()
    }

    pub fn set_capture_hotkey_mode(&self, enabled: bool) {
        self.inbox.borrow_mut().capture_hotkey_mode = enabled;
    }

    pub fn panel_mode(&self) -> OverlayPanelMode {
        self.panel_mode
    }

    /// Resizes and repositions the overlay when switching between `Panel`,
    /// `PlayerCentered`, and `PlayerFullscreen` modes.
    pub fn set_panel_mode(&mut self, mode: OverlayPanelMode) -> Option<(u32, u32)> {
        if self.panel_mode == mode {
            return None;
        }
        self.panel_mode = mode;
        let rounded = mode == OverlayPanelMode::PlayerCentered;
        apply_dwm_opaque_frame(self.hwnd, rounded);

        self.base_rect =
            compute_panel_rect(self.monitor_rect, self.panel_mode, self.pixels_per_point());
        let w = (self.base_rect.right - self.base_rect.left).max(320);
        let h = (self.base_rect.bottom - self.base_rect.top).max(320);
        let slide = if mode == OverlayPanelMode::Panel {
            self.animation.slide_offset_px(self.pixels_per_point())
        } else {
            0
        };
        unsafe {
            let _ = SetWindowPos(
                self.hwnd,
                Some(HWND_TOPMOST),
                self.base_rect.left + slide,
                self.base_rect.top,
                w,
                h,
                SWP_NOACTIVATE,
            );
        }
        self.client_size = query_client_size(self.hwnd);
        Some(self.client_size)
    }

    /// Opens the overlay docked to the left edge of the monitor hosting the active foreground
    /// game/window, saving its `HWND` for honest focus restoration.
    pub fn show(&mut self, toast_hwnd: Option<HWND>) {
        if matches!(
            self.animation.phase(),
            OverlayPhase::Opening | OverlayPhase::Visible
        ) {
            let _ = unsafe { SetForegroundWindow(self.hwnd) };
            return;
        }

        let fg = unsafe { GetForegroundWindow() };
        if fg != HWND::default() && fg != self.hwnd && toast_hwnd.is_none_or(|t| fg != t) {
            self.prev_foreground_hwnd = Some(fg);
        }

        self.panel_mode = OverlayPanelMode::Panel;
        self.restore_focus_on_close = true;
        apply_dwm_opaque_frame(self.hwnd, false);
        self.monitor_rect = monitor_rect_for_hwnd(self.prev_foreground_hwnd);

        unsafe {
            let _ = SetWindowPos(
                self.hwnd,
                Some(HWND_TOPMOST),
                self.monitor_rect.left,
                self.monitor_rect.top,
                PANEL_LOGICAL_WIDTH as i32,
                (self.monitor_rect.bottom - self.monitor_rect.top).max(480),
                SWP_NOACTIVATE,
            );
        }
        self.dpi = query_window_dpi(self.hwnd);
        let ppp = self.pixels_per_point();
        self.inbox.borrow_mut().pixels_per_point = ppp;

        self.base_rect = compute_panel_rect(self.monitor_rect, self.panel_mode, ppp);
        let w = (self.base_rect.right - self.base_rect.left).max(320);
        let h = (self.base_rect.bottom - self.base_rect.top).max(320);

        let now = Instant::now();
        self.shown_at = now;
        self.animation.start_open(now);
        let slide = self.animation.slide_offset_px(ppp);

        unsafe {
            let _ = SetWindowPos(
                self.hwnd,
                Some(HWND_TOPMOST),
                self.base_rect.left + slide,
                self.base_rect.top,
                w,
                h,
                SWP_NOACTIVATE,
            );
            let _ = SetLayeredWindowAttributes(
                self.hwnd,
                COLORREF(0),
                self.animation.alpha_u8(),
                LWA_ALPHA,
            );
            let _ = ShowWindow(self.hwnd, SW_SHOW);
            let _ = SetForegroundWindow(self.hwnd);
        }

        self.client_size = query_client_size(self.hwnd);
    }

    /// Starts the smooth ~150 ms fade/slide close transition and restores focus to the game.
    pub fn hide(&mut self) {
        self.hide_with_focus_restore(true);
    }

    /// Starts the smooth close transition WITHOUT stealing focus from whatever window the user clicked.
    pub fn hide_without_focus_restore(&mut self) {
        self.hide_with_focus_restore(false);
    }

    fn hide_with_focus_restore(&mut self, restore_focus: bool) {
        self.set_capture_hotkey_mode(false);
        self.restore_focus_on_close = restore_focus;
        if !restore_focus {
            self.prev_foreground_hwnd = None;
        }
        self.animation.start_close(Instant::now());
    }

    /// Immediately hides the overlay without waiting for animation and restores game focus.
    pub fn hide_immediate(&mut self) {
        self.set_capture_hotkey_mode(false);
        self.animation = OverlayAnimation::new();
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_HIDE);
        }
        self.restore_game_focus();
    }

    /// Advances open/close fade+slide animation and updates layered alpha / horizontal slide position.
    pub fn tick_animation(&mut self) {
        if !self.animation.is_animating() {
            return;
        }
        let finished_closing = self.animation.tick(Instant::now());
        if finished_closing {
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
            }
            if self.restore_focus_on_close {
                self.restore_game_focus();
            } else {
                self.prev_foreground_hwnd = None;
            }
            return;
        }

        let alpha = self.animation.alpha_u8();
        let slide = if self.panel_mode == OverlayPanelMode::Panel {
            self.animation.slide_offset_px(self.pixels_per_point())
        } else {
            0
        };
        unsafe {
            let _ = SetLayeredWindowAttributes(self.hwnd, COLORREF(0), alpha, LWA_ALPHA);
            let _ = SetWindowPos(
                self.hwnd,
                Some(HWND_TOPMOST),
                self.base_rect.left + slide,
                self.base_rect.top,
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
    }

    fn restore_game_focus(&mut self) {
        if let Some(prev) = self.prev_foreground_hwnd.take() {
            if let Err(err) = bring_hwnd_to_front(prev) {
                crate::log_debug!(
                    Subsystem::Ui,
                    "Skipped restoring focus to previous HWND: {err}"
                );
            }
        }
    }

    /// Clears any queued `Deactivated` events (e.g. after returning from a modal Windows folder picker).
    pub fn clear_pending_deactivated(&self) {
        self.inbox
            .borrow_mut()
            .window_events
            .retain(|ev| *ev != WindowEvent::Deactivated);
    }

    /// Drains non-egui Win32 events queued by `WndProc`.
    pub fn drain_window_events(&mut self) -> Vec<WindowEvent> {
        let mut out = Vec::new();
        {
            let mut inbox = self.inbox.borrow_mut();
            while let Some(ev) = inbox.window_events.pop_front() {
                out.push(ev);
            }
        }
        for ev in &out {
            match *ev {
                WindowEvent::Resized { width, height } => {
                    if width > 0 && height > 0 {
                        self.client_size = (width, height);
                    }
                }
                WindowEvent::DpiChanged(new_dpi) if new_dpi >= 48 => {
                    self.dpi = new_dpi;
                    self.inbox.borrow_mut().pixels_per_point = self.pixels_per_point();
                    self.base_rect = compute_panel_rect(
                        self.monitor_rect,
                        self.panel_mode,
                        self.pixels_per_point(),
                    );
                    self.client_size = query_client_size(self.hwnd);
                }
                _ => {}
            }
        }
        out
    }

    /// Builds an `egui::RawInput` for the current frame from queued Win32 mouse/keyboard events.
    pub fn take_egui_input(&mut self) -> RawInput {
        let ppp = self.pixels_per_point();
        let (w, h) = self.client_size;
        let logical_size = Vec2::new((w.max(1) as f32) / ppp, (h.max(1) as f32) / ppp);
        let events = {
            let mut inbox = self.inbox.borrow_mut();
            std::mem::take(&mut inbox.egui_events)
        };

        let mut raw = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, logical_size)),
            time: Some(self.start_time.elapsed().as_secs_f64()),
            events,
            focused: true,
            ..Default::default()
        };
        if let Some(vp) = raw.viewports.get_mut(&raw.viewport_id) {
            vp.native_pixels_per_point = Some(ppp);
        }
        raw
    }

    pub fn destroy_now(&mut self) {
        if !self.destroyed && self.hwnd != HWND::default() {
            self.destroyed = true;
            unsafe {
                SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0);
                let _ = DestroyWindow(self.hwnd);
                let _ = UnregisterClassW(PCWSTR(self.class_name_w.as_ptr()), Some(self.hinstance));
            }
            self.hwnd = HWND::default();
        }
    }
}

impl Drop for OverlayWindow {
    fn drop(&mut self) {
        self.destroy_now();
    }
}

/// Resolves the monitor rectangle containing `target_hwnd` (or the primary monitor if `None`).
pub fn monitor_rect_for_hwnd(target_hwnd: Option<HWND>) -> RECT {
    let hmon =
        unsafe { MonitorFromWindow(target_hwnd.unwrap_or_default(), MONITOR_DEFAULTTONEAREST) };
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if unsafe { GetMonitorInfoW(hmon, &mut info) }.as_bool() {
        info.rcMonitor
    } else {
        RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        }
    }
}

fn apply_dwm_opaque_frame(hwnd: HWND, rounded: bool) {
    let dark: BOOL = true.into();
    let _ = unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &dark as *const BOOL as *const core::ffi::c_void,
            std::mem::size_of::<BOOL>() as u32,
        )
    };

    let corner = if rounded {
        DWMWCP_ROUND
    } else {
        DWMWCP_DONOTROUND
    };
    let _ = unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &corner as *const _ as *const core::ffi::c_void,
            std::mem::size_of_val(&corner) as u32,
        )
    };

    let none_backdrop = DWMSBT_NONE;
    let _ = unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_SYSTEMBACKDROP_TYPE,
            &none_backdrop as *const _ as *const core::ffi::c_void,
            std::mem::size_of_val(&none_backdrop) as u32,
        )
    };
}

fn query_window_dpi(hwnd: HWND) -> u32 {
    let dpi = unsafe { GetDpiForWindow(hwnd) };
    if dpi >= 48 { dpi } else { 96 }
}

fn query_client_size(hwnd: HWND) -> (u32, u32) {
    let mut rect = RECT::default();
    if unsafe { GetClientRect(hwnd, &mut rect) }.is_ok() {
        (
            rect.right.saturating_sub(rect.left).max(1) as u32,
            rect.bottom.saturating_sub(rect.top).max(1) as u32,
        )
    } else {
        (1280, 720)
    }
}

fn current_modifiers() -> Modifiers {
    let ctrl = is_vk_down(VK_CONTROL);
    let shift = is_vk_down(VK_SHIFT);
    let alt = is_vk_down(VK_MENU);
    Modifiers {
        alt,
        ctrl,
        shift,
        mac_cmd: false,
        command: ctrl,
    }
}

fn current_win32_mod_mask() -> u32 {
    let mut mask = MOD_NOREPEAT_FLAG;
    if is_vk_down(VK_ALT_OR_MENU) {
        mask |= MOD_ALT_FLAG;
    }
    if is_vk_down(VK_CONTROL) {
        mask |= MOD_CONTROL_FLAG;
    }
    if is_vk_down(VK_SHIFT) {
        mask |= MOD_SHIFT_FLAG;
    }
    mask
}

const VK_ALT_OR_MENU: VIRTUAL_KEY = VK_MENU;

fn is_vk_down(vk: VIRTUAL_KEY) -> bool {
    (unsafe { GetKeyState(vk.0 as i32) } as u16 & 0x8000) != 0
}

fn is_modifier_vk(vk: u32) -> bool {
    matches!(vk, 0x10..=0x12 | 0x5B | 0x5C | 0xA0..=0xA5)
}

fn pointer_pos_from_lparam(lparam: LPARAM, ppp: f32) -> Pos2 {
    let x = (lparam.0 & 0xFFFF) as i16 as f32;
    let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
    let scale = ppp.max(0.1);
    Pos2::new(x / scale, y / scale)
}

/// Maps a Win32 Virtual-Key code (`VK_*`) to an `egui::Key`.
pub fn win32_vk_to_egui_key(vk: u32) -> Option<Key> {
    match vk {
        x if x == VK_DOWN.0 as u32 => Some(Key::ArrowDown),
        x if x == VK_LEFT.0 as u32 => Some(Key::ArrowLeft),
        x if x == VK_RIGHT.0 as u32 => Some(Key::ArrowRight),
        x if x == VK_UP.0 as u32 => Some(Key::ArrowUp),
        x if x == VK_ESCAPE.0 as u32 => Some(Key::Escape),
        x if x == VK_TAB.0 as u32 => Some(Key::Tab),
        x if x == VK_BACK.0 as u32 => Some(Key::Backspace),
        x if x == VK_RETURN.0 as u32 => Some(Key::Enter),
        x if x == VK_SPACE.0 as u32 => Some(Key::Space),
        x if x == VK_INSERT.0 as u32 => Some(Key::Insert),
        x if x == VK_DELETE.0 as u32 => Some(Key::Delete),
        x if x == VK_HOME.0 as u32 => Some(Key::Home),
        x if x == VK_END.0 as u32 => Some(Key::End),
        x if x == VK_PRIOR.0 as u32 => Some(Key::PageUp),
        x if x == VK_NEXT.0 as u32 => Some(Key::PageDown),
        0x30 => Some(Key::Num0),
        0x31 => Some(Key::Num1),
        0x32 => Some(Key::Num2),
        0x33 => Some(Key::Num3),
        0x34 => Some(Key::Num4),
        0x35 => Some(Key::Num5),
        0x36 => Some(Key::Num6),
        0x37 => Some(Key::Num7),
        0x38 => Some(Key::Num8),
        0x39 => Some(Key::Num9),
        0x41 => Some(Key::A),
        0x42 => Some(Key::B),
        0x43 => Some(Key::C),
        0x44 => Some(Key::D),
        0x45 => Some(Key::E),
        0x46 => Some(Key::F),
        0x47 => Some(Key::G),
        0x48 => Some(Key::H),
        0x49 => Some(Key::I),
        0x4A => Some(Key::J),
        0x4B => Some(Key::K),
        0x4C => Some(Key::L),
        0x4D => Some(Key::M),
        0x4E => Some(Key::N),
        0x4F => Some(Key::O),
        0x50 => Some(Key::P),
        0x51 => Some(Key::Q),
        0x52 => Some(Key::R),
        0x53 => Some(Key::S),
        0x54 => Some(Key::T),
        0x55 => Some(Key::U),
        0x56 => Some(Key::V),
        0x57 => Some(Key::W),
        0x58 => Some(Key::X),
        0x59 => Some(Key::Y),
        0x5A => Some(Key::Z),
        x if (VK_F1.0 as u32..=VK_F12.0 as u32).contains(&x) => match x - (VK_F1.0 as u32) {
            0 => Some(Key::F1),
            1 => Some(Key::F2),
            2 => Some(Key::F3),
            3 => Some(Key::F4),
            4 => Some(Key::F5),
            5 => Some(Key::F6),
            6 => Some(Key::F7),
            7 => Some(Key::F8),
            8 => Some(Key::F9),
            9 => Some(Key::F10),
            10 => Some(Key::F11),
            11 => Some(Key::F12),
            _ => None,
        },
        _ => None,
    }
}

unsafe extern "system" fn overlay_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<SharedWindowInbox>;
    if ptr.is_null() {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }

    let inbox_ref = &*ptr;
    let Ok(mut inbox) = inbox_ref.try_borrow_mut() else {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    };

    if inbox.activate_msg_id != 0 && msg == inbox.activate_msg_id {
        inbox.window_events.push_back(WindowEvent::ActivateInstance);
        let _ = PostMessageW(Some(hwnd), WM_HOTKEY_WAKE, WPARAM(0), LPARAM(0));
        return LRESULT(0);
    }
    if inbox.taskbar_created_msg_id != 0 && msg == inbox.taskbar_created_msg_id {
        inbox.window_events.push_back(WindowEvent::TaskbarCreated);
        let _ = PostMessageW(Some(hwnd), WM_HOTKEY_WAKE, WPARAM(0), LPARAM(0));
        return LRESULT(0);
    }

    let ppp = inbox.pixels_per_point;

    match msg {
        WM_HOTKEY_WAKE | WM_ENGINE_WAKE => LRESULT(0),
        WM_TIMER if wparam.0 == AUTO_EXIT_TIMER_ID => {
            inbox.window_events.push_back(WindowEvent::AutoExitTimer);
            LRESULT(0)
        }
        TRAY_CALLBACK_MSG => {
            inbox
                .window_events
                .push_back(WindowEvent::TrayMessage((lparam.0 & 0xFFFF) as u32));
            // Explorer delivers Shell_NotifyIcon callbacks via SendMessage/SendNotifyMessage,
            // which dispatches WndProc inside GetMessageW without returning from GetMessageW.
            // Posting a queued wake message guarantees the idle message loop wakes in 0 ms!
            let _ = PostMessageW(Some(hwnd), WM_HOTKEY_WAKE, WPARAM(0), LPARAM(0));
            LRESULT(0)
        }
        WM_ACTIVATE => {
            let state = (wparam.0 & 0xFFFF) as u32;
            if state == WA_INACTIVE {
                inbox.egui_events.push(Event::WindowFocused(false));
                inbox.window_events.push_back(WindowEvent::Deactivated);
            } else {
                inbox.egui_events.push(Event::WindowFocused(true));
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_SIZE => {
            let width = (lparam.0 & 0xFFFF) as u32;
            let height = ((lparam.0 >> 16) & 0xFFFF) as u32;
            inbox
                .window_events
                .push_back(WindowEvent::Resized { width, height });
            LRESULT(0)
        }
        WM_DPICHANGED => {
            let new_dpi = (wparam.0 & 0xFFFF) as u32;
            let suggested = lparam.0 as *const RECT;
            if !suggested.is_null() {
                let r = *suggested;
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    r.left,
                    r.top,
                    (r.right - r.left).max(1),
                    (r.bottom - r.top).max(1),
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            inbox.window_events.push_back(WindowEvent::DpiChanged(new_dpi));
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let pos = pointer_pos_from_lparam(lparam, ppp);
            inbox.egui_events.push(Event::PointerMoved(pos));
            LRESULT(0)
        }
        WM_LBUTTONDOWN | WM_LBUTTONUP | WM_RBUTTONDOWN | WM_RBUTTONUP | WM_MBUTTONDOWN
        | WM_MBUTTONUP => {
            let (button, pressed) = match msg {
                WM_LBUTTONDOWN => (PointerButton::Primary, true),
                WM_LBUTTONUP => (PointerButton::Primary, false),
                WM_RBUTTONDOWN => (PointerButton::Secondary, true),
                WM_RBUTTONUP => (PointerButton::Secondary, false),
                WM_MBUTTONDOWN => (PointerButton::Middle, true),
                _ => (PointerButton::Middle, false),
            };
            if pressed {
                if inbox.held_mouse_buttons == 0 {
                    let _ = SetCapture(hwnd);
                }
                inbox.held_mouse_buttons = inbox.held_mouse_buttons.saturating_add(1);
            } else {
                inbox.held_mouse_buttons = inbox.held_mouse_buttons.saturating_sub(1);
                if inbox.held_mouse_buttons == 0 {
                    let _ = ReleaseCapture();
                }
            }
            let pos = pointer_pos_from_lparam(lparam, ppp);
            inbox.egui_events.push(Event::PointerButton {
                pos,
                button,
                pressed,
                modifiers: current_modifiers(),
            });
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            let delta = ((wparam.0 >> 16) as i16) as f32 / 120.0;
            inbox.egui_events.push(Event::MouseWheel {
                unit: MouseWheelUnit::Line,
                delta: Vec2::new(0.0, delta * 3.0),
                modifiers: current_modifiers(),
                phase: egui::TouchPhase::Move,
                source: MouseWheelSource::Unknown,
            });
            LRESULT(0)
        }
        WM_MOUSEHWHEEL => {
            let delta = ((wparam.0 >> 16) as i16) as f32 / 120.0;
            inbox.egui_events.push(Event::MouseWheel {
                unit: MouseWheelUnit::Line,
                delta: Vec2::new(-delta * 3.0, 0.0),
                modifiers: current_modifiers(),
                phase: egui::TouchPhase::Move,
                source: MouseWheelSource::Unknown,
            });
            LRESULT(0)
        }
        WM_KEYDOWN | WM_SYSKEYDOWN | WM_KEYUP | WM_SYSKEYUP => {
            let pressed = matches!(msg, WM_KEYDOWN | WM_SYSKEYDOWN);
            let vk = wparam.0 as u32;
            let repeat = pressed && ((lparam.0 >> 30) & 1) != 0;

            if pressed && inbox.capture_hotkey_mode && !is_modifier_vk(vk) {
                inbox
                    .window_events
                    .push_back(WindowEvent::CapturedHotkey(CapturedKeyChord {
                        modifiers: current_win32_mod_mask(),
                        vk,
                    }));
                return LRESULT(0);
            }

            if let Some(key) = win32_vk_to_egui_key(vk) {
                inbox.egui_events.push(Event::Key {
                    key,
                    physical_key: Some(key),
                    pressed,
                    repeat,
                    modifiers: current_modifiers(),
                });
            }
            LRESULT(0)
        }
        WM_CHAR => {
            if !inbox.capture_hotkey_mode {
                if let Some(ch) = char::from_u32(wparam.0 as u32) {
                    if !ch.is_control() {
                        inbox.egui_events.push(Event::Text(ch.to_string()));
                    }
                }
            }
            LRESULT(0)
        }
        WM_SETFOCUS => {
            inbox.egui_events.push(Event::WindowFocused(true));
            LRESULT(0)
        }
        WM_KILLFOCUS => {
            inbox.egui_events.push(Event::WindowFocused(false));
            LRESULT(0)
        }
        WM_CLOSE => {
            inbox.window_events.push_back(WindowEvent::CloseRequested);
            LRESULT(0)
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ease_out_cubic_is_bounded_and_monotonic() {
        assert!((ease_out_cubic(0.0) - 0.0).abs() < 1e-6);
        assert!((ease_out_cubic(1.0) - 1.0).abs() < 1e-6);
        assert!(ease_out_cubic(0.5) > 0.5);
        assert_eq!(ease_out_cubic(-2.0), 0.0);
        assert_eq!(ease_out_cubic(5.0), 1.0);
    }

    #[test]
    fn overlay_animation_transitions_cleanly_over_150ms_and_idles_when_hidden() {
        let t0 = Instant::now();
        let mut anim = OverlayAnimation::new();
        assert_eq!(anim.phase(), OverlayPhase::Hidden);
        assert!(!anim.is_active_or_visible());
        assert_eq!(anim.alpha_u8(), 0);

        anim.start_open(t0);
        assert_eq!(anim.phase(), OverlayPhase::Opening);
        assert!(anim.is_animating());

        assert!(!anim.tick(t0 + Duration::from_millis(75)));
        assert!(anim.alpha_u8() > 160);
        assert!(anim.slide_offset_px(1.0) < 0);

        assert!(!anim.tick(t0 + Duration::from_millis(160)));
        assert_eq!(anim.phase(), OverlayPhase::Visible);
        assert!(!anim.is_animating());
        assert_eq!(anim.alpha_u8(), OVERLAY_TARGET_ALPHA);
        assert_eq!(anim.slide_offset_px(1.0), 0);

        anim.start_close(t0 + Duration::from_millis(200));
        assert!(!anim.tick(t0 + Duration::from_millis(275)));
        assert!(anim.tick(t0 + Duration::from_millis(365)));
        assert_eq!(anim.phase(), OverlayPhase::Hidden);
        assert!(!anim.is_active_or_visible());
    }

    #[test]
    fn compute_panel_rect_handles_unified_panel_centered_and_fullscreen() {
        let mon = RECT {
            left: 0,
            top: 0,
            right: 2560,
            bottom: 1440,
        };
        let panel = compute_panel_rect(mon, OverlayPanelMode::Panel, 1.0);
        assert_eq!(panel.left, 0);
        assert_eq!(panel.top, 0);
        assert_eq!(panel.bottom, 1440);
        assert_eq!(panel.right - panel.left, PANEL_LOGICAL_WIDTH as i32);

        let pc = compute_panel_rect(mon, OverlayPanelMode::PlayerCentered, 1.0);
        assert_eq!(pc.right - pc.left, PLAYER_CENTERED_LOGICAL_WIDTH as i32);
        assert_eq!(pc.bottom - pc.top, PLAYER_CENTERED_LOGICAL_HEIGHT as i32);
        let center_x = (pc.left + pc.right) / 2;
        let center_y = (pc.top + pc.bottom) / 2;
        assert!((center_x - 1280).abs() <= 1);
        assert!((center_y - 720).abs() <= 1);

        let pf = compute_panel_rect(mon, OverlayPanelMode::PlayerFullscreen, 1.0);
        assert_eq!(pf, mon);

        let mon_left = RECT {
            left: -1920,
            top: 0,
            right: 0,
            bottom: 1080,
        };
        let pc_hi = compute_panel_rect(mon_left, OverlayPanelMode::PlayerCentered, 1.5);
        assert!(pc_hi.left >= mon_left.left && pc_hi.right <= mon_left.right);
        assert!(pc_hi.top >= mon_left.top && pc_hi.bottom <= mon_left.bottom);
        assert_eq!(OVERLAY_TARGET_ALPHA, 255);
    }

    #[test]
    fn win32_vk_maps_common_navigation_and_function_keys() {
        assert_eq!(win32_vk_to_egui_key(VK_ESCAPE.0 as u32), Some(Key::Escape));
        assert_eq!(win32_vk_to_egui_key(0x5A), Some(Key::Z));
        assert_eq!(win32_vk_to_egui_key(VK_F1.0 as u32 + 9), Some(Key::F10));
        assert_eq!(win32_vk_to_egui_key(0xFF), None);
    }
}
