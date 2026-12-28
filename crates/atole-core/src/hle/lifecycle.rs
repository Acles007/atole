//! Console application state notifications, ported from `refs/vodka`
//! `crates/larp-hle/src/modules/lifecycle.rs` (v0.9.2, GPL-3.0).
//!
//! A console title registers a suspend routine with
//! `RegisterAppStateChangeNotification` and expects the registration to
//! succeed. The PC Win32 API is in `api-ms-win-core-psm-appnotify-*` and
//! fails or delivers package-identity notifications for a process without
//! package identity; VODKA serves the registration itself and never invokes
//! the routine on normal startup (only when the runner ends the title).
#![allow(non_snake_case)]

use std::ffi::c_void;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

/// `APPLICATION_STATE_CHANGE_HANDLER`: `quiesced` is zero when the title
/// resumes and non-zero before it is suspended.
type Routine = extern "system" fn(u8, *mut c_void);

/// Registration id, routine and context of each suspend routine.
static ROUTINES: Mutex<Vec<(usize, Routine, usize)>> = Mutex::new(Vec::new());

const ERROR_INVALID_PARAMETER: u32 = 87;

pub extern "system" fn RegisterAppStateChangeNotification(
    routine: Option<Routine>,
    context: *mut c_void,
    registration: *mut usize,
) -> u32 {
    let Some(routine) = routine else {
        return ERROR_INVALID_PARAMETER;
    };
    if registration.is_null() {
        return ERROR_INVALID_PARAMETER;
    }
    static NEXT: AtomicUsize = AtomicUsize::new(1);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    ROUTINES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push((id, routine, context as usize));
    // SAFETY: checked non-null; the title passes room for its registration.
    unsafe { registration.write(id) };
    0
}

pub extern "system" fn UnregisterAppStateChangeNotification(registration: usize) {
    ROUTINES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|&(id, ..)| id != registration);
}

pub(super) fn module() -> super::HleModule {
    super::HleModule {
        name: "lifecycle",
        dlls: &["api-ms-win-core-psm-appnotify-*"],
        exports: vec![
            super::HleExport {
                name: "RegisterAppStateChangeNotification",
                address: RegisterAppStateChangeNotification as *const () as usize,
            },
            super::HleExport {
                name: "UnregisterAppStateChangeNotification",
                address: UnregisterAppStateChangeNotification as *const () as usize,
            },
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hle::lookup;

    extern "system" fn suspend(_quiesced: u8, _context: *mut c_void) {}

    #[test]
    fn registers_and_unregisters_with_console_error_code() {
        let _guard = crate::hle::test_support::lock_globals();
        let mut id = 0usize;
        assert_eq!(
            RegisterAppStateChangeNotification(Some(suspend), std::ptr::null_mut(), &mut id),
            0
        );
        assert_ne!(id, 0);
        assert_eq!(
            RegisterAppStateChangeNotification(None, std::ptr::null_mut(), &mut id),
            ERROR_INVALID_PARAMETER
        );
        assert_eq!(
            RegisterAppStateChangeNotification(
                Some(suspend),
                std::ptr::null_mut(),
                std::ptr::null_mut()
            ),
            ERROR_INVALID_PARAMETER
        );
        UnregisterAppStateChangeNotification(id);
        assert_eq!(
            lookup(
                "api-ms-win-core-psm-appnotify-l1-1-0.dll",
                "RegisterAppStateChangeNotification"
            ),
            Some(RegisterAppStateChangeNotification as *const () as usize)
        );
        assert!(
            lookup(
                "api-ms-win-core-psm-appnotify-l1-1-0.dll",
                "UnregisterAppStateChangeNotification"
            )
            .is_some()
        );
    }
}
