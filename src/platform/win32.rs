//! Win32 helpers: message-only HWND hotkey manager, safe window focus restoration,
//! active game process detection, autostart registry, Shell reveal/thumbnails,
//! and system microphone mute control.

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::{self, JoinHandle};

use crossbeam_channel::{bounded, Receiver, Sender};
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_CANCELLED, ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, HANDLE,
    HINSTANCE, HWND, LPARAM, LRESULT, SIZE, WIN32_ERROR, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    DeleteObject, GetDC, GetDIBits, GetObjectW, ReleaseDC, BITMAP, BITMAPINFO, BITMAPINFOHEADER,
    BI_RGB, DIB_RGB_COLORS, HBITMAP, HGDIOBJ,
};
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::Media::Audio::{
    eCapture, eCommunications, eConsole, IMMDeviceEnumerator, MMDeviceEnumerator,
};
use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_ALL};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Registry::{
    RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY,
    HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_SZ,
};
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS,
};
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::{
    FileOpenDialog, IFileOpenDialog, IShellItem, IShellItemImageFactory,
    SHCreateItemFromParsingName, SHOpenFolderAndSelectItems, SHParseDisplayName,
    FOS_FORCEFILESYSTEM, FOS_PATHMUSTEXIST, FOS_PICKFOLDERS, SIGDN_FILESYSPATH,
    SIIGBF_BIGGERSIZEOK, SIIGBF_THUMBNAILONLY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetForegroundWindow,
    GetMessageW, GetWindow, GetWindowLongPtrW, GetWindowLongW, GetWindowTextLengthW,
    GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible, PostMessageW,
    PostQuitMessage, RegisterClassW, SetForegroundWindow, SetWindowLongPtrW, ShowWindow,
    TranslateMessage, UnregisterClassW, GWL_EXSTYLE, GWLP_USERDATA, GW_HWNDNEXT, HWND_MESSAGE, MSG,
    SW_RESTORE, WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP, WM_CLOSE, WM_DESTROY, WM_HOTKEY, WNDCLASSW,
    WS_EX_TOOLWINDOW,
};

/// Custom Win32 message posted to the UI owner HWND whenever a global hotkey triggers,
/// waking an idle `GetMessageW` loop with zero polling.
pub const WM_HOTKEY_WAKE: u32 = WM_APP + 102;

use crate::config::{HotkeyBinding, HotkeyConfig};
use crate::logging::Subsystem;
use crate::platform::com::ComGuard;

const AUTOSTART_RUN_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const AUTOSTART_VALUE_NAME: &str = "ShadowRS";
const MAX_BITMAP_DIM: u32 = 16_384;

static HOTKEY_CLASS_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone)]
pub struct Win32Error {
    pub operation: &'static str,
    pub code: i32,
    pub message: String,
}

impl Win32Error {
    pub fn from_windows_err(operation: &'static str, err: windows::core::Error) -> Self {
        Self {
            operation,
            code: err.code().0,
            message: err.message(),
        }
    }

    pub fn from_win32(operation: &'static str, err: WIN32_ERROR) -> Self {
        let hr = err.to_hresult();
        Self {
            operation,
            code: hr.0,
            message: windows::core::Error::from(hr).message(),
        }
    }

    pub fn from_last_error(operation: &'static str) -> Self {
        // SAFETY: `GetLastError` reads thread-local Win32 error state.
        let err = unsafe { GetLastError() };
        Self::from_win32(operation, err)
    }

    pub fn custom(operation: &'static str, message: impl Into<String>) -> Self {
        Self {
            operation,
            code: 0,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for Win32Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} failed (0x{:08X}): {}",
            self.operation, self.code as u32, self.message
        )
    }
}

impl std::error::Error for Win32Error {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(i32)]
pub enum HotkeyAction {
    ToggleOverlay = 1,
    SaveReplay = 2,
    ToggleRecord = 3,
    Screenshot = 4,
    ToggleMicMute = 5,
}

impl HotkeyAction {
    pub const ALL: [Self; 5] = [
        Self::ToggleOverlay,
        Self::SaveReplay,
        Self::ToggleRecord,
        Self::Screenshot,
        Self::ToggleMicMute,
    ];

    pub fn from_id(id: i32) -> Option<Self> {
        match id {
            1 => Some(Self::ToggleOverlay),
            2 => Some(Self::SaveReplay),
            3 => Some(Self::ToggleRecord),
            4 => Some(Self::Screenshot),
            5 => Some(Self::ToggleMicMute),
            _ => None,
        }
    }

    pub fn binding_from(self, cfg: &HotkeyConfig) -> HotkeyBinding {
        match self {
            Self::ToggleOverlay => cfg.toggle_overlay,
            Self::SaveReplay => cfg.save_replay,
            Self::ToggleRecord => cfg.toggle_record,
            Self::Screenshot => cfg.screenshot,
            Self::ToggleMicMute => cfg.toggle_mic_mute,
        }
    }

    pub const fn display_name(self) -> &'static str {
        match self {
            Self::ToggleOverlay => "Открыть или скрыть оверлей",
            Self::SaveReplay => "Сохранить повтор",
            Self::ToggleRecord => "Начать или остановить запись",
            Self::Screenshot => "Сделать снимок экрана",
            Self::ToggleMicMute => "Включить или выключить микрофон",
        }
    }
}

#[derive(Debug, Clone)]
pub struct HotkeyRegistrationResult {
    pub action: HotkeyAction,
    pub binding: HotkeyBinding,
    pub status: Result<(), Win32Error>,
}

type HotkeyInitOutcome = Result<(isize, Vec<HotkeyRegistrationResult>), Win32Error>;

struct HotkeyWindowState {
    tx: Sender<HotkeyAction>,
    registered_ids: Vec<i32>,
    wake_hwnd_raw: isize,
}

