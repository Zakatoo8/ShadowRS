#![windows_subsystem = "windows"]

//! Minimalist single-file Windows installer & uninstaller for **ShadowRS** (`ShadowRS-Setup.exe`).
//!
//! Matches ShadowRS's exact matte-obsidian (`#141414` / `#1F1F1F`) + NVIDIA Green (`#76B900`)
//! design language using the shared Win32 + D3D11 + egui stack:
//! - Installs per-user into `%LOCALAPPDATA%\Programs\ShadowRS` (no UAC / admin prompt required)
//! - Decompresses embedded `shadowrs.exe` payload atomically
//! - Creates Start Menu & Desktop `.lnk` shortcuts via COM `IShellLinkW`
//! - Registers a native Windows Apps & Features Uninstall entry (`HKCU\...\Uninstall\ShadowRS`)
//! - Supports `--uninstall` mode and `--smoke-install <dir>` / `--duration-ms <ms>` verification.

use std::cell::RefCell;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crossbeam_channel::{bounded, Receiver};
use egui::{
    pos2, vec2, Align2, Color32, CornerRadius, Event, Key, Modifiers, PointerButton, Pos2,
    RawInput, Rect, RichText, Sense, Stroke, StrokeKind, Vec2,
};
use flate2::read::DeflateDecoder;
use windows::core::{BOOL, Interface, PCWSTR};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DwmSetWindowAttribute, DWMSBT_NONE, DWMWA_SYSTEMBACKDROP_TYPE, DWMWA_USE_IMMERSIVE_DARK_MODE,
    DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::System::Com::{
    CoCreateInstance, IPersistFile, CLSCTX_INPROC_SERVER,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteTreeW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
    HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_DWORD, REG_OPTION_NON_VOLATILE,
    REG_SZ,
};
use windows::Win32::UI::HiDpi::{
    GetDpiForWindow, SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture};
use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, FindWindowW, GetClientRect,
    GetWindowLongPtrW, IsWindow, KillTimer, LoadCursorW, LoadIconW, MsgWaitForMultipleObjects,
    PeekMessageW, PostMessageW, PostQuitMessage, RegisterClassW, SendMessageW, SetTimer,
    SetWindowLongPtrW, SetWindowPos, ShowWindow, TranslateMessage, UnregisterClassW, CS_HREDRAW,
    CS_VREDRAW, GWLP_USERDATA, HTCAPTION, IDC_ARROW, PM_REMOVE, QS_ALLINPUT, SWP_NOACTIVATE,
    SWP_NOZORDER, SW_SHOW, WM_APP, WM_CHAR, WM_CLOSE, WM_DESTROY, WM_DPICHANGED, WM_KEYDOWN,
    WM_KEYUP, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_NCLBUTTONDOWN, WM_QUIT, WM_SIZE,
    WM_TIMER, WNDCLASSW, WINDOW_EX_STYLE, WS_POPUP,
};

use shadowrs::capture::create_shared_d3d11_device;
use shadowrs::platform::com::ComGuard;
use shadowrs::platform::single_instance::INSTANCE_WINDOW_CLASS;
use shadowrs::platform::win32::{pick_folder_dialog, set_autostart, to_wide_null};
use shadowrs::ui::d3d11_egui::{D3D11EguiRenderer, D3D11SwapChainTarget};
use shadowrs::ui::style::{
    body_text, configure_nvidia_theme_and_fonts, font_regular, font_semibold, hairline_divider,
    muted_text, nv_button, nv_danger_button, nv_icon_button, nv_toggle, paint_shadowrs_logo,
    paint_svg_icon, secondary_text, Icon, ACCENT_NV, ACCENT_NV_SURFACE, ACCENT_REC,
    ACCENT_REC_SURFACE, BG_BASE, BG_SURFACE, BG_TRACK, BG_WELL, BORDER_SUBTLE, CARD_RADIUS,
    SMALL_RADIUS, TEXT_PRIMARY, TEXT_SECONDARY,
};

const PAYLOAD_DEFLATE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/shadowrs_payload.deflate"));
const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
const UNINSTALL_REG_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\ShadowRS";
const SETUP_WINDOW_CLASS: &str = "ShadowRS_SetupWindow_v1";
const WM_SETUP_WAKE: u32 = WM_APP + 210;
const AUTO_EXIT_TIMER_ID: usize = 9101;
const SETUP_WIDTH: f32 = 520.0;
const SETUP_HEIGHT: f32 = 536.0;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SetupMode {
    Install,
    Uninstall,
}

#[derive(Debug, Clone)]
enum SetupStage {
    Configure,
    Working { progress: f32, label: String },
    Done { installed_exe: Option<PathBuf>, message: String },
    Failed(String),
}

enum WorkerEvent {
    Progress(f32, String),
    Finished(Result<(Option<PathBuf>, String), String>),
}

struct SetupOptions {
    mode: SetupMode,
    duration_ms: Option<u32>,
    smoke_install_dir: Option<PathBuf>,
}

fn parse_args() -> SetupOptions {
    let mut opts = SetupOptions {
        mode: SetupMode::Install,
        duration_ms: None,
        smoke_install_dir: None,
    };
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--uninstall" => opts.mode = SetupMode::Uninstall,
            "--duration-ms" => {
                if let Some(v) = args.next() {
                    opts.duration_ms = v.parse::<u32>().ok();
                }
            }
            "--smoke-install" => {
                if let Some(dir) = args.next() {
                    opts.smoke_install_dir = Some(PathBuf::from(dir));
                }
            }
            _ => {}
        }
    }
    opts
}

fn main() -> ExitCode {
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    let _com = match ComGuard::sta() {
        Ok(g) => g,
        Err(_) => return ExitCode::FAILURE,
    };

    let opts = parse_args();

    // Headless automated smoke check for payload extraction & shortcut creation in a temp folder.
    if let Some(smoke_dir) = opts.smoke_install_dir {
        return match run_smoke_install(&smoke_dir) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("shadowrs-setup smoke failed: {err}");
                ExitCode::FAILURE
            }
        };
    }

    match run_gui(opts) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("shadowrs-setup error: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run_smoke_install(dir: &Path) -> Result<(), String> {
    if PAYLOAD_DEFLATE.is_empty() {
        return Err("embedded shadowrs.exe payload is empty".into());
    }
    fs::create_dir_all(dir).map_err(|e| format!("create_dir_all: {e}"))?;
    let exe_path = dir.join("shadowrs.exe");
    let size = extract_payload_to(&exe_path)?;
    if size < 100_000 {
        return Err(format!("extracted shadowrs.exe suspiciously small: {size} bytes"));
    }
    let lnk_path = dir.join("ShadowRS.lnk");
    create_shortcut(&lnk_path, &exe_path, "ShadowRS — Мгновенные повторы и запись игр")?;
    if !lnk_path.is_file() {
        return Err("created shortcut file missing".into());
    }
    Ok(())
}

