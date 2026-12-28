//! Named Win32 Mutex single-instance lock + existing-instance activation via registered window message.

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;

use windows::core::PCWSTR;
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE, HWND, LPARAM, WPARAM,
};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, FindWindowW, GetWindowThreadProcessId, PostMessageW,
    RegisterWindowMessageW,
};

/// Default per-session named mutex preventing duplicate ShadowRS instances.
pub const DEFAULT_MUTEX_NAME: &str = r"Local\ShadowRS_SingleInstance_Mutex_v2";
/// Window class name used by the primary instance's sentinel/control window.
pub const INSTANCE_WINDOW_CLASS: &str = "ShadowRS_InstanceSentinel_v2";
/// Registered Win32 window message sent by a secondary launch to wake/focus the primary instance.
pub const ACTIVATE_MESSAGE_NAME: &str = "ShadowRS_ActivateExistingInstance_v2";

#[derive(Debug)]
pub enum SingleInstanceError {
    CreateMutexFailed(String),
}

impl std::fmt::Display for SingleInstanceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::CreateMutexFailed(msg) => write!(f, "CreateMutexW failed: {msg}"),
        }
    }
}

impl std::error::Error for SingleInstanceError {}

/// Owns the Win32 named mutex handle for the lifetime of the primary ShadowRS process.
#[derive(Debug)]
pub struct SingleInstanceGuard {
    handle: HANDLE,
}

// SAFETY: A Win32 kernel mutex handle owned exclusively by this guard can be closed on shutdown
// (we do not pass `bInitialOwner = true`, so closing does not depend on owning thread affinity).
unsafe impl Send for SingleInstanceGuard {}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        if !self.handle.is_invalid() && !self.handle.0.is_null() {
            // SAFETY: `self.handle` was created by `CreateMutexW` and is closed exactly once here.
            let _ = unsafe { CloseHandle(self.handle) };
            self.handle = HANDLE::default();
        }
    }
}

#[derive(Debug)]
pub enum InstanceLock {
    /// This process is the primary (only) instance. Keep the guard alive until exit.
    Primary(SingleInstanceGuard),
    /// Another ShadowRS process already holds the mutex.
    AlreadyRunning,
}

/// Acquires the default ShadowRS single-instance mutex.
pub fn acquire_default() -> Result<InstanceLock, SingleInstanceError> {
    acquire_named(DEFAULT_MUTEX_NAME)
}

/// Acquires a named Win32 mutex to enforce single-instance execution.
pub fn acquire_named(mutex_name: &str) -> Result<InstanceLock, SingleInstanceError> {
    let wide = to_wide_null(mutex_name);

    // SAFETY: `wide` is null-terminated; `bInitialOwner = false` ensures mutex ownership is
    // handle-lifetime based without thread-affinity abandoned-mutex hazards.
    let handle = unsafe { CreateMutexW(None, false, PCWSTR(wide.as_ptr())) }
        .map_err(|e| SingleInstanceError::CreateMutexFailed(e.to_string()))?;

    // Check `GetLastError()` immediately after `CreateMutexW` to distinguish creation vs opening.
    let last_err = unsafe { GetLastError() };
    if last_err == ERROR_ALREADY_EXISTS {
        // SAFETY: Close our duplicate handle immediately so we don't leak it.
        let _ = unsafe { CloseHandle(handle) };
        return Ok(InstanceLock::AlreadyRunning);
    }

    Ok(InstanceLock::Primary(SingleInstanceGuard { handle }))
}

/// Registers (or retrieves) the cross-process Win32 message ID used to wake the primary instance.
pub fn activate_window_message_id() -> u32 {
    let wide = to_wide_null(ACTIVATE_MESSAGE_NAME);
    // SAFETY: `wide` is a valid null-terminated UTF-16 string.
    unsafe { RegisterWindowMessageW(PCWSTR(wide.as_ptr())) }
}

/// Attempts to locate the running primary instance's sentinel window and post the activation message.
///
/// Returns `true` if an existing window was found and the activation message was posted.
pub fn notify_existing_instance(window_class: &str) -> bool {
    let class_wide = to_wide_null(window_class);
    // SAFETY: `class_wide` is a valid null-terminated UTF-16 string.
    let Ok(hwnd) = (unsafe { FindWindowW(PCWSTR(class_wide.as_ptr()), PCWSTR::null()) }) else {
        return false;
    };
    if hwnd == HWND::default() {
        return false;
    }

    let mut pid: u32 = 0;
    // SAFETY: `pid` is a valid mutable `u32`.
    unsafe {
        let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid != 0 {
            let _ = AllowSetForegroundWindow(pid);
        }
    }

    let msg_id = activate_window_message_id();
    if msg_id == 0 {
        return false;
    }

    // SAFETY: Posting a registered notification message to an existing HWND.
    unsafe { PostMessageW(Some(hwnd), msg_id, WPARAM(0), LPARAM(0)) }.is_ok()
}

fn to_wide_null(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    #[test]
    fn named_mutex_enforces_single_instance_and_releases_on_drop() {
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let name = format!(r"Local\ShadowRS_UnitTest_Mutex_{}_{id}", std::process::id());

        let first = acquire_named(&name).expect("first acquire should succeed");
        let guard = match first {
            InstanceLock::Primary(g) => g,
            InstanceLock::AlreadyRunning => panic!("first acquire should be Primary"),
        };

        let second = acquire_named(&name).expect("second acquire should not error");
        assert!(
            matches!(second, InstanceLock::AlreadyRunning),
            "second acquire while primary is alive must report AlreadyRunning"
        );

        drop(guard);

        let third = acquire_named(&name).expect("re-acquire after drop should succeed");
        assert!(
            matches!(third, InstanceLock::Primary(_)),
            "after primary drops, mutex must be acquirable again"
        );
    }
}