/// Manages global Win32 hotkeys on a dedicated thread with a message-only `HWND`.
///
/// Guarantees:
/// - Every `RegisterHotKey` call is checked and reported back with exact `HRESULT` / Win32 error.
/// - Clean deterministic shutdown via `PostMessageW(hwnd, WM_CLOSE, ...)` + `JoinHandle::join()`.
/// - Message loop checks `GetMessageW > 0` so `ret == -1` breaks cleanly instead of spinning.
pub struct HotkeyManager {
    hwnd_raw: isize,
    thread: Option<JoinHandle<()>>,
    registration_results: Vec<HotkeyRegistrationResult>,
}

impl HotkeyManager {
    /// Starts the hotkey thread, creates a message-only `HWND`, and registers every binding
    /// from `config` (or pass `None` to start the message-only window with zero global hotkeys).
    pub fn start(
        config: Option<HotkeyConfig>,
        event_tx: Sender<HotkeyAction>,
    ) -> Result<Self, Win32Error> {
        Self::start_with_wake(config, event_tx, None)
    }

    /// Starts the hotkey thread and optionally posts `WM_HOTKEY_WAKE` to `wake_hwnd` on each
    /// hotkey press so the main UI loop can sleep in `GetMessageW` at 0% CPU when hidden.
    pub fn start_with_wake(
        config: Option<HotkeyConfig>,
        event_tx: Sender<HotkeyAction>,
        wake_hwnd: Option<HWND>,
    ) -> Result<Self, Win32Error> {
        let (init_tx, init_rx): (Sender<HotkeyInitOutcome>, Receiver<HotkeyInitOutcome>) = bounded(1);
        let wake_raw = wake_hwnd.map_or(0, |h| h.0 as isize);

        let handle = thread::Builder::new()
            .name("shadowrs-hotkeys".to_string())
            .spawn(move || hotkey_thread_main(config, event_tx, init_tx, wake_raw))
            .map_err(|e| Win32Error::custom("spawn hotkey thread", e.to_string()))?;

        match init_rx.recv() {
            Ok(Ok((hwnd_raw, registration_results))) => Ok(Self {
                hwnd_raw,
                thread: Some(handle),
                registration_results,
            }),
            Ok(Err(err)) => {
                let _ = handle.join();
                Err(err)
            }
            Err(_) => {
                let _ = handle.join();
                Err(Win32Error::custom(
                    "hotkey thread init",
                    "hotkey thread terminated before reporting initialization status",
                ))
            }
        }
    }

    pub fn registration_results(&self) -> &[HotkeyRegistrationResult] {
        &self.registration_results
    }

    pub fn hwnd(&self) -> HWND {
        HWND(self.hwnd_raw as *mut core::ffi::c_void)
    }

    /// Gracefully closes the message-only window and joins the hotkey thread.
    pub fn stop(mut self) {
        self.shutdown_inner();
    }

    fn shutdown_inner(&mut self) {
        if self.hwnd_raw != 0 {
            let hwnd = HWND(self.hwnd_raw as *mut core::ffi::c_void);
            // SAFETY: Posting WM_CLOSE to our own message-only HWND is thread-safe.
            let _ = unsafe { PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)) };
            self.hwnd_raw = 0;
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for HotkeyManager {
    fn drop(&mut self) {
        self.shutdown_inner();
    }
}

fn hotkey_thread_main(
    config: Option<HotkeyConfig>,
    event_tx: Sender<HotkeyAction>,
    init_tx: Sender<HotkeyInitOutcome>,
    wake_hwnd_raw: isize,
) {
    let seq = HOTKEY_CLASS_SEQ.fetch_add(1, Ordering::Relaxed);
    let class_name = format!("ShadowRS_HotkeySink_{}_{seq}", std::process::id());
    let class_wide = to_wide_null(&class_name);

    // SAFETY: `GetModuleHandleW(None)` returns the current executable module handle.
    let hmodule = match unsafe { GetModuleHandleW(None) } {
        Ok(m) => m,
        Err(e) => {
            let _ = init_tx.send(Err(Win32Error::from_windows_err("GetModuleHandleW", e)));
            return;
        }
    };
    let hinstance = HINSTANCE(hmodule.0);

    let wc = WNDCLASSW {
        lpfnWndProc: Some(hotkey_wnd_proc),
        hInstance: hinstance,
        lpszClassName: PCWSTR(class_wide.as_ptr()),
        ..Default::default()
    };

    // SAFETY: `wc` is valid and `class_wide` remains alive until after `UnregisterClassW`.
    let atom = unsafe { RegisterClassW(&wc) };
    if atom == 0 {
        let _ = init_tx.send(Err(Win32Error::from_last_error("RegisterClassW")));
        return;
    }

    // SAFETY: Creates a dedicated message-only window (`HWND_MESSAGE`).
    let hwnd = match unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(class_wide.as_ptr()),
            PCWSTR::null(),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(hinstance),
            None,
        )
    } {
        Ok(h) if h != HWND::default() => h,
        Ok(_) => {
            let err = Win32Error::from_last_error("CreateWindowExW(HWND_MESSAGE)");
            unsafe {
                let _ = UnregisterClassW(PCWSTR(class_wide.as_ptr()), Some(hinstance));
            }
            let _ = init_tx.send(Err(err));
            return;
        }
        Err(e) => {
            unsafe {
                let _ = UnregisterClassW(PCWSTR(class_wide.as_ptr()), Some(hinstance));
            }
            let _ = init_tx.send(Err(Win32Error::from_windows_err(
                "CreateWindowExW(HWND_MESSAGE)",
                e,
            )));
            return;
        }
    };

    let mut registered_ids = Vec::new();
    let mut results = Vec::new();

    if let Some(cfg) = config {
        for action in HotkeyAction::ALL {
            let binding = action.binding_from(&cfg);
            let id = action as i32;
            // SAFETY: `hwnd` is owned by this thread; `RegisterHotKey` reports errors explicitly.
            let res = unsafe {
                RegisterHotKey(
                    Some(hwnd),
                    id,
                    HOT_KEY_MODIFIERS(binding.modifiers),
                    binding.vk,
                )
            };
            let status = match res {
                Ok(()) => {
                    registered_ids.push(id);
                    Ok(())
                }
                Err(e) => {
                    let werr = Win32Error::from_windows_err("RegisterHotKey", e);
                    crate::log_warn!(
                        Subsystem::Hotkeys,
                        "Failed to register '{}' (mod=0x{:X}, vk=0x{:X}): {}",
                        action.display_name(),
                        binding.modifiers,
                        binding.vk,
                        werr
                    );
                    Err(werr)
                }
            };
            results.push(HotkeyRegistrationResult {
                action,
                binding,
                status,
            });
        }
    }

    let state = Box::new(HotkeyWindowState {
        tx: event_tx,
        registered_ids,
        wake_hwnd_raw,
    });
    let state_ptr = Box::into_raw(state);
    // SAFETY: `hwnd` was created on this thread and `state_ptr` is reclaimed in `WM_DESTROY`
    // or right after the message loop exits if `WM_DESTROY` did not run.
    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, state_ptr as isize);
    }

    let _ = init_tx.send(Ok((hwnd.0 as isize, results)));

    let mut msg = MSG::default();
    loop {
        // SAFETY: Standard Win32 message loop; strictly checks `ret.0 > 0` so `-1` never spins.
        let ret = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if ret.0 == 0 {
            break;
        }
        if ret.0 < 0 {
            let err = Win32Error::from_last_error("GetMessageW");
            crate::log_error!(Subsystem::Hotkeys, "Hotkey message loop error: {err}");
            // Ensure the window is torn down on fatal GetMessageW failure.
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            break;
        }
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    // Reclaim boxed state if `WM_DESTROY` somehow didn't clear GWLP_USERDATA.
    unsafe {
        if IsWindow(Some(hwnd)).as_bool() {
            let remaining = SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            if remaining != 0 {
                drop(Box::from_raw(remaining as *mut HotkeyWindowState));
            }
            let _ = DestroyWindow(hwnd);
        }
        let _ = UnregisterClassW(PCWSTR(class_wide.as_ptr()), Some(hinstance));
    }
}