fn default_install_dir() -> PathBuf {
    if let Some(existing) = query_installed_location() {
        return existing;
    }
    dirs::data_local_dir()
        .or_else(dirs::home_dir)
        .unwrap_or_else(|| PathBuf::from(r"C:\Program Files"))
        .join("Programs")
        .join("ShadowRS")
}

/// If the user picks an existing non-empty parent directory (like `D:\Games`),
/// appends `ShadowRS` so uninstall never mixes with unrelated files.
fn normalize_picked_install_dir(chosen: &Path) -> PathBuf {
    let ends_with_shadowrs = chosen
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("ShadowRS"));
    if ends_with_shadowrs || chosen.join("shadowrs.exe").is_file() {
        return chosen.to_path_buf();
    }
    let has_other_entries = fs::read_dir(chosen)
        .ok()
        .and_then(|mut it| it.next())
        .is_some();
    if has_other_entries {
        chosen.join("ShadowRS")
    } else {
        chosen.to_path_buf()
    }
}

fn extract_payload_to(dest: &Path) -> Result<u64, String> {
    if PAYLOAD_DEFLATE.is_empty() {
        return Err("В установщик не встроен файл shadowrs.exe".into());
    }
    let parent = dest
        .parent()
        .ok_or_else(|| "Некорректный путь установки".to_string())?;
    fs::create_dir_all(parent).map_err(|e| format!("Не удалось создать папку: {e}"))?;

    let tmp_path = parent.join(format!("shadowrs.exe.tmp.{}", std::process::id()));
    let mut decoder = DeflateDecoder::new(PAYLOAD_DEFLATE);
    let mut raw = Vec::with_capacity(PAYLOAD_DEFLATE.len().saturating_mul(3));
    decoder
        .read_to_end(&mut raw)
        .map_err(|e| format!("Ошибка распаковки payload: {e}"))?;
    if raw.len() < 2 || &raw[0..2] != b"MZ" {
        return Err("Распакованный файл не является корректным Windows PE".into());
    }

    let mut file = File::create(&tmp_path).map_err(|e| format!("Ошибка записи файла: {e}"))?;
    file.write_all(&raw)
        .map_err(|e| format!("Ошибка записи shadowrs.exe: {e}"))?;
    file.sync_all()
        .map_err(|e| format!("Ошибка синхронизации диска: {e}"))?;
    drop(file);

    if dest.exists() {
        let _ = fs::remove_file(dest);
    }
    fs::rename(&tmp_path, dest).map_err(|e| {
        let _ = fs::remove_file(&tmp_path);
        format!("Не удалось заменить shadowrs.exe (возможно, приложение запущено): {e}")
    })?;
    Ok(raw.len() as u64)
}

fn stop_running_shadowrs() {
    let class_w = to_wide_null(INSTANCE_WINDOW_CLASS);
    let hwnd = match unsafe { FindWindowW(PCWSTR(class_w.as_ptr()), PCWSTR::null()) } {
        Ok(h) if h != HWND::default() => h,
        _ => return,
    };
    unsafe {
        let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
    }
    for _ in 0..30 {
        if !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
            break;
        }
        thread::sleep(Duration::from_millis(80));
    }
    thread::sleep(Duration::from_millis(200));
}

fn create_shortcut(lnk_path: &Path, target_exe: &Path, description: &str) -> Result<(), String> {
    if let Some(parent) = lnk_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let link: IShellLinkW = unsafe { CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER) }
        .map_err(|e| format!("CoCreateInstance(ShellLink): {e}"))?;

    let target_w = to_wide_null(&target_exe.to_string_lossy());
    let work_dir = target_exe
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let work_w = to_wide_null(&work_dir);
    let desc_w = to_wide_null(description);

    unsafe {
        link.SetPath(PCWSTR(target_w.as_ptr()))
            .map_err(|e| format!("IShellLinkW::SetPath: {e}"))?;
        link.SetWorkingDirectory(PCWSTR(work_w.as_ptr()))
            .map_err(|e| format!("IShellLinkW::SetWorkingDirectory: {e}"))?;
        link.SetDescription(PCWSTR(desc_w.as_ptr()))
            .map_err(|e| format!("IShellLinkW::SetDescription: {e}"))?;
        link.SetIconLocation(PCWSTR(target_w.as_ptr()), 0)
            .map_err(|e| format!("IShellLinkW::SetIconLocation: {e}"))?;
    }

    let persist: IPersistFile = link
        .cast()
        .map_err(|e| format!("QueryInterface(IPersistFile): {e}"))?;
    let lnk_w = to_wide_null(&lnk_path.to_string_lossy());
    unsafe { persist.Save(PCWSTR(lnk_w.as_ptr()), true) }
        .map_err(|e| format!("IPersistFile::Save: {e}"))?;
    Ok(())
}

fn desktop_shortcut_path() -> Option<PathBuf> {
    dirs::desktop_dir().map(|d| d.join("ShadowRS.lnk"))
}

fn start_menu_shortcut_path() -> Option<PathBuf> {
    dirs::config_dir().map(|d| {
        d.join("Microsoft")
            .join("Windows")
            .join("Start Menu")
            .join("Programs")
            .join("ShadowRS.lnk")
    })
}

fn write_reg_sz(hkey: HKEY, name: &str, value: &str) {
    let name_w = to_wide_null(name);
    let val_w = to_wide_null(value);
    let bytes =
        unsafe { std::slice::from_raw_parts(val_w.as_ptr() as *const u8, val_w.len() * 2) };
    unsafe {
        let _ = RegSetValueExW(hkey, PCWSTR(name_w.as_ptr()), Some(0), REG_SZ, Some(bytes));
    }
}

fn write_reg_dword(hkey: HKEY, name: &str, value: u32) {
    let name_w = to_wide_null(name);
    let bytes = value.to_le_bytes();
    unsafe {
        let _ = RegSetValueExW(
            hkey,
            PCWSTR(name_w.as_ptr()),
            Some(0),
            REG_DWORD,
            Some(&bytes),
        );
    }
}

fn register_uninstall_entry(
    install_dir: &Path,
    installed_exe: &Path,
    uninstaller_exe: &Path,
    installed_size_kb: u32,
) {
    let subkey_w = to_wide_null(UNINSTALL_REG_SUBKEY);
    let mut hkey = HKEY::default();
    let err = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey_w.as_ptr()),
            Some(0),
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            None,
            &mut hkey,
            None,
        )
    };
    if err.0 != 0 {
        return;
    }

    write_reg_sz(hkey, "DisplayName", "ShadowRS");
    write_reg_sz(hkey, "DisplayVersion", APP_VERSION);
    write_reg_sz(hkey, "Publisher", "ShadowRS");
    write_reg_sz(hkey, "InstallLocation", &install_dir.to_string_lossy());
    write_reg_sz(
        hkey,
        "DisplayIcon",
        &format!("{},0", installed_exe.display()),
    );
    write_reg_sz(
        hkey,
        "UninstallString",
        &format!("\"{}\" --uninstall", uninstaller_exe.display()),
    );
    write_reg_dword(hkey, "NoModify", 1);
    write_reg_dword(hkey, "NoRepair", 1);
    write_reg_dword(hkey, "EstimatedSize", installed_size_kb);

    unsafe {
        let _ = RegCloseKey(hkey);
    }
}

