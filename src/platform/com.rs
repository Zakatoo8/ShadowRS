//! Strict RAII COM apartment guard (`ComGuard`).
//!
//! Guarantees the Windows COM discipline required by ShadowRS:
//! - Calls `CoUninitialize()` on `Drop` **only** when `CoInitializeEx` returned `S_OK` or `S_FALSE`.
//! - Never calls `CoUninitialize()` on `RPC_E_CHANGED_MODE` or any error.
//! - Marked `!Send` and `!Sync` so it can never be dropped on a different thread.

use std::marker::PhantomData;

use windows::core::HRESULT;
use windows::Win32::Foundation::{RPC_E_CHANGED_MODE, S_FALSE, S_OK};
use windows::Win32::System::Com::{
    CoInitializeEx, CoUninitialize, COINIT, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
    COINIT_MULTITHREADED,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComApartment {
    /// Single-Threaded Apartment (required for UI thread, Shell thumbnails, OLE/D&D).
    Sta,
    /// Multi-Threaded Apartment (used by capture, audio, encoder, and decoder workers).
    Mta,
}

impl ComApartment {
    fn coinit_flags(self) -> COINIT {
        match self {
            Self::Sta => COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE,
            Self::Mta => COINIT_MULTITHREADED,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Sta => "STA",
            Self::Mta => "MTA",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ComError {
    /// The thread was already initialized with the incompatible apartment model (`RPC_E_CHANGED_MODE`).
    ChangedMode {
        requested: ComApartment,
        hresult: HRESULT,
    },
    /// `CoInitializeEx` failed with another HRESULT.
    InitFailed {
        requested: ComApartment,
        hresult: HRESULT,
    },
}

impl std::fmt::Display for ComError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ChangedMode { requested, hresult } => write!(
                f,
                "CoInitializeEx({}) failed with RPC_E_CHANGED_MODE (0x{:08X}): thread already uses another COM apartment",
                requested.as_str(),
                hresult.0 as u32
            ),
            Self::InitFailed { requested, hresult } => write!(
                f,
                "CoInitializeEx({}) failed with HRESULT 0x{:08X}",
                requested.as_str(),
                hresult.0 as u32
            ),
        }
    }
}

impl std::error::Error for ComError {}

/// Thread-confined RAII guard for a Windows COM apartment.
#[derive(Debug)]
pub struct ComGuard {
    should_uninit: bool,
    apartment: Option<ComApartment>,
    // Raw pointer phantom makes `ComGuard` both `!Send` and `!Sync`.
    _not_send_sync: PhantomData<*const ()>,
}

impl ComGuard {
    /// Initializes COM with the exact requested apartment (`STA` or `MTA`).
    ///
    /// Returns `Err(ComError::ChangedMode)` if the thread is already initialized in the opposite
    /// apartment, without calling `CoUninitialize`.
    pub fn init(apartment: ComApartment) -> Result<Self, ComError> {
        // SAFETY: `pvreserved` must be `None` per Win32 documentation.
        let hr = unsafe { CoInitializeEx(None, apartment.coinit_flags()) };

        if hr == S_OK || hr == S_FALSE {
            Ok(Self {
                should_uninit: true,
                apartment: Some(apartment),
                _not_send_sync: PhantomData,
            })
        } else if hr == RPC_E_CHANGED_MODE {
            Err(ComError::ChangedMode {
                requested: apartment,
                hresult: hr,
            })
        } else {
            Err(ComError::InitFailed {
                requested: apartment,
                hresult: hr,
            })
        }
    }

    /// Initializes an STA apartment on the current thread.
    pub fn sta() -> Result<Self, ComError> {
        Self::init(ComApartment::Sta)
    }

    /// Initializes an MTA apartment on the current thread.
    pub fn mta() -> Result<Self, ComError> {
        Self::init(ComApartment::Mta)
    }

    /// Initializes STA if COM is not yet initialized on this thread; if the thread already owns
    /// an MTA apartment (`RPC_E_CHANGED_MODE`), returns a no-op guard that will NOT call
    /// `CoUninitialize()` on drop.
    pub fn attach_existing_or_sta() -> Result<Self, ComError> {
        Self::attach_existing_or(ComApartment::Sta)
    }

    /// Initializes MTA if COM is not yet initialized on this thread; if the thread already owns
    /// an STA apartment (`RPC_E_CHANGED_MODE`), returns a no-op guard that will NOT call
    /// `CoUninitialize()` on drop.
    pub fn attach_existing_or_mta() -> Result<Self, ComError> {
        Self::attach_existing_or(ComApartment::Mta)
    }

    fn attach_existing_or(preferred: ComApartment) -> Result<Self, ComError> {
        match Self::init(preferred) {
            Ok(guard) => Ok(guard),
            Err(ComError::ChangedMode { .. }) => Ok(Self {
                should_uninit: false,
                apartment: None,
                _not_send_sync: PhantomData,
            }),
            Err(other) => Err(other),
        }
    }

    /// Returns `true` if dropping this guard will invoke `CoUninitialize()`.
    pub const fn owns_init(&self) -> bool {
        self.should_uninit
    }

    pub const fn apartment(&self) -> Option<ComApartment> {
        self.apartment
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            // SAFETY: Balanced strictly 1:1 with a prior `S_OK` / `S_FALSE` from `CoInitializeEx`
            // on this same thread (`ComGuard` is `!Send`).
            unsafe {
                CoUninitialize();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sta_nested_and_mta_conflict_never_corrupts_apartment() {
        let handle = std::thread::spawn(|| {
            let outer_sta = ComGuard::sta().expect("fresh thread STA init should succeed");
            assert!(outer_sta.owns_init());

            // Nested STA returns S_FALSE and also owns its paired CoUninitialize.
            let inner_sta = ComGuard::sta().expect("nested STA init should succeed");
            assert!(inner_sta.owns_init());

            // Requesting MTA on an STA thread must fail with ChangedMode and NOT uninit STA.
            let mta_err = ComGuard::mta().expect_err("MTA on STA thread must fail");
            assert!(matches!(mta_err, ComError::ChangedMode { .. }));

            // attach_existing_or_mta must succeed as a non-owning guard (owns_init == false).
            let noop = ComGuard::attach_existing_or_mta().expect("attach_existing_or_mta");
            assert!(!noop.owns_init());
            drop(noop);

            drop(inner_sta);

            // Outer STA must still be active (requesting MTA still returns ChangedMode).
            assert!(matches!(
                ComGuard::mta(),
                Err(ComError::ChangedMode { .. })
            ));

            drop(outer_sta);

            // Once all STA guards dropped, the thread can cleanly enter MTA.
            let mta = ComGuard::mta().expect("MTA after full STA teardown should succeed");
            assert!(mta.owns_init());
        });

        handle.join().expect("COM test thread panicked");
    }
}