unsafe extern "system" fn hotkey_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_HOTKEY => {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const HotkeyWindowState;
            if !ptr.is_null() {
                if let Some(action) = HotkeyAction::from_id(wparam.0 as i32) {
                    let state = &*ptr;
                    let _ = state.tx.try_send(action);
                    if state.wake_hwnd_raw != 0 {
                        let target = HWND(state.wake_hwnd_raw as *mut core::ffi::c_void);
                        let _ = PostMessageW(Some(target), WM_HOTKEY_WAKE, WPARAM(action as usize), LPARAM(0));
                    }
                }
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            let ptr = SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) as *mut HotkeyWindowState;
            if !ptr.is_null() {
                let state = Box::from_raw(ptr);
                for id in &state.registered_ids {
                    let _ = UnregisterHotKey(Some(hwnd), *id);
                }
            }
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// Decoded RGBA8 image buffer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RgbaImage {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

/// Overflow-safe byte size calculation for an RGBA8 image (`width * height * 4`).
pub fn checked_rgba_byte_len(width: u32, height: u32) -> Option<usize> {
    if width == 0 || height == 0 || width > MAX_BITMAP_DIM || height > MAX_BITMAP_DIM {
        return None;
    }
    usize::try_from(width)
        .ok()?
        .checked_mul(usize::try_from(height).ok()?)?
        .checked_mul(4)
}

/// Converts a 32-bit BGRA pixel buffer to RGBA in place.
///
/// Preserves real per-pixel alpha whenever at least one pixel has a non-zero alpha channel.
/// Only when **every** pixel has `alpha == 0` (legacy opaque 32bpp GDI DIB with unused alpha byte)
/// is the alpha channel promoted to `255`.
pub fn bgra_to_rgba_in_place(pixels: &mut [u8]) {
    let mut any_nonzero_alpha = false;
    for chunk in pixels.as_chunks_mut::<4>().0 {
        chunk.swap(0, 2); // B <-> R
        if chunk[3] != 0 {
            any_nonzero_alpha = true;
        }
    }

    if !any_nonzero_alpha {
        for chunk in pixels.as_chunks_mut::<4>().0 {
            chunk[3] = 255;
        }
    }
}

/// Extracts RGBA8 pixels from a GDI `HBITMAP` safely (checked dimensions/byte length and
/// alpha-preserving BGRA->RGBA conversion).
pub fn hbitmap_to_rgba(hbitmap: HBITMAP) -> Result<RgbaImage, Win32Error> {
    if hbitmap.is_invalid() || hbitmap.0.is_null() {
        return Err(Win32Error::custom("hbitmap_to_rgba", "HBITMAP is null"));
    }

    let mut bm = BITMAP::default();
    // SAFETY: `bm` is sized to `size_of::<BITMAP>()`.
    let got = unsafe {
        GetObjectW(
            HGDIOBJ(hbitmap.0),
            std::mem::size_of::<BITMAP>() as i32,
            Some(&mut bm as *mut BITMAP as *mut core::ffi::c_void),
        )
    };
    if got == 0 {
        return Err(Win32Error::from_last_error("GetObjectW(BITMAP)"));
    }

    let width = u32::try_from(bm.bmWidth)
        .map_err(|_| Win32Error::custom("hbitmap_to_rgba", "negative bitmap width"))?;
    let height = bm.bmHeight.unsigned_abs();
    let byte_len = checked_rgba_byte_len(width, height).ok_or_else(|| {
        Win32Error::custom(
            "hbitmap_to_rgba",
            format!("invalid or oversized bitmap dimensions: {width}x{height}"),
        )
    })?;

    let mut bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width as i32,
            biHeight: -(height as i32), // Negative height requests top-down scanline order.
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };

    let mut pixels = vec![0u8; byte_len];

    // SAFETY: Acquire screen DC and guarantee `ReleaseDC` before returning.
    let hdc = unsafe { GetDC(None) };
    if hdc.is_invalid() || hdc.0.is_null() {
        return Err(Win32Error::from_last_error("GetDC(None)"));
    }

    let scanlines = unsafe {
        GetDIBits(
            hdc,
            hbitmap,
            0,
            height,
            Some(pixels.as_mut_ptr() as *mut core::ffi::c_void),
            &mut bmi,
            DIB_RGB_COLORS,
        )
    };
    unsafe {
        let _ = ReleaseDC(None, hdc);
    }

    if scanlines == 0 {
        return Err(Win32Error::from_last_error("GetDIBits"));
    }

    bgra_to_rgba_in_place(&mut pixels);

    Ok(RgbaImage {
        width,
        height,
        pixels,
    })
}