fn remove_uninstall_entry() {
    let subkey_w = to_wide_null(UNINSTALL_REG_SUBKEY);
    unsafe {
        let _ = RegDeleteTreeW(HKEY_CURRENT_USER, PCWSTR(subkey_w.as_ptr()));
    }
}

fn query_installed_location() -> Option<PathBuf> {
    let subkey_w = to_wide_null(UNINSTALL_REG_SUBKEY);
    let val_w = to_wide_null("InstallLocation");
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
    if open_err.0 != 0 {
        return None;
    }
    let mut buf = [0u16; 512];
    let mut byte_len = (buf.len() * 2) as u32;
    let q_err = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(val_w.as_ptr()),
            None,
            None,
            Some(buf.as_mut_ptr() as *mut u8),
            Some(&mut byte_len),
        )
    };
    unsafe {
        let _ = RegCloseKey(hkey);
    }
    if q_err.0 != 0 || byte_len < 2 {
        return None;
    }
    let units = (byte_len as usize / 2).min(buf.len());
    let s = String::from_utf16_lossy(&buf[..units])
        .trim_end_matches('\0')
        .trim()
        .to_string();
    if s.is_empty() {
        None
    } else {
        Some(PathBuf::from(s))
    }
}

fn spawn_install_worker(
    install_dir: PathBuf,
    create_desktop: bool,
    create_start_menu: bool,
    enable_autostart: bool,
    wake_hwnd: HWND,
) -> (Receiver<WorkerEvent>, Option<JoinHandle<()>>) {
    let (tx, rx) = bounded(16);
    let wake_raw = wake_hwnd.0 as isize;

    let wake = move || {
        let h = HWND(wake_raw as *mut core::ffi::c_void);
        unsafe {
            let _ = PostMessageW(Some(h), WM_SETUP_WAKE, WPARAM(0), LPARAM(0));
        }
    };

    let handle = thread::Builder::new()
        .name("shadowrs-install-worker".into())
        .spawn(move || {
            let _com = ComGuard::sta();
            let send = |ev: WorkerEvent| {
                let _ = tx.send(ev);
                wake();
            };

            let res = (|| -> Result<(Option<PathBuf>, String), String> {
                send(WorkerEvent::Progress(0.15, "Закрытие запущенной копии...".into()));
                stop_running_shadowrs();

                send(WorkerEvent::Progress(0.40, "Распаковка ShadowRS...".into()));
                let installed_exe = install_dir.join("shadowrs.exe");
                let bytes = extract_payload_to(&installed_exe)?;

                send(WorkerEvent::Progress(0.68, "Подготовка деинсталлятора...".into()));
                let uninstaller_exe = install_dir.join("ShadowRS-Uninstall.exe");
                if let Ok(self_exe) = std::env::current_exe() {
                    if self_exe != uninstaller_exe {
                        let _ = fs::copy(&self_exe, &uninstaller_exe);
                    }
                }

                send(WorkerEvent::Progress(0.84, "Создание ярлыков...".into()));
                let desc = "ShadowRS — Мгновенные повторы и запись игр";
                if create_desktop {
                    if let Some(p) = desktop_shortcut_path() {
                        let _ = create_shortcut(&p, &installed_exe, desc);
                    }
                }
                if create_start_menu {
                    if let Some(p) = start_menu_shortcut_path() {
                        let _ = create_shortcut(&p, &installed_exe, desc);
                    }
                }

                send(WorkerEvent::Progress(0.95, "Регистрация в Windows...".into()));
                let kb = ((bytes / 1024) as u32).saturating_add(5_000);
                register_uninstall_entry(&install_dir, &installed_exe, &uninstaller_exe, kb);
                let _ = set_autostart(enable_autostart, &installed_exe);

                Ok((
                    Some(installed_exe),
                    format!("Установлено в {}", install_dir.display()),
                ))
            })();

            send(WorkerEvent::Finished(res));
        })
        .ok();

    (rx, handle)
}

fn spawn_uninstall_worker(
    install_dir: PathBuf,
    remove_config: bool,
    wake_hwnd: HWND,
) -> (Receiver<WorkerEvent>, Option<JoinHandle<()>>) {
    let (tx, rx) = bounded(16);
    let wake_raw = wake_hwnd.0 as isize;
    let wake = move || {
        let h = HWND(wake_raw as *mut core::ffi::c_void);
        unsafe {
            let _ = PostMessageW(Some(h), WM_SETUP_WAKE, WPARAM(0), LPARAM(0));
        }
    };

    let handle = thread::Builder::new()
        .name("shadowrs-uninstall-worker".into())
        .spawn(move || {
            let send = |ev: WorkerEvent| {
                let _ = tx.send(ev);
                wake();
            };

            send(WorkerEvent::Progress(0.20, "Остановка ShadowRS...".into()));
            stop_running_shadowrs();

            send(WorkerEvent::Progress(0.45, "Удаление ярлыков и автозапуска...".into()));
            let exe_path = install_dir.join("shadowrs.exe");
            let _ = set_autostart(false, &exe_path);
            if let Some(p) = desktop_shortcut_path() {
                let _ = fs::remove_file(p);
            }
            if let Some(p) = start_menu_shortcut_path() {
                let _ = fs::remove_file(p);
            }
            remove_uninstall_entry();

            send(WorkerEvent::Progress(0.75, "Удаление файлов программы...".into()));
            let _ = fs::remove_file(&exe_path);
            let self_exe = std::env::current_exe().ok();
            let uninstaller = install_dir.join("ShadowRS-Uninstall.exe");
            if self_exe.as_deref() != Some(uninstaller.as_path()) {
                let _ = fs::remove_file(&uninstaller);
                let _ = fs::remove_dir(&install_dir);
            }

            if remove_config {
                if let Some(cfg_dir) = dirs::config_dir().map(|d| d.join("ShadowRS")) {
                    let _ = fs::remove_dir_all(cfg_dir);
                }
            }

            send(WorkerEvent::Finished(Ok((
                None,
                "ShadowRS удалён. Ваши записанные видео в папке «Видео» не затронуты.".into(),
            ))));
        })
        .ok();

    (rx, handle)
}

fn schedule_self_cleanup_if_inside(install_dir: &Path) {
    let Ok(self_exe) = std::env::current_exe() else {
        return;
    };
    if self_exe.starts_with(install_dir) {
        let cmd = format!(
            "ping -n 2 127.0.0.1 >nul & del /f /q \"{}\" >nul 2>&1 & rd \"{}\" >nul 2>&1",
            self_exe.display(),
            install_dir.display()
        );
        let _ = Command::new("cmd.exe")
            .args(["/C", &cmd])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();
    }
}

