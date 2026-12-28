//! Native Win32 System Tray icon (`Shell_NotifyIconW`) with dynamic status icon, tooltip,
//! left-click overlay toggle, right-click context menu, and `TaskbarCreated` recovery.

use windows::core::PCWSTR;
use windows::Win32::Foundation::{HWND, POINT};
use windows::Win32::Graphics::Gdi::{
    CreateBitmap, CreateDIBSection, DeleteObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
    DIB_RGB_COLORS, HBITMAP, HGDIOBJ,
};
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY,
    NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconIndirect, CreatePopupMenu, DestroyIcon, DestroyMenu, GetCursorPos,
    PostMessageW, RegisterWindowMessageW, SetForegroundWindow, SetMenuDefaultItem, TrackPopupMenu,
    HICON, ICONINFO, MF_CHECKED, MF_SEPARATOR, MF_STRING, MF_UNCHECKED, TPM_BOTTOMALIGN,
    TPM_LEFTALIGN, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON, WM_APP, WM_CONTEXTMENU,
    WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP,
};
use windows::Win32::Foundation::{LPARAM, WPARAM};

use crate::platform::win32::{to_wide_null, Win32Error};

/// Custom window message ID used by `Shell_NotifyIconW` to notify the host HWND.
pub const TRAY_CALLBACK_MSG: u32 = WM_APP + 101;
const TRAY_ICON_UID: u32 = 0x5352_5301;

const CMD_OPEN_OVERLAY: u32 = 1001;
const CMD_TOGGLE_REPLAY: u32 = 1005;
const CMD_TOGGLE_RECORD: u32 = 1006;
const CMD_SCREENSHOT: u32 = 1007;
const CMD_OPEN_CLIPS_FOLDER: u32 = 1002;
const CMD_TOGGLE_AUTOSTART: u32 = 1003;
const CMD_EXIT: u32 = 1004;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayStatus {
    Ready,
    Recording,
    MicMuted,
    Warning,
}