/// Safely restores foreground focus to a previously active window (e.g. when closing `Alt+Z`).
///
/// - Verifies `IsWindow(hwnd)` first so stale handles are rejected.
/// - Calls `ShowWindow(SW_RESTORE)` **only** when `IsIconic(hwnd)` is true, so maximized or
///   borderless-fullscreen game windows are never shrunk out of maximize state.
pub fn bring_hwnd_to_front(hwnd: HWND) -> Result<(), Win32Error> {
    if hwnd == HWND::default() {
        return Err(Win32Error::custom("bring_hwnd_to_front", "HWND is null"));
    }

    // SAFETY: `IsWindow` safely validates any HWND value.
    if !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
        return Err(Win32Error::custom(
            "bring_hwnd_to_front",
            "target HWND is no longer a valid window",
        ));
    }

    // SAFETY: Only restore minimized windows; never touch maximized windows.
    if unsafe { IsIconic(hwnd) }.as_bool() {
        let _ = unsafe { ShowWindow(hwnd, SW_RESTORE) };
    }

    // SAFETY: Validated HWND.
    if !unsafe { SetForegroundWindow(hwnd) }.as_bool() {
        return Err(Win32Error::from_last_error("SetForegroundWindow"));
    }

    Ok(())
}

#[derive(Debug, Clone)]
pub struct ForegroundWindowInfo {
    pub hwnd: HWND,
    pub pid: u32,
    pub window_title: String,
    pub exe_path: Option<PathBuf>,
    pub game_label: String,
}

/// Inspects the currently focused window to identify the active game/application name,
/// never returning ShadowRS itself.
pub fn get_foreground_window_info() -> Option<ForegroundWindowInfo> {
    get_game_info_for_hwnd(None)
}

/// Identifies the active game/application behind `preferred_hwnd` (e.g. the game window that
/// had focus right before the ShadowRS overlay was opened) or the current foreground window.
/// Always skips ShadowRS's own process so clips are never filed under a `"shadowrs"` folder.
pub fn get_game_info_for_hwnd(preferred_hwnd: Option<HWND>) -> Option<ForegroundWindowInfo> {
    let self_pid = std::process::id();

    let candidate_hwnd = preferred_hwnd
        .filter(|&h| is_foreign_valid_window(h, self_pid))
        .or_else(|| {
            let fg = unsafe { GetForegroundWindow() };
            if is_foreign_valid_window(fg, self_pid) {
                Some(fg)
            } else {
                find_top_visible_foreign_window(fg, self_pid)
            }
        })?;

    let mut pid: u32 = 0;
    unsafe {
        let _ = GetWindowThreadProcessId(candidate_hwnd, Some(&mut pid));
    }
    if pid == 0 || pid == self_pid {
        return None;
    }

    let window_title = read_window_title(candidate_hwnd);
    let exe_path = query_process_image_path(pid);
    let exe_stem = exe_path
        .as_ref()
        .and_then(|p| p.file_stem())
        .and_then(OsStr::to_str);

    let game_label = resolve_game_folder_name(exe_stem, &window_title);

    Some(ForegroundWindowInfo {
        hwnd: candidate_hwnd,
        pid,
        window_title,
        exe_path,
        game_label,
    })
}

fn is_foreign_valid_window(hwnd: HWND, self_pid: u32) -> bool {
    if hwnd == HWND::default() || !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
        return false;
    }
    let mut pid = 0u32;
    unsafe {
        let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    pid != 0 && pid != self_pid
}

fn find_top_visible_foreign_window(start: HWND, self_pid: u32) -> Option<HWND> {
    let mut cur = start;
    for _ in 0..64 {
        let Ok(next) = (unsafe { GetWindow(cur, GW_HWNDNEXT) }) else {
            break;
        };
        if next == HWND::default() {
            break;
        }
        cur = next;
        if !unsafe { IsWindowVisible(cur) }.as_bool() || unsafe { IsIconic(cur) }.as_bool() {
            continue;
        }
        let ex_style = unsafe { GetWindowLongW(cur, GWL_EXSTYLE) } as u32;
        if (ex_style & WS_EX_TOOLWINDOW.0) != 0 {
            continue;
        }
        if is_foreign_valid_window(cur, self_pid) {
            return Some(cur);
        }
    }
    None
}