// ============================================================================
// Minimalist Win32 + D3D11 + egui Installer Window
// ============================================================================

struct SetupInbox {
    egui_events: Vec<Event>,
    pixels_per_point: f32,
    held_mouse_buttons: u8,
    resized: Option<(u32, u32)>,
    dpi_changed: Option<u32>,
    close_requested: bool,
}

fn run_gui(opts: SetupOptions) -> Result<(), String> {
    let class_w = to_wide_null(SETUP_WINDOW_CLASS);
    let title_w = to_wide_null("Установка ShadowRS");
    let hmodule = unsafe { GetModuleHandleW(None) }.map_err(|e| e.to_string())?;
    let hinstance = HINSTANCE(hmodule.0);
    let cursor = unsafe { LoadCursorW(None, IDC_ARROW) }.unwrap_or_default();
    let app_icon = unsafe {
        LoadIconW(Some(hinstance), PCWSTR(std::ptr::without_provenance(1)))
    }
    .unwrap_or_default();

    let wc = WNDCLASSW {
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: Some(setup_wnd_proc),
        hInstance: hinstance,
        hIcon: app_icon,
        hCursor: cursor,
        lpszClassName: PCWSTR(class_w.as_ptr()),
        ..Default::default()
    };
    if unsafe { RegisterClassW(&wc) } == 0 {
        return Err("RegisterClassW(Setup) failed".into());
    }

    let hmon = unsafe { MonitorFromWindow(HWND::default(), MONITOR_DEFAULTTONEAREST) };
    let mut mi = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    let mon = if unsafe { GetMonitorInfoW(hmon, &mut mi) }.as_bool() {
        mi.rcWork
    } else {
        RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        }
    };

    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(class_w.as_ptr()),
            PCWSTR(title_w.as_ptr()),
            WS_POPUP,
            mon.left + 100,
            mon.top + 100,
            SETUP_WIDTH as i32,
            SETUP_HEIGHT as i32,
            None,
            None,
            Some(hinstance),
            None,
        )
    }
    .map_err(|e| format!("CreateWindowExW(Setup): {e}"))?;

    let dark: BOOL = true.into();
    let corner = DWMWCP_ROUND;
    let backdrop = DWMSBT_NONE;
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &dark as *const BOOL as *const core::ffi::c_void,
            std::mem::size_of::<BOOL>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &corner as *const _ as *const core::ffi::c_void,
            std::mem::size_of_val(&corner) as u32,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_SYSTEMBACKDROP_TYPE,
            &backdrop as *const _ as *const core::ffi::c_void,
            std::mem::size_of_val(&backdrop) as u32,
        );
    }

    let mut dpi = unsafe { GetDpiForWindow(hwnd) };
    if dpi < 48 {
        dpi = 96;
    }
    let mut ppp = (dpi as f32) / 96.0;
    let win_w = (SETUP_WIDTH * ppp).round() as i32;
    let win_h = (SETUP_HEIGHT * ppp).round() as i32;
    let x = mon.left + ((mon.right - mon.left) - win_w) / 2;
    let y = mon.top + ((mon.bottom - mon.top) - win_h) / 2;
    unsafe {
        let _ = SetWindowPos(hwnd, None, x, y, win_w, win_h, SWP_NOZORDER | SWP_NOACTIVATE);
    }

    let inbox = Box::new(RefCell::new(SetupInbox {
        egui_events: Vec::with_capacity(64),
        pixels_per_point: ppp,
        held_mouse_buttons: 0,
        resized: None,
        dpi_changed: None,
        close_requested: false,
    }));
    let inbox_ptr: *const RefCell<SetupInbox> = &*inbox;
    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, inbox_ptr as isize);
    }

    let mut rc = RECT::default();
    let _ = unsafe { GetClientRect(hwnd, &mut rc) };
    let mut client_size = (
        (rc.right - rc.left).max(1) as u32,
        (rc.bottom - rc.top).max(1) as u32,
    );

    let d3d = create_shared_d3d11_device(Some(0))
        .or_else(|_| create_shared_d3d11_device(None))
        .map_err(|e| format!("D3D11 init failed: {e}"))?;
    let mut swap_chain = D3D11SwapChainTarget::new(
        d3d.device.clone(),
        d3d.context.clone(),
        hwnd,
        client_size.0,
        client_size.1,
    )
    .map_err(|e| format!("SwapChain init failed: {e}"))?;
    let mut renderer = D3D11EguiRenderer::new(d3d.device.clone(), d3d.context.clone())
        .map_err(|e| format!("Renderer init failed: {e}"))?;

    let egui_ctx = egui::Context::default();
    configure_nvidia_theme_and_fonts(&egui_ctx);

    if let Some(ms) = opts.duration_ms {
        unsafe {
            let _ = SetTimer(Some(hwnd), AUTO_EXIT_TIMER_ID, ms, None);
        }
    }
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOW);
    }

    let start_time = Instant::now();
    let initial_dir = default_install_dir();
    let mut ui_state = SetupUiState {
        mode: opts.mode,
        install_dir_text: initial_dir.to_string_lossy().into_owned(),
        install_dir: initial_dir,
        create_desktop: true,
        create_start_menu: true,
        enable_autostart: true,
        remove_config_on_uninstall: false,
        stage: SetupStage::Configure,
    };
    let mut worker_rx: Option<Receiver<WorkerEvent>> = None;
    let mut worker_handle: Option<JoinHandle<()>> = None;
    let mut schedule_self_delete = false;
    let mut running = true;

    let mut msg = windows::Win32::UI::WindowsAndMessaging::MSG::default();
    while running {
        while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
            if msg.message == WM_QUIT {
                running = false;
                break;
            }
            unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        if !running {
            break;
        }

        // Poll worker progress
        if let Some(ref rx) = worker_rx {
            while let Ok(ev) = rx.try_recv() {
                match ev {
                    WorkerEvent::Progress(p, label) => {
                        ui_state.stage = SetupStage::Working { progress: p, label };
                    }
                    WorkerEvent::Finished(Ok((installed_exe, message))) => {
                        if opts.mode == SetupMode::Uninstall {
                            schedule_self_delete = true;
                        }
                        ui_state.stage = SetupStage::Done {
                            installed_exe,
                            message,
                        };
                        if let Some(h) = worker_handle.take() {
                            let _ = h.join();
                        }
                    }
                    WorkerEvent::Finished(Err(err)) => {
                        ui_state.stage = SetupStage::Failed(err);
                        if let Some(h) = worker_handle.take() {
                            let _ = h.join();
                        }
                    }
                }
            }
            if !matches!(ui_state.stage, SetupStage::Working { .. }) {
                worker_rx = None;
            }
        }

        let (events, close_req, resize_opt, dpi_opt) = {
            let mut ib = inbox.borrow_mut();
            let evs = std::mem::take(&mut ib.egui_events);
            let cl = ib.close_requested;
            ib.close_requested = false;
            (evs, cl, ib.resized.take(), ib.dpi_changed.take())
        };
        if close_req {
            break;
        }
        if let Some(new_dpi) = dpi_opt {
            ppp = (new_dpi.max(48) as f32) / 96.0;
            inbox.borrow_mut().pixels_per_point = ppp;
        }
        if let Some((w, h)) = resize_opt {
            if w > 0 && h > 0 {
                client_size = (w, h);
                let _ = swap_chain.resize(w, h);
            }
        }

        let logical_size = Vec2::new((client_size.0 as f32) / ppp, (client_size.1 as f32) / ppp);
        let mut raw = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, logical_size)),
            time: Some(start_time.elapsed().as_secs_f64()),
            events,
            focused: true,
            ..Default::default()
        };
        if let Some(vp) = raw.viewports.get_mut(&raw.viewport_id) {
            vp.native_pixels_per_point = Some(ppp);
        }
        egui_ctx.set_pixels_per_point(ppp);

        let mut actions = SetupUiActions::default();
        let mut full_output = egui_ctx.run_ui(raw, |ui| {
            let (act, _) = render_setup_ui(ui, &mut ui_state);
            actions = act;
        });

        let repaint_delay = full_output
            .viewport_output
            .values()
            .map(|v| v.repaint_delay)
            .min()
            .unwrap_or(Duration::from_millis(100));

        let primitives = egui_ctx.tessellate(full_output.shapes, full_output.pixels_per_point);
        let _ = renderer.render(
            &swap_chain,
            [20.0 / 255.0, 20.0 / 255.0, 20.0 / 255.0, 1.0],
            full_output.pixels_per_point,
            &mut full_output.textures_delta,
            &primitives,
        );
        let _ = swap_chain.present(true);

        if actions.want_drag {
            unsafe {
                let _ = ReleaseCapture();
                let _ = SendMessageW(
                    hwnd,
                    WM_NCLBUTTONDOWN,
                    Some(WPARAM(HTCAPTION as usize)),
                    Some(LPARAM(0)),
                );
            }
        }
        if actions.want_browse {
            if let Ok(Some(chosen)) = pick_folder_dialog(Some(hwnd), Some(&ui_state.install_dir)) {
                ui_state.install_dir = normalize_picked_install_dir(&chosen);
                ui_state.install_dir_text = ui_state.install_dir.to_string_lossy().into_owned();
            }
        }
        if actions.want_start_install {
            let trimmed = ui_state.install_dir_text.trim();
            if !trimmed.is_empty() {
                ui_state.install_dir = PathBuf::from(trimmed);
                ui_state.stage = SetupStage::Working {
                    progress: 0.08,
                    label: "Подготовка установки...".into(),
                };
                let (rx, h) = spawn_install_worker(
                    ui_state.install_dir.clone(),
                    ui_state.create_desktop,
                    ui_state.create_start_menu,
                    ui_state.enable_autostart,
                    hwnd,
                );
                worker_rx = Some(rx);
                worker_handle = h;
            }
        }
        if actions.want_start_uninstall {
            ui_state.stage = SetupStage::Working {
                progress: 0.10,
                label: "Подготовка удаления...".into(),
            };
            let (rx, h) = spawn_uninstall_worker(
                ui_state.install_dir.clone(),
                ui_state.remove_config_on_uninstall,
                hwnd,
            );
            worker_rx = Some(rx);
            worker_handle = h;
        }
        if let Some(exe) = actions.want_launch_exe {
            let _ = Command::new(&exe).spawn();
            running = false;
        }
        if actions.want_close {
            running = false;
        }

        // Sleep cleanly on Win32 input/timer/worker messages when idle so the installer uses ~0% CPU.
        if running && !matches!(ui_state.stage, SetupStage::Working { .. }) && !repaint_delay.is_zero() {
            let wait_ms = repaint_delay.min(Duration::from_millis(120)).as_millis() as u32;
            if wait_ms > 0 {
                unsafe {
                    let _ = MsgWaitForMultipleObjects(None, false, wait_ms, QS_ALLINPUT);
                }
            }
        }
    }

    if let Some(h) = worker_handle.take() {
        let _ = h.join();
    }
    if opts.duration_ms.is_some() {
        unsafe {
            let _ = KillTimer(Some(hwnd), AUTO_EXIT_TIMER_ID);
        }
    }
    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        let _ = DestroyWindow(hwnd);
        let _ = UnregisterClassW(PCWSTR(class_w.as_ptr()), Some(hinstance));
    }

    if schedule_self_delete {
        schedule_self_cleanup_if_inside(&ui_state.install_dir);
    }

    Ok(())
}