impl TrayStatus {
    pub const fn badge_rgb(self) -> (u8, u8, u8) {
        match self {
            Self::Ready => (118, 185, 0),      // NVIDIA green (#76B900)
            Self::Recording => (229, 57, 53),  // Recording red
            Self::MicMuted => (148, 148, 148), // Muted neutral gray
            Self::Warning => (245, 166, 35),   // Warning amber
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    ToggleOverlay,
    ToggleInstantReplay,
    ToggleRecord,
    Screenshot,
    OpenClipsFolder,
    ToggleAutostart,
    Exit,
}

/// Registers the Explorer `"TaskbarCreated"` message so we can re-add the tray icon after
/// `explorer.exe` restarts.
pub fn taskbar_created_message_id() -> u32 {
    let w = to_wide_null("TaskbarCreated");
    unsafe { RegisterWindowMessageW(PCWSTR(w.as_ptr())) }
}

/// Formats the tray hover tooltip safely within Win32's 127-UTF16-unit `szTip` limit.
pub fn format_tray_tooltip(status: TrayStatus, overlay_hotkey: &str, hotkey_conflicts: usize) -> String {
    let state = match status {
        TrayStatus::Ready => format!("Готов ({overlay_hotkey})"),
        TrayStatus::Recording => format!("Идёт запись ({overlay_hotkey})"),
        TrayStatus::MicMuted => format!("Микрофон выкл. ({overlay_hotkey})"),
        TrayStatus::Warning => format!("Конфликт клавиш: {hotkey_conflicts}"),
    };
    let full = format!("ShadowRS — {state}");
    full.chars().take(126).collect()
}

/// Generates a 32x32 RGBA status icon bitmap (dark circular badge + bright inner ring + status core).
pub fn generate_tray_icon_rgba(status: TrayStatus) -> Vec<u8> {
    const SIZE: usize = 32;
    let mut pixels = vec![0u8; SIZE * SIZE * 4];
    let (ar, ag, ab) = status.badge_rgb();
    let center = 15.5_f32;

    for y in 0..SIZE {
        for x in 0..SIZE {
            let dx = x as f32 - center;
            let dy = y as f32 - center;
            let dist = (dx * dx + dy * dy).sqrt();
            let idx = (y * SIZE + x) * 4;

            if dist <= 14.5 {
                let edge_cov = (14.5 - dist).clamp(0.0, 1.0);
                let (r, g, b) = if (9.5..=12.2).contains(&dist) || dist <= 4.6 {
                    (ar, ag, ab)
                } else {
                    (20, 20, 20)
                };
                pixels[idx] = r;
                pixels[idx + 1] = g;
                pixels[idx + 2] = b;
                pixels[idx + 3] = (edge_cov * 255.0).round() as u8;
            }
        }
    }

    pixels
}

/// RAII wrapper around a Win32 system tray icon attached to `owner_hwnd`.
pub struct TrayIcon {
    owner_hwnd: HWND,
    hicon: HICON,
    status: TrayStatus,
    tooltip: String,
    added: bool,
}

impl TrayIcon {
    pub fn create(owner_hwnd: HWND, status: TrayStatus, tooltip: String) -> Result<Self, Win32Error> {
        let hicon = create_hicon_from_rgba(&generate_tray_icon_rgba(status), 32, 32)?;
        let mut this = Self {
            owner_hwnd,
            hicon,
            status,
            tooltip,
            added: false,
        };
        this.add_to_shell()?;
        Ok(this)
    }

    pub fn re_add_after_taskbar_restart(&mut self) -> Result<(), Win32Error> {
        self.added = false;
        self.add_to_shell()
    }

    /// Updates tray icon color and hover tooltip only when either actually changed.
    pub fn update_status(&mut self, status: TrayStatus, tooltip: String) -> Result<(), Win32Error> {
        if self.status == status && self.tooltip == tooltip && self.added {
            return Ok(());
        }

        if self.status != status {
            let new_icon = create_hicon_from_rgba(&generate_tray_icon_rgba(status), 32, 32)?;
            if !self.hicon.is_invalid() && !self.hicon.0.is_null() {
                unsafe {
                    let _ = DestroyIcon(self.hicon);
                }
            }
            self.hicon = new_icon;
            self.status = status;
        }
        self.tooltip = tooltip;

        let nid = self.build_nid();
        if !unsafe { Shell_NotifyIconW(NIM_MODIFY, &nid) }.as_bool() {
            // If Explorer restarted between checks, fall back to NIM_ADD.
            self.add_to_shell()?;
        }
        Ok(())
    }

    /// Processes a `TRAY_CALLBACK_MSG` mouse event (`lparam & 0xFFFF`), opening the context menu
    /// on right-click and returning the chosen `TrayAction`.
    pub fn handle_callback_event(
        &self,
        mouse_msg: u32,
        overlay_hotkey_label: &str,
        replay_armed: bool,
        manual_recording: bool,
        autostart_enabled: bool,
    ) -> Option<TrayAction> {
        match mouse_msg {
            WM_LBUTTONUP | WM_LBUTTONDBLCLK => Some(TrayAction::ToggleOverlay),
            WM_RBUTTONUP | WM_CONTEXTMENU => self.show_context_menu(
                overlay_hotkey_label,
                replay_armed,
                manual_recording,
                autostart_enabled,
            ),
            _ => None,
        }
    }

    fn show_context_menu(
        &self,
        overlay_hotkey_label: &str,
        replay_armed: bool,
        manual_recording: bool,
        autostart_enabled: bool,
    ) -> Option<TrayAction> {
        unsafe {
            let Ok(hmenu) = CreatePopupMenu() else {
                return None;
            };

            let open_label = to_wide_null(&format!("Открыть ShadowRS ({overlay_hotkey_label})"));
            let replay_label = to_wide_null("Мгновенный повтор");
            let rec_label = to_wide_null(if manual_recording {
                "Остановить запись"
            } else {
                "Начать запись"
            });
            let shot_label = to_wide_null("Снимок экрана");
            let folder_label = to_wide_null("Папка клипов");
            let autostart_label = to_wide_null("Автозапуск с Windows");
            let exit_label = to_wide_null("Выход");

            let _ = AppendMenuW(hmenu, MF_STRING, CMD_OPEN_OVERLAY as usize, PCWSTR(open_label.as_ptr()));
            let _ = SetMenuDefaultItem(hmenu, CMD_OPEN_OVERLAY, 0);
            let replay_check = if replay_armed { MF_CHECKED } else { MF_UNCHECKED };
            let _ = AppendMenuW(
                hmenu,
                MF_STRING | replay_check,
                CMD_TOGGLE_REPLAY as usize,
                PCWSTR(replay_label.as_ptr()),
            );
            let rec_check = if manual_recording { MF_CHECKED } else { MF_UNCHECKED };
            let _ = AppendMenuW(
                hmenu,
                MF_STRING | rec_check,
                CMD_TOGGLE_RECORD as usize,
                PCWSTR(rec_label.as_ptr()),
            );
            let _ = AppendMenuW(
                hmenu,
                MF_STRING,
                CMD_SCREENSHOT as usize,
                PCWSTR(shot_label.as_ptr()),
            );
            let _ = AppendMenuW(
                hmenu,
                MF_STRING,
                CMD_OPEN_CLIPS_FOLDER as usize,
                PCWSTR(folder_label.as_ptr()),
            );
            let check_flag = if autostart_enabled { MF_CHECKED } else { MF_UNCHECKED };
            let _ = AppendMenuW(
                hmenu,
                MF_STRING | check_flag,
                CMD_TOGGLE_AUTOSTART as usize,
                PCWSTR(autostart_label.as_ptr()),
            );
            let _ = AppendMenuW(hmenu, MF_SEPARATOR, 0, PCWSTR::null());
            let _ = AppendMenuW(hmenu, MF_STRING, CMD_EXIT as usize, PCWSTR(exit_label.as_ptr()));

            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            // Required by Windows docs so clicking outside dismisses the tray popup menu.
            let _ = SetForegroundWindow(self.owner_hwnd);

            let selected = TrackPopupMenu(
                hmenu,
                TPM_LEFTALIGN | TPM_BOTTOMALIGN | TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NONOTIFY,
                pt.x,
                pt.y,
                Some(0),
                self.owner_hwnd,
                None,
            );
            // Required by Microsoft KB Q135788 so subsequent clicks on the tray icon respond immediately.
            let _ = PostMessageW(Some(self.owner_hwnd), WM_NULL, WPARAM(0), LPARAM(0));
            let _ = DestroyMenu(hmenu);

            match selected.0 as u32 {
                CMD_OPEN_OVERLAY => Some(TrayAction::ToggleOverlay),
                CMD_TOGGLE_REPLAY => Some(TrayAction::ToggleInstantReplay),
                CMD_TOGGLE_RECORD => Some(TrayAction::ToggleRecord),
                CMD_SCREENSHOT => Some(TrayAction::Screenshot),
                CMD_OPEN_CLIPS_FOLDER => Some(TrayAction::OpenClipsFolder),
                CMD_TOGGLE_AUTOSTART => Some(TrayAction::ToggleAutostart),
                CMD_EXIT => Some(TrayAction::Exit),
                _ => None,
            }
        }
    }

    fn add_to_shell(&mut self) -> Result<(), Win32Error> {
        let nid = self.build_nid();
        if !unsafe { Shell_NotifyIconW(NIM_ADD, &nid) }.as_bool() {
            return Err(Win32Error::from_last_error("Shell_NotifyIconW(NIM_ADD)"));
        }
        self.added = true;
        Ok(())
    }

    fn build_nid(&self) -> NOTIFYICONDATAW {
        let mut tip = [0u16; 128];
        for (dst, ch) in tip.iter_mut().take(127).zip(self.tooltip.encode_utf16()) {
            *dst = ch;
        }
        NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.owner_hwnd,
            uID: TRAY_ICON_UID,
            uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
            uCallbackMessage: TRAY_CALLBACK_MSG,
            hIcon: self.hicon,
            szTip: tip,
            ..Default::default()
        }
    }
}

impl Drop for TrayIcon {
    fn drop(&mut self) {
        if self.added {
            let nid = NOTIFYICONDATAW {
                cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
                hWnd: self.owner_hwnd,
                uID: TRAY_ICON_UID,
                ..Default::default()
            };
            unsafe {
                let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
            }
            self.added = false;
        }
        if !self.hicon.is_invalid() && !self.hicon.0.is_null() {
            unsafe {
                let _ = DestroyIcon(self.hicon);
            }
            self.hicon = HICON::default();
        }
    }
}

fn create_hicon_from_rgba(rgba: &[u8], width: u32, height: u32) -> Result<HICON, Win32Error> {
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

    unsafe {
        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        let color_bmp: HBITMAP =
            CreateDIBSection(None, &bmi, DIB_RGB_COLORS, &mut bits, None, 0)
                .map_err(|e| Win32Error::from_windows_err("CreateDIBSection(TrayIcon)", e))?;
        if bits.is_null() {
            let _ = DeleteObject(HGDIOBJ(color_bmp.0));
            return Err(Win32Error::custom("CreateDIBSection(TrayIcon)", "null pixel buffer"));
        }

        let dst = std::slice::from_raw_parts_mut(bits as *mut u8, (width * height * 4) as usize);
        for (out_px, in_px) in dst
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(rgba.as_chunks::<4>().0.iter())
        {
            out_px[0] = in_px[2]; // B
            out_px[1] = in_px[1]; // G
            out_px[2] = in_px[0]; // R
            out_px[3] = in_px[3]; // A
        }

        let mask_bmp = CreateBitmap(width as i32, height as i32, 1, 1, None);
        let icon_info = ICONINFO {
            fIcon: true.into(),
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: mask_bmp,
            hbmColor: color_bmp,
        };

        let icon_res = CreateIconIndirect(&icon_info)
            .map_err(|e| Win32Error::from_windows_err("CreateIconIndirect(TrayIcon)", e));
        let _ = DeleteObject(HGDIOBJ(color_bmp.0));
        let _ = DeleteObject(HGDIOBJ(mask_bmp.0));
        icon_res
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tray_tooltip_respects_win32_length_limit_and_status() {
        let tip = format_tray_tooltip(TrayStatus::Ready, "Alt+Z", 0);
        assert!(tip.contains("Alt+Z"));
        assert!(tip.encode_utf16().count() < 128);

        let warn_tip = format_tray_tooltip(TrayStatus::Warning, "Alt+Z", 2);
        assert!(warn_tip.contains("2"));
    }

    #[test]
    fn tray_icon_rgba_has_valid_32x32_dimensions_and_transparency() {
        let rgba = generate_tray_icon_rgba(TrayStatus::Ready);
        assert_eq!(rgba.len(), 32 * 32 * 4);
        // Corner pixel (0,0) outside circle must be transparent.
        assert_eq!(rgba[3], 0);
        // Center pixel (16,16) must be opaque emerald.
        let center_idx = (16 * 32 + 16) * 4;
        assert_eq!(rgba[center_idx + 3], 255);
        assert_eq!(
            (rgba[center_idx], rgba[center_idx + 1], rgba[center_idx + 2]),
            TrayStatus::Ready.badge_rgb()
        );
    }
}