/// Resolves a clean NVIDIA-style game folder name (e.g. `"Counter-Strike 2"`, `"Dota 2"`,
/// `"VALORANT"`, or `"Desktop"` for shells, browsers, terminals, messengers, and ShadowRS itself).
pub fn resolve_game_folder_name(exe_stem: Option<&str>, window_title: &str) -> String {
    let raw_stem = exe_stem.unwrap_or("").trim();
    let lower = raw_stem.to_ascii_lowercase();
    let title = window_title.trim();
    let title_lower = title.to_ascii_lowercase();

    // 1. Known desktop/shell/browser/chat/IDE/launcher processes always map cleanly to "Desktop".
    const DESKTOP_PROCS: &[&str] = &[
        "",
        "shadowrs",
        "explorer",
        "shellexperiencehost",
        "startmenuexperiencehost",
        "searchhost",
        "searchapp",
        "applicationframehost",
        "lockapp",
        "dwm",
        "taskmgr",
        "windowsterminal",
        "powershell",
        "pwsh",
        "cmd",
        "conhost",
        "notepad",
        "regedit",
        "control",
        "systemsettings",
        "mstsc",
        "msiexec",
        "chrome",
        "msedge",
        "firefox",
        "opera",
        "opera_gx",
        "brave",
        "browser",
        "vivaldi",
        "discord",
        "discordptb",
        "discordcanary",
        "telegram",
        "spotify",
        "yandexmusic",
        "code",
        "devenv",
        "cursor",
        "steam",
        "steamwebhelper",
        "epicgameslauncher",
        "battle.net",
        "riotclientux",
        "riotclientservices",
        "ubisoftconnect",
        "upc",
        "eadesktop",
        "obs64",
        "vlc",
        "mpv",
    ];
    if DESKTOP_PROCS.contains(&lower.as_str()) {
        return "Desktop".to_string();
    }

    // 2. Well-known PC games mapped to clean canonical folder names.
    let known_game = match lower.as_str() {
        "cs2" => Some("Counter-Strike 2"),
        "csgo" => Some("Counter-Strike Global Offensive"),
        "dota2" => Some("Dota 2"),
        "valorant" | "valorant-win64-shipping" => Some("VALORANT"),
        "r5apex" | "r5apex_dx12" => Some("Apex Legends"),
        "gta5" | "gta5_enhanced" | "playgtav" => Some("Grand Theft Auto V"),
        "rdr2" => Some("Red Dead Redemption 2"),
        "eldenring" => Some("Elden Ring"),
        "cyberpunk2077" => Some("Cyberpunk 2077"),
        "witcher3" => Some("The Witcher 3"),
        "fortniteclient-win64-shipping" => Some("Fortnite"),
        "tslgame" => Some("PUBG"),
        "overwatch" => Some("Overwatch 2"),
        "rustclient" => Some("Rust"),
        "escapefromtarkov" => Some("Escape from Tarkov"),
        "dayz_x64" => Some("DayZ"),
        "league of legends" => Some("League of Legends"),
        "deadlock" | "project8" => Some("Deadlock"),
        "cod" | "iw8ship" | "modernwarfare" => Some("Call of Duty"),
        "bf2042" | "bfv" | "bf1" => Some("Battlefield"),
        "worldoftanks" => Some("World of Tanks"),
        "aces" => Some("War Thunder"),
        "helldivers2" => Some("Helldivers 2"),
        "bg3" | "bg3_dx11" => Some("Baldur's Gate 3"),
        "destiny2" => Some("Destiny 2"),
        "warframe.x64" => Some("Warframe"),
        "rainbowsix" | "rainbowsix_vulkan" | "rainbowsix_dx11" => Some("Rainbow Six Siege"),
        "marvel-win64-shipping" => Some("Marvel Rivals"),
        "minecraft.windows" => Some("Minecraft"),
        "robloxplayerbeta" => Some("Roblox"),
        "genshinimpact" => Some("Genshin Impact"),
        "starrail" => Some("Honkai Star Rail"),
        "zenlesszonezero" => Some("Zenless Zone Zero"),
        "osu!" => Some("osu!"),
        "rocketleague" => Some("Rocket League"),
        "stardew valley" => Some("Stardew Valley"),
        "terraria" => Some("Terraria"),
        "valheim" => Some("Valheim"),
        "palworld-win64-shipping" => Some("Palworld"),
        "stalker2-win64-shipping" => Some("S.T.A.L.K.E.R. 2"),
        "arma3" | "arma3_x64" => Some("Arma 3"),
        "squadgame" => Some("Squad"),
        "huntgame" => Some("Hunt Showdown"),
        "deadbydaylight-win64-shipping" => Some("Dead by Daylight"),
        "forzahorizon5" => Some("Forza Horizon 5"),
        "beamng.drive.x64" => Some("BeamNG.drive"),
        "eurotrucks2" => Some("Euro Truck Simulator 2"),
        "javaw" | "java" if title_lower.contains("minecraft") => Some("Minecraft"),
        _ => None,
    };
    if let Some(name) = known_game {
        return name.to_string();
    }

    // 3. For any other game/app: prefer a clean short window title (Unreal/Unity/indie games
    //    usually set their exact title like "Hollow Knight" or "ARC Raiders"), else clean the exe stem.
    if !title.is_empty()
        && title.chars().count() <= 48
        && !title.contains(":\\")
        && !title.contains("http://")
        && !title.contains("https://")
    {
        return title.to_string();
    }

    let mut cleaned = raw_stem.to_string();
    for suffix in [
        "-Win64-Shipping",
        "-win64-shipping",
        "_Win64_Shipping",
        "_win64_shipping",
        "-Shipping",
        "-shipping",
        "_x64",
        "-x64",
        "_dx12",
        "_dx11",
        "_vulkan",
        "Client",
    ] {
        if let Some(stripped) = cleaned.strip_suffix(suffix) {
            if !stripped.trim().is_empty() {
                cleaned = stripped.trim().to_string();
                break;
            }
        }
    }
    if cleaned.is_empty() {
        "Desktop".to_string()
    } else {
        cleaned
    }
}