struct SetupUiState {
    mode: SetupMode,
    install_dir: PathBuf,
    install_dir_text: String,
    create_desktop: bool,
    create_start_menu: bool,
    enable_autostart: bool,
    remove_config_on_uninstall: bool,
    stage: SetupStage,
}

#[derive(Default)]
struct SetupUiActions {
    want_close: bool,
    want_drag: bool,
    want_browse: bool,
    want_start_install: bool,
    want_start_uninstall: bool,
    want_launch_exe: Option<PathBuf>,
}

#[derive(Default, Debug, Clone, Copy)]
struct SetupUiMetrics {
    clip_rect: Option<Rect>,
    content_bottom_y: f32,
    footer_rect: Option<Rect>,
    install_card_rect: Option<Rect>,
    browse_btn_rect: Option<Rect>,
}

fn render_setup_ui(ui: &mut egui::Ui, state: &mut SetupUiState) -> (SetupUiActions, SetupUiMetrics) {
    let mut actions = SetupUiActions::default();
    let mut metrics = SetupUiMetrics::default();

    let can_close = !matches!(state.stage, SetupStage::Working { .. });
    if can_close
        && !ui.ctx().egui_wants_keyboard_input()
        && ui.input(|i| i.key_pressed(Key::Escape))
    {
        actions.want_close = true;
    }

    egui::CentralPanel::default()
        .frame(
            egui::Frame::new()
                .fill(BG_BASE)
                .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                .inner_margin(egui::Margin::same(22)),
        )
        .show(ui, |ui| {
            let clip = ui.max_rect();
            metrics.clip_rect = Some(clip);

            // Top draggable header bar
            let header_resp = ui
                .horizontal(|ui| {
                    let (logo_r, _) = ui.allocate_exact_size(vec2(32.0, 32.0), Sense::hover());
                    paint_shadowrs_logo(ui, logo_r.center(), 30.0);
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new("ShadowRS")
                            .font(font_semibold(18.0))
                            .color(TEXT_PRIMARY),
                    );
                    ui.add_space(6.0);
                    ui.label(muted_text(format!("v{APP_VERSION}")));

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if can_close
                            && nv_icon_button(ui, Icon::Close, TEXT_SECONDARY, "Закрыть").clicked()
                        {
                            actions.want_close = true;
                        }
                    });
                })
                .response;

            let drag_rect = Rect::from_min_max(
                header_resp.rect.min,
                pos2(header_resp.rect.max.x - 42.0, header_resp.rect.max.y),
            );
            let drag_resp = ui.interact(drag_rect, ui.scope_id().with("setup_drag"), Sense::drag());
            if drag_resp.drag_started() {
                actions.want_drag = true;
            }

            ui.add_space(12.0);
            hairline_divider(ui);
            ui.add_space(16.0);

            match &state.stage {
                SetupStage::Configure if state.mode == SetupMode::Install => {
                    ui.label(
                        RichText::new("Установка ShadowRS")
                            .font(font_semibold(16.5))
                            .color(TEXT_PRIMARY),
                    );
                    ui.add_space(4.0);
                    ui.label(secondary_text(
                        "Мгновенные повторы в ОЗУ, запись игр без потери FPS и встроенный редактор.",
                    ));
                    ui.add_space(16.0);

                    // Install location card
                    let install_card_resp = egui::Frame::new()
                        .fill(BG_SURFACE)
                        .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                        .corner_radius(CornerRadius::same(CARD_RADIUS as u8))
                        .inner_margin(egui::Margin::same(14))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.label(muted_text("Папка установки"));
                            ui.add_space(6.0);
                            ui.horizontal(|ui| {
                                let browse_w = 96.0;
                                let well_pad = 22.0;
                                let spacing = ui.spacing().item_spacing.x;
                                let edit_w =
                                    (ui.available_width() - browse_w - well_pad - spacing)
                                        .max(160.0);
                                egui::Frame::new()
                                    .fill(BG_WELL)
                                    .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                                    .corner_radius(CornerRadius::same(SMALL_RADIUS as u8))
                                    .inner_margin(egui::Margin::symmetric(10, 6))
                                    .show(ui, |ui| {
                                        let r = ui.add(
                                            egui::TextEdit::singleline(&mut state.install_dir_text)
                                                .frame(egui::Frame::NONE)
                                                .desired_width(edit_w),
                                        );
                                        if r.changed() {
                                            state.install_dir =
                                                PathBuf::from(state.install_dir_text.trim());
                                        }
                                    });
                                let browse_resp = nv_button(ui, "Изменить", None, false, false);
                                metrics.browse_btn_rect = Some(browse_resp.rect);
                                if browse_resp.clicked() {
                                    actions.want_browse = true;
                                }
                            });
                        });
                    metrics.install_card_rect = Some(install_card_resp.response.rect);

                    ui.add_space(12.0);

                    // Options card
                    let options_resp = egui::Frame::new()
                        .fill(BG_SURFACE)
                        .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                        .corner_radius(CornerRadius::same(CARD_RADIUS as u8))
                        .inner_margin(egui::Margin::same(14))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            option_row(ui, "Ярлык на рабочем столе", &mut state.create_desktop);
                            ui.add_space(8.0);
                            hairline_divider(ui);
                            ui.add_space(8.0);
                            option_row(ui, "Ярлык в меню «Пуск»", &mut state.create_start_menu);
                            ui.add_space(8.0);
                            hairline_divider(ui);
                            ui.add_space(8.0);
                            option_row(
                                ui,
                                "Запускать вместе с Windows",
                                &mut state.enable_autostart,
                            );
                        });
                    metrics.content_bottom_y = options_resp.response.rect.max.y;

                    // Bottom primary action pinned cleanly inside clip rect
                    let btn_rect = Rect::from_min_max(
                        pos2(clip.min.x, clip.max.y - 42.0),
                        pos2(clip.max.x, clip.max.y),
                    );
                    metrics.footer_rect = Some(btn_rect);
                    let path_valid = !state.install_dir_text.trim().is_empty();
                    let btn_label =
                        if path_valid && state.install_dir.join("shadowrs.exe").is_file() {
                            "Обновить ShadowRS"
                        } else {
                            "Установить ShadowRS"
                        };
                    if draw_full_width_primary_btn(ui, btn_rect, btn_label, path_valid) {
                        actions.want_start_install = true;
                    }
                }

                SetupStage::Configure => {
                    // Uninstall confirmation
                    ui.label(
                        RichText::new("Удаление ShadowRS")
                            .font(font_semibold(16.5))
                            .color(TEXT_PRIMARY),
                    );
                    ui.add_space(6.0);
                    ui.label(secondary_text(format!(
                        "Программа будет удалена из {}",
                        state.install_dir.display()
                    )));
                    ui.add_space(16.0);

                    let card_resp = egui::Frame::new()
                        .fill(BG_SURFACE)
                        .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                        .corner_radius(CornerRadius::same(CARD_RADIUS as u8))
                        .inner_margin(egui::Margin::same(14))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            option_row(
                                ui,
                                "Удалить настройки и журнал",
                                &mut state.remove_config_on_uninstall,
                            );
                            ui.add_space(8.0);
                            ui.label(muted_text(
                                "Записанные клипы в папке «Видео» никогда не удаляются.",
                            ));
                        });
                    metrics.content_bottom_y = card_resp.response.rect.max.y;

                    let bar_rect = Rect::from_min_max(
                        pos2(clip.min.x, clip.max.y - 38.0),
                        pos2(clip.max.x, clip.max.y),
                    );
                    metrics.footer_rect = Some(bar_rect);
                    let mut bar_ui = ui.new_child(
                        egui::UiBuilder::new()
                            .max_rect(bar_rect)
                            .layout(egui::Layout::right_to_left(egui::Align::Center)),
                    );
                    if nv_danger_button(&mut bar_ui, "Удалить ShadowRS", Some(Icon::Trash))
                        .clicked()
                    {
                        actions.want_start_uninstall = true;
                    }
                    if nv_button(&mut bar_ui, "Отмена", None, false, false).clicked() {
                        actions.want_close = true;
                    }
                }

                SetupStage::Working { progress, label } => {
                    ui.add_space(96.0);
                    let work_resp = ui.vertical_centered(|ui| {
                        ui.spinner();
                        ui.add_space(14.0);
                        ui.label(
                            RichText::new(label)
                                .font(font_semibold(14.5))
                                .color(TEXT_PRIMARY),
                        );
                        ui.add_space(18.0);
                        let bar_w = (ui.available_width() - 40.0).max(200.0);
                        let (r, _) = ui.allocate_exact_size(vec2(bar_w, 6.0), Sense::hover());
                        ui.painter().rect_filled(r, 3.0, BG_TRACK);
                        let fill = Rect::from_min_max(
                            r.min,
                            pos2(r.min.x + r.width() * progress.clamp(0.05, 1.0), r.max.y),
                        );
                        ui.painter().rect_filled(fill, 3.0, ACCENT_NV);
                    });
                    metrics.content_bottom_y = work_resp.response.rect.max.y;
                }

                SetupStage::Done {
                    installed_exe,
                    message,
                } => {
                    ui.add_space(48.0);
                    let done_resp = ui.vertical_centered(|ui| {
                        let (badge_r, _) = ui.allocate_exact_size(vec2(56.0, 56.0), Sense::hover());
                        ui.painter()
                            .circle_filled(badge_r.center(), 28.0, ACCENT_NV_SURFACE);
                        ui.painter().circle_stroke(
                            badge_r.center(),
                            28.0,
                            Stroke::new(1.5, ACCENT_NV),
                        );
                        paint_svg_icon(ui, badge_r.center(), 26.0, Icon::Check, ACCENT_NV);

                        ui.add_space(14.0);
                        ui.label(
                            RichText::new(if state.mode == SetupMode::Install {
                                "ShadowRS установлен"
                            } else {
                                "ShadowRS удалён"
                            })
                            .font(font_semibold(18.0))
                            .color(TEXT_PRIMARY),
                        );
                        ui.add_space(6.0);
                        ui.label(secondary_text(message));
                        if installed_exe.is_some() {
                            ui.add_space(12.0);
                            ui.label(muted_text(
                                "Открыть оверлей: Alt+Z  ·  Сохранить повтор: Alt+F10",
                            ));
                        }
                    });
                    metrics.content_bottom_y = done_resp.response.rect.max.y;

                    let btn_rect = Rect::from_min_max(
                        pos2(clip.min.x, clip.max.y - 42.0),
                        pos2(clip.max.x, clip.max.y),
                    );
                    metrics.footer_rect = Some(btn_rect);
                    if let Some(exe) = installed_exe {
                        let primary_w = (btn_rect.width() - 106.0).max(180.0);
                        let launch_r =
                            Rect::from_min_size(btn_rect.min, vec2(primary_w, btn_rect.height()));
                        if draw_full_width_primary_btn(ui, launch_r, "Запустить ShadowRS", true) {
                            actions.want_launch_exe = Some(exe.clone());
                        }
                        let close_r = Rect::from_min_max(
                            pos2(launch_r.max.x + 10.0, btn_rect.min.y),
                            btn_rect.max,
                        );
                        if draw_secondary_box_btn(ui, close_r, "Закрыть") {
                            actions.want_close = true;
                        }
                    } else if draw_full_width_primary_btn(ui, btn_rect, "Готово", true) {
                        actions.want_close = true;
                    }
                }

                SetupStage::Failed(err) => {
                    ui.add_space(28.0);
                    let err_resp = egui::Frame::new()
                        .fill(ACCENT_REC_SURFACE)
                        .stroke(Stroke::new(1.0, ACCENT_REC))
                        .corner_radius(CornerRadius::same(CARD_RADIUS as u8))
                        .inner_margin(egui::Margin::same(16))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.label(
                                RichText::new("Не удалось завершить операцию")
                                    .font(font_semibold(15.0))
                                    .color(ACCENT_REC),
                            );
                            ui.add_space(6.0);
                            ui.label(
                                RichText::new(err)
                                    .font(font_regular(12.5))
                                    .color(TEXT_PRIMARY),
                            );
                        });
                    metrics.content_bottom_y = err_resp.response.rect.max.y;

                    let btn_rect = Rect::from_min_max(
                        pos2(clip.min.x, clip.max.y - 42.0),
                        pos2(clip.max.x, clip.max.y),
                    );
                    metrics.footer_rect = Some(btn_rect);
                    if draw_secondary_box_btn(ui, btn_rect, "Закрыть") {
                        actions.want_close = true;
                    }
                }
            }
        });

    (actions, metrics)
}