fn read_window_title(hwnd: HWND) -> String {
    // SAFETY: `hwnd` was validated with `IsWindow`.
    let len = unsafe { GetWindowTextLengthW(hwnd) };
    if len <= 0 {
        return String::new();
    }
    let mut buf = vec![0u16; (len as usize) + 1];
    let copied = unsafe { GetWindowTextW(hwnd, &mut buf) };
    if copied <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..copied as usize])
}

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0.0.is_null() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

fn query_process_image_path(pid: u32) -> Option<PathBuf> {
    // SAFETY: Opening process with minimal query privilege only.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    let _guard = OwnedHandle(handle);

    let mut buf = vec![0u16; 1024];
    let mut size = buf.len() as u32;
    let ok = unsafe {
        QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut size,
        )
    };
    if ok.is_ok() && size > 0 {
        let path_str = String::from_utf16_lossy(&buf[..size as usize]);
        Some(PathBuf::from(path_str))
    } else {
        None
    }
}

struct OwnedRegKey(HKEY);

impl Drop for OwnedRegKey {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0.0.is_null() {
            unsafe {
                let _ = RegCloseKey(self.0);
            }
        }
    }
}

/// Enables or disables per-user Windows autostart (`HKCU\...\Run\ShadowRS`).
///
/// When disabling, `ERROR_FILE_NOT_FOUND` is treated as already disabled (`Ok(())`),
/// while all other registry errors are returned explicitly.
pub fn set_autostart(enabled: bool, exe_path: &Path) -> Result<(), Win32Error> {
    let subkey_w = to_wide_null(AUTOSTART_RUN_SUBKEY);
    let value_w = to_wide_null(AUTOSTART_VALUE_NAME);

    let mut hkey = HKEY::default();
    // SAFETY: Opening standard HKCU Run key with write permission.
    let open_err = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey_w.as_ptr()),
            Some(0),
            KEY_SET_VALUE,
            &mut hkey,
        )
    };
    if open_err != ERROR_SUCCESS {
        return Err(Win32Error::from_win32("RegOpenKeyExW(Run)", open_err));
    }
    let _guard = OwnedRegKey(hkey);

    if enabled {
        let command = format!("\"{}\" --background", exe_path.display());
        let data_w = to_wide_null(&command);
        let bytes: &[u8] = unsafe {
            std::slice::from_raw_parts(data_w.as_ptr() as *const u8, data_w.len() * 2)
        };
        let set_err = unsafe {
            RegSetValueExW(
                hkey,
                PCWSTR(value_w.as_ptr()),
                Some(0),
                REG_SZ,
                Some(bytes),
            )
        };
        if set_err != ERROR_SUCCESS {
            return Err(Win32Error::from_win32("RegSetValueExW(ShadowRS)", set_err));
        }
    } else {
        let del_err = unsafe { RegDeleteValueW(hkey, PCWSTR(value_w.as_ptr())) };
        if del_err != ERROR_SUCCESS && del_err != ERROR_FILE_NOT_FOUND {
            return Err(Win32Error::from_win32("RegDeleteValueW(ShadowRS)", del_err));
        }
    }

    Ok(())
}

/// Queries whether the `ShadowRS` autostart entry exists under `HKCU\...\Run`.
pub fn is_autostart_enabled() -> Result<bool, Win32Error> {
    let subkey_w = to_wide_null(AUTOSTART_RUN_SUBKEY);
    let value_w = to_wide_null(AUTOSTART_VALUE_NAME);

    let mut hkey = HKEY::default();
    let open_err = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey_w.as_ptr()),
            Some(0),
            KEY_QUERY_VALUE,
            &mut hkey,
        )
    };
    if open_err != ERROR_SUCCESS {
        return Err(Win32Error::from_win32("RegOpenKeyExW(Run)", open_err));
    }
    let _guard = OwnedRegKey(hkey);

    let query_err = unsafe {
        RegQueryValueExW(hkey, PCWSTR(value_w.as_ptr()), None, None, None, None)
    };
    if query_err == ERROR_SUCCESS {
        Ok(true)
    } else if query_err == ERROR_FILE_NOT_FOUND {
        Ok(false)
    } else {
        Err(Win32Error::from_win32("RegQueryValueExW(ShadowRS)", query_err))
    }
}

struct CoTaskMemGuard(*mut ITEMIDLIST);

impl Drop for CoTaskMemGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: PIDLs returned by `SHParseDisplayName` are freed with `CoTaskMemFree`.
            unsafe {
                CoTaskMemFree(Some(self.0 as *const core::ffi::c_void));
            }
        }
    }
}

/// Opens Windows Explorer and selects `path` using `SHOpenFolderAndSelectItems`.
pub fn open_folder_and_select_file(path: &Path) -> Result<(), Win32Error> {
    let _com = ComGuard::attach_existing_or_sta()
        .map_err(|e| Win32Error::custom("ComGuard::attach_existing_or_sta", e.to_string()))?;

    let wide = to_wide_null(&path.to_string_lossy());
    let mut pidl: *mut ITEMIDLIST = std::ptr::null_mut();

    // SAFETY: `wide` is null-terminated; `pidl` is freed by `CoTaskMemGuard`.
    unsafe { SHParseDisplayName(PCWSTR(wide.as_ptr()), None, &mut pidl, 0, None) }
        .map_err(|e| Win32Error::from_windows_err("SHParseDisplayName", e))?;
    let _pidl_guard = CoTaskMemGuard(pidl);

    // Passing `apidl = None` with a file PIDL selects the file inside its parent folder.
    unsafe { SHOpenFolderAndSelectItems(pidl, None, 0) }
        .map_err(|e| Win32Error::from_windows_err("SHOpenFolderAndSelectItems", e))
}