fn option_row(ui: &mut egui::Ui, label: &str, value: &mut bool) {
    ui.horizontal(|ui| {
        ui.label(body_text(label));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let _ = nv_toggle(ui, value);
        });
    });
}

fn draw_full_width_primary_btn(ui: &mut egui::Ui, rect: Rect, label: &str, enabled: bool) -> bool {
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let resp = ui.interact(rect, ui.scope_id().with(("primary_btn", label)), sense);
    let fill = if !enabled {
        Color32::from_rgb(56, 68, 36)
    } else if resp.is_pointer_button_down_on() {
        Color32::from_rgb(98, 155, 0)
    } else if resp.hovered() {
        Color32::from_rgb(134, 206, 0)
    } else {
        ACCENT_NV
    };
    let text_col = if enabled {
        Color32::from_rgb(14, 14, 14)
    } else {
        Color32::from_rgb(150, 156, 142)
    };
    ui.painter().rect_filled(rect, CARD_RADIUS, fill);
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        label,
        font_semibold(14.0),
        text_col,
    );
    if enabled {
        resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked()
    } else {
        false
    }
}

fn draw_secondary_box_btn(ui: &mut egui::Ui, rect: Rect, label: &str) -> bool {
    let resp = ui.interact(rect, ui.scope_id().with(("sec_btn", label)), Sense::click());
    let fill = if resp.hovered() {
        Color32::from_rgb(42, 42, 42)
    } else {
        BG_SURFACE
    };
    ui.painter().rect_filled(rect, CARD_RADIUS, fill);
    ui.painter().rect_stroke(
        rect,
        CARD_RADIUS,
        Stroke::new(1.0, BORDER_SUBTLE),
        StrokeKind::Inside,
    );
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        label,
        font_semibold(13.5),
        TEXT_PRIMARY,
    );
    resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked()
}