/// Opens the native Windows 11 folder picker (`IFileOpenDialog` with `FOS_PICKFOLDERS`).
/// Returns `Ok(Some(path))` when the user selects a folder, `Ok(None)` if cancelled.
pub fn pick_folder_dialog(
    owner: Option<HWND>,
    initial_dir: Option<&Path>,
) -> Result<Option<PathBuf>, Win32Error> {
    let _com = ComGuard::attach_existing_or_sta()
        .map_err(|e| Win32Error::custom("ComGuard::attach_existing_or_sta", e.to_string()))?;

    let dialog: IFileOpenDialog =
        unsafe { CoCreateInstance(&FileOpenDialog, None, CLSCTX_ALL) }
            .map_err(|e| Win32Error::from_windows_err("CoCreateInstance(FileOpenDialog)", e))?;

    let mut opts = unsafe { dialog.GetOptions() }
        .map_err(|e| Win32Error::from_windows_err("IFileOpenDialog::GetOptions", e))?;
    opts |= FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST;
    unsafe { dialog.SetOptions(opts) }
        .map_err(|e| Win32Error::from_windows_err("IFileOpenDialog::SetOptions", e))?;

    let title_w = to_wide_null("Выберите папку для сохранения записей ShadowRS");
    let _ = unsafe { dialog.SetTitle(PCWSTR(title_w.as_ptr())) };

    if let Some(dir) = initial_dir {
        if dir.exists() {
            let dir_w = to_wide_null(&dir.to_string_lossy());
            if let Ok(item) =
                unsafe { SHCreateItemFromParsingName::<_, _, IShellItem>(PCWSTR(dir_w.as_ptr()), None) }
            {
                let _ = unsafe { dialog.SetFolder(&item) };
            }
        }
    }

    match unsafe { dialog.Show(owner) } {
        Ok(()) => {}
        Err(err) if err.code() == ERROR_CANCELLED.to_hresult() => return Ok(None),
        Err(err) => {
            return Err(Win32Error::from_windows_err("IFileOpenDialog::Show", err));
        }
    }

    let result_item = unsafe { dialog.GetResult() }
        .map_err(|e| Win32Error::from_windows_err("IFileOpenDialog::GetResult", e))?;
    let pwstr = unsafe { result_item.GetDisplayName(SIGDN_FILESYSPATH) }
        .map_err(|e| Win32Error::from_windows_err("IShellItem::GetDisplayName", e))?;
    let path_str = unsafe { pwstr.to_string() }.map_err(|e| {
        unsafe { CoTaskMemFree(Some(pwstr.0 as *const core::ffi::c_void)) };
        Win32Error::custom("PWSTR::to_string", e.to_string())
    })?;
    unsafe { CoTaskMemFree(Some(pwstr.0 as *const core::ffi::c_void)) };

    if path_str.trim().is_empty() {
        Ok(None)
    } else {
        Ok(Some(PathBuf::from(path_str)))
    }
}

struct OwnedHbitmap(HBITMAP);

impl Drop for OwnedHbitmap {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0.0.is_null() {
            unsafe {
                let _ = DeleteObject(HGDIOBJ(self.0 .0));
            }
        }
    }
}

/// Extracts an RGBA thumbnail for a media file via `IShellItemImageFactory`.
///
/// Must be called from an STA thread (or an uninitialized worker thread where `ComGuard::sta()`
/// can initialize STA cleanly). Calling from an MTA thread returns an explicit error instead
/// of corrupting COM state.
pub fn extract_file_thumbnail_rgba(path: &Path, edge_px: u32) -> Result<RgbaImage, Win32Error> {
    let _com = ComGuard::sta()
        .map_err(|e| Win32Error::custom("ComGuard::sta", e.to_string()))?;

    let clamped = edge_px.clamp(16, 2048) as i32;
    let wide = to_wide_null(&path.to_string_lossy());

    // SAFETY: COM STA is active on this thread via `_com`.
    let factory: IShellItemImageFactory =
        unsafe { SHCreateItemFromParsingName(PCWSTR(wide.as_ptr()), None) }
            .map_err(|e| Win32Error::from_windows_err("SHCreateItemFromParsingName", e))?;

    let size = SIZE {
        cx: clamped,
        cy: clamped,
    };

    let hbmp = unsafe { factory.GetImage(size, SIIGBF_THUMBNAILONLY | SIIGBF_BIGGERSIZEOK) }
        .or_else(|_| unsafe { factory.GetImage(size, SIIGBF_BIGGERSIZEOK) })
        .map_err(|e| Win32Error::from_windows_err("IShellItemImageFactory::GetImage", e))?;
    let _hbmp_guard = OwnedHbitmap(hbmp);

    hbitmap_to_rgba(hbmp)
}

fn open_default_mic_volume() -> Result<(ComGuard, IAudioEndpointVolume), Win32Error> {
    let com = ComGuard::attach_existing_or_mta()
        .map_err(|e| Win32Error::custom("ComGuard::attach_existing_or_mta", e.to_string()))?;

    // SAFETY: COM is initialized via `com`.
    let enumerator: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
            .map_err(|e| Win32Error::from_windows_err("CoCreateInstance(MMDeviceEnumerator)", e))?;

    let device = unsafe { enumerator.GetDefaultAudioEndpoint(eCapture, eCommunications) }
        .or_else(|_| unsafe { enumerator.GetDefaultAudioEndpoint(eCapture, eConsole) })
        .map_err(|e| Win32Error::from_windows_err("GetDefaultAudioEndpoint(eCapture)", e))?;

    let volume: IAudioEndpointVolume = unsafe { device.Activate(CLSCTX_ALL, None) }
        .map_err(|e| Win32Error::from_windows_err("IMMDevice::Activate(IAudioEndpointVolume)", e))?;

    Ok((com, volume))
}