unsafe extern "system" fn setup_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<SetupInbox>;
    if ptr.is_null() {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    let Ok(mut inbox) = (&*ptr).try_borrow_mut() else {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    };
    let ppp = inbox.pixels_per_point.max(0.5);

    match msg {
        WM_SETUP_WAKE => LRESULT(0),
        WM_TIMER if wparam.0 == AUTO_EXIT_TIMER_ID => {
            inbox.close_requested = true;
            LRESULT(0)
        }
        WM_SIZE => {
            let w = (lparam.0 & 0xFFFF) as u32;
            let h = ((lparam.0 >> 16) & 0xFFFF) as u32;
            inbox.resized = Some((w, h));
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
            inbox.dpi_changed = Some(new_dpi);
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let x = (lparam.0 & 0xFFFF) as i16 as f32 / ppp;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32 / ppp;
            inbox.egui_events.push(Event::PointerMoved(Pos2::new(x, y)));
            LRESULT(0)
        }
        WM_LBUTTONDOWN | WM_LBUTTONUP => {
            let pressed = msg == WM_LBUTTONDOWN;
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
            let x = (lparam.0 & 0xFFFF) as i16 as f32 / ppp;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32 / ppp;
            inbox.egui_events.push(Event::PointerButton {
                pos: Pos2::new(x, y),
                button: PointerButton::Primary,
                pressed,
                modifiers: Modifiers::NONE,
            });
            LRESULT(0)
        }
        WM_KEYDOWN | WM_KEYUP => {
            let pressed = msg == WM_KEYDOWN;
            let key = match wparam.0 as u32 {
                0x08 => Some(Key::Backspace),
                0x0D => Some(Key::Enter),
                0x1B => Some(Key::Escape),
                0x25 => Some(Key::ArrowLeft),
                0x27 => Some(Key::ArrowRight),
                0x2E => Some(Key::Delete),
                _ => None,
            };
            if let Some(k) = key {
                inbox.egui_events.push(Event::Key {
                    key: k,
                    physical_key: Some(k),
                    pressed,
                    repeat: false,
                    modifiers: Modifiers::NONE,
                });
            }
            LRESULT(0)
        }
        WM_CHAR => {
            if let Some(ch) = char::from_u32(wparam.0 as u32) {
                if !ch.is_control() {
                    inbox.egui_events.push(Event::Text(ch.to_string()));
                }
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            inbox.close_requested = true;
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

    fn run_headless_setup_frame(state: &mut SetupUiState, ppp: f32) -> SetupUiMetrics {
        let ctx = egui::Context::default();
        configure_nvidia_theme_and_fonts(&ctx);
        ctx.set_pixels_per_point(ppp);

        let mut metrics = SetupUiMetrics::default();
        for _ in 0..2 {
            let mut raw = RawInput {
                screen_rect: Some(Rect::from_min_size(
                    Pos2::ZERO,
                    Vec2::new(SETUP_WIDTH, SETUP_HEIGHT),
                )),
                focused: true,
                ..Default::default()
            };
            if let Some(vp) = raw.viewports.get_mut(&raw.viewport_id) {
                vp.native_pixels_per_point = Some(ppp);
            }
            let mut out = ctx.run_ui(raw, |ui| {
                let (_, m) = render_setup_ui(ui, state);
                metrics = m;
            });
            out.textures_delta.clear();
        }
        metrics
    }

    #[test]
    fn configure_install_layout_has_no_overlap_and_fits_inside_window() {
        for ppp in [1.0f32, 1.25, 1.5] {
            let mut state = SetupUiState {
                mode: SetupMode::Install,
                install_dir: PathBuf::from(r"C:\Users\Administrator\AppData\Local\Programs\ShadowRS"),
                install_dir_text: r"C:\Users\Administrator\AppData\Local\Programs\ShadowRS".into(),
                create_desktop: true,
                create_start_menu: true,
                enable_autostart: true,
                remove_config_on_uninstall: false,
                stage: SetupStage::Configure,
            };
            let m = run_headless_setup_frame(&mut state, ppp);
            let clip = m.clip_rect.expect("clip_rect");
            let footer = m.footer_rect.expect("footer_rect");
            let card = m.install_card_rect.expect("install_card_rect");
            let browse = m.browse_btn_rect.expect("browse_btn_rect");

            assert!(
                m.content_bottom_y + 16.0 <= footer.min.y,
                "ppp={ppp}: options card bottom ({:.1}) overlaps or crowds install button top ({:.1})",
                m.content_bottom_y,
                footer.min.y
            );
            assert!(
                footer.max.y <= clip.max.y + 0.5,
                "ppp={ppp}: footer bottom ({:.1}) exceeds clip ({:.1})",
                footer.max.y,
                clip.max.y
            );
            assert!(
                browse.max.x <= card.max.x - 4.0,
                "ppp={ppp}: browse button right ({:.1}) overflows install card right ({:.1})",
                browse.max.x,
                card.max.x
            );
        }
    }

    #[test]
    fn configure_uninstall_done_and_failed_layouts_have_no_overlap() {
        let mut uninstall_state = SetupUiState {
            mode: SetupMode::Uninstall,
            install_dir: PathBuf::from(r"C:\Users\Administrator\AppData\Local\Programs\ShadowRS"),
            install_dir_text: r"C:\Users\Administrator\AppData\Local\Programs\ShadowRS".into(),
            create_desktop: true,
            create_start_menu: true,
            enable_autostart: true,
            remove_config_on_uninstall: false,
            stage: SetupStage::Configure,
        };
        let um = run_headless_setup_frame(&mut uninstall_state, 1.0);
        let u_footer = um.footer_rect.expect("uninstall footer");
        assert!(
            um.content_bottom_y + 16.0 <= u_footer.min.y,
            "uninstall card ({:.1}) overlaps footer ({:.1})",
            um.content_bottom_y,
            u_footer.min.y
        );

        let mut done_state = SetupUiState {
            mode: SetupMode::Install,
            install_dir: PathBuf::from(r"C:\Users\VeryLongUserName\AppData\Local\Programs\ShadowRS"),
            install_dir_text: r"C:\Users\VeryLongUserName\AppData\Local\Programs\ShadowRS".into(),
            create_desktop: true,
            create_start_menu: true,
            enable_autostart: true,
            remove_config_on_uninstall: false,
            stage: SetupStage::Done {
                installed_exe: Some(PathBuf::from(
                    r"C:\Users\VeryLongUserName\AppData\Local\Programs\ShadowRS\shadowrs.exe",
                )),
                message: r"Установлено в C:\Users\VeryLongUserName\AppData\Local\Programs\ShadowRS".into(),
            },
        };
        let dm = run_headless_setup_frame(&mut done_state, 1.0);
        let d_footer = dm.footer_rect.expect("done footer");
        assert!(
            dm.content_bottom_y + 16.0 <= d_footer.min.y,
            "done content ({:.1}) overlaps footer ({:.1})",
            dm.content_bottom_y,
            d_footer.min.y
        );

        let mut failed_state = SetupUiState {
            mode: SetupMode::Install,
            install_dir: PathBuf::from(r"C:\ShadowRS"),
            install_dir_text: r"C:\ShadowRS".into(),
            create_desktop: true,
            create_start_menu: true,
            enable_autostart: true,
            remove_config_on_uninstall: false,
            stage: SetupStage::Failed("Не удалось заменить shadowrs.exe: отказано в доступе".into()),
        };
        let fm = run_headless_setup_frame(&mut failed_state, 1.0);
        let f_footer = fm.footer_rect.expect("failed footer");
        assert!(
            fm.content_bottom_y + 16.0 <= f_footer.min.y,
            "failed card ({:.1}) overlaps footer ({:.1})",
            fm.content_bottom_y,
            f_footer.min.y
        );
    }

    #[test]
    fn normalize_picked_install_dir_appends_shadowrs_for_non_empty_parent() {
        let base = std::env::temp_dir().join(format!("shadowrs_norm_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let non_empty = base.join("Games");
        let empty = base.join("CustomEmpty");
        let named = base.join("ShadowRS");
        fs::create_dir_all(&non_empty).unwrap();
        fs::write(non_empty.join("other.txt"), b"x").unwrap();
        fs::create_dir_all(&empty).unwrap();
        fs::create_dir_all(&named).unwrap();
        fs::write(named.join("other.txt"), b"x").unwrap();

        assert_eq!(normalize_picked_install_dir(&non_empty), non_empty.join("ShadowRS"));
        assert_eq!(normalize_picked_install_dir(&empty), empty);
        assert_eq!(normalize_picked_install_dir(&named), named);

        let _ = fs::remove_dir_all(&base);
    }
}