/// Queries the current system mute state of the default microphone endpoint.
pub fn get_default_mic_mute() -> Result<bool, Win32Error> {
    let (_com, volume) = open_default_mic_volume()?;
    // SAFETY: `volume` is a valid COM interface pointer.
    let muted = unsafe { volume.GetMute() }
        .map_err(|e| Win32Error::from_windows_err("IAudioEndpointVolume::GetMute", e))?;
    Ok(muted.as_bool())
}

/// Sets the mute state of the default microphone endpoint and verifies it via `GetMute`.
pub fn set_default_mic_mute(muted: bool) -> Result<bool, Win32Error> {
    let (_com, volume) = open_default_mic_volume()?;
    // SAFETY: `volume` is a valid COM interface pointer; `pguidEventContext` is null.
    unsafe { volume.SetMute(muted, std::ptr::null()) }
        .map_err(|e| Win32Error::from_windows_err("IAudioEndpointVolume::SetMute", e))?;
    let verified = unsafe { volume.GetMute() }
        .map_err(|e| Win32Error::from_windows_err("IAudioEndpointVolume::GetMute", e))?;
    Ok(verified.as_bool())
}

pub fn to_wide_null(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checked_rgba_byte_len_prevents_overflow_and_zero_dims() {
        assert_eq!(checked_rgba_byte_len(0, 100), None);
        assert_eq!(checked_rgba_byte_len(100, 0), None);
        assert_eq!(checked_rgba_byte_len(u32::MAX, u32::MAX), None);
        assert_eq!(checked_rgba_byte_len(MAX_BITMAP_DIM + 1, 1), None);
        assert_eq!(checked_rgba_byte_len(1920, 1080), Some(1920 * 1080 * 4));
    }

    #[test]
    fn bgra_to_rgba_preserves_real_transparency_but_fixes_all_zero_alpha() {
        // Case 1: Legacy GDI bitmap where every alpha byte is 0 -> promote alpha to 255.
        let mut opaque_legacy = vec![
            10, 20, 30, 0, // B=10, G=20, R=30, A=0
            40, 50, 60, 0,
        ];
        bgra_to_rgba_in_place(&mut opaque_legacy);
        assert_eq!(opaque_legacy, vec![30, 20, 10, 255, 60, 50, 40, 255]);

        // Case 2: Real transparent image (pixel 0 is transparent A=0, pixel 1 is semi-transparent A=128).
        // Must NOT overwrite pixel 0's alpha with 255!
        let mut real_alpha = vec![
            10, 20, 30, 0, // truly transparent pixel
            40, 50, 60, 128, // semi-transparent pixel
        ];
        bgra_to_rgba_in_place(&mut real_alpha);
        assert_eq!(real_alpha, vec![30, 20, 10, 0, 60, 50, 40, 128]);
    }

    #[test]
    fn hotkey_manager_message_only_window_starts_and_stops_cleanly() {
        let (tx, _rx) = bounded(16);
        // Start with no global hotkeys so unit tests never interfere with the user's desktop keys.
        let manager = HotkeyManager::start(None, tx).expect("hotkey message-only thread start");
        assert_ne!(manager.hwnd(), HWND::default());
        assert!(manager.registration_results().is_empty());
        manager.stop();
    }

    #[test]
    fn bring_hwnd_to_front_rejects_null_and_invalid_hwnd() {
        assert!(bring_hwnd_to_front(HWND::default()).is_err());
        let bogus = HWND(0xDEAD_BEEFusize as *mut core::ffi::c_void);
        assert!(bring_hwnd_to_front(bogus).is_err());
    }

    #[test]
    fn resolve_game_folder_name_maps_desktop_known_games_and_custom_titles() {
        // ShadowRS itself, shells, browsers, terminals, messengers, launchers -> "Desktop"
        assert_eq!(resolve_game_folder_name(Some("shadowrs"), "ShadowRS"), "Desktop");
        assert_eq!(resolve_game_folder_name(Some("ShadowRS"), "ShadowRS Overlay"), "Desktop");
        assert_eq!(resolve_game_folder_name(Some("explorer"), "Видео"), "Desktop");
        assert_eq!(resolve_game_folder_name(Some("chrome"), "YouTube - Google Chrome"), "Desktop");
        assert_eq!(resolve_game_folder_name(Some("WindowsTerminal"), "PowerShell"), "Desktop");
        assert_eq!(resolve_game_folder_name(Some("discord"), "Discord"), "Desktop");
        assert_eq!(resolve_game_folder_name(Some("steam"), "Steam"), "Desktop");
        assert_eq!(resolve_game_folder_name(None, ""), "Desktop");

        // Canonical PC games -> clean folder names
        assert_eq!(resolve_game_folder_name(Some("cs2"), "Counter-Strike 2"), "Counter-Strike 2");
        assert_eq!(resolve_game_folder_name(Some("dota2"), "Dota 2"), "Dota 2");
        assert_eq!(
            resolve_game_folder_name(Some("VALORANT-Win64-Shipping"), "VALORANT  "),
            "VALORANT"
        );
        assert_eq!(resolve_game_folder_name(Some("eldenring"), "ELDEN RING™"), "Elden Ring");
        assert_eq!(resolve_game_folder_name(Some("javaw"), "Minecraft 1.21.4"), "Minecraft");

        // Unknown game with clean title -> uses window title
        assert_eq!(
            resolve_game_folder_name(Some("HollowKnight"), "Hollow Knight"),
            "Hollow Knight"
        );
        // Unknown Unreal game with empty title -> strips engine shipping suffix
        assert_eq!(
            resolve_game_folder_name(Some("ArcRaiders-Win64-Shipping"), ""),
            "ArcRaiders"
        );
    }
}
