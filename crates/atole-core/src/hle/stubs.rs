//! Minimal fake exports for console DLLs observed in a Series title exe.
//!
//! These keep import binding working until the real modules land. Signatures
//! match the upstream console APIs; calls log once and return zero/null.
//! (DirectStorage lives in `hle/dstorage.rs`; audio decoding in `hle/apu.rs`.)

#![allow(non_snake_case)]
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::ffi::c_void;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use windows_sys::core::HRESULT;
use windows_sys::Win32::Foundation::S_OK;

use super::{HleExport, HleModule};
use crate::logging;

fn note_stub(name: &'static str) {
    static SEEN: OnceLock<Mutex<Vec<&'static str>>> = OnceLock::new();
    let seen = SEEN.get_or_init(|| Mutex::new(Vec::new()));
    let mut seen = seen.lock().unwrap_or_else(|e| e.into_inner());
    if !seen.contains(&name) {
        logging::warn(format_args!("stage=stub_export name={name}"));
        seen.push(name);
    }
}

fn write_null(slot: *mut *mut c_void) {
    if !slot.is_null() {
        // SAFETY: slot is checked non-null and callers pass a pointer-sized out slot.
        unsafe { slot.write(std::ptr::null_mut()) };
    }
}

fn write_zero_u32(slot: *mut u32) {
    if !slot.is_null() {
        // SAFETY: slot is checked non-null and callers pass a u32 out slot.
        unsafe { slot.write(0) };
    }
}

// --- chad.dll --------------------------------------------------------------

static CHAD_CONNECT_COUNT: AtomicU64 = AtomicU64::new(0);

pub extern "system" fn XDspConnectWithMaximumStreamLimit(
    _base: *mut c_void,
    _base_length: u32,
    _ir_seconds: u32,
    _max_streams: u32,
    _max_channels: u32,
    out: *mut *mut c_void,
) -> HRESULT {
    note_stub("chad!XDspConnectWithMaximumStreamLimit");
    let count = CHAD_CONNECT_COUNT.fetch_add(1, Ordering::Relaxed) + 1;
    if count <= 8 {
        logging::info(format_args!(
            "stage=chad_connect count={count} base={_base:p} length={_base_length} ir_seconds={_ir_seconds} max_streams={_max_streams} max_channels={_max_channels}"
        ));
    }
    write_null(out);
    S_OK
}

pub extern "system" fn XDspDisconnect(_dsp: *mut c_void) -> HRESULT {
    note_stub("chad!XDspDisconnect");
    S_OK
}

pub extern "system" fn XDspActivate(
    _dsp: *mut c_void,
    _desc: *const c_void,
    status: *mut *const c_void,
    stream: *mut *mut c_void,
) -> HRESULT {
    note_stub("chad!XDspActivate");
    if !status.is_null() {
        // SAFETY: status is checked non-null and callers pass a pointer-sized out slot.
        unsafe { status.write(std::ptr::null()) };
    }
    write_null(stream);
    S_OK
}

pub extern "system" fn XDspDeactivate(_stream: *mut c_void) -> HRESULT {
    note_stub("chad!XDspDeactivate");
    S_OK
}

pub extern "system" fn XDspSubmitCommand(
    _stream: *mut c_void,
    _command: *const c_void,
    ticket: *mut u32,
) -> HRESULT {
    note_stub("chad!XDspSubmitCommand");
    write_zero_u32(ticket);
    S_OK
}

macro_rules! export {
    ($f:ident) => {
        HleExport {
            name: stringify!($f),
            address: $f as *const () as usize,
        }
    };
}

pub(super) fn module() -> HleModule {
    HleModule {
        name: "stubs",
        dlls: &["chad.dll"],
        exports: vec![
            export!(XDspConnectWithMaximumStreamLimit),
            export!(XDspDisconnect),
            export!(XDspActivate),
            export!(XDspDeactivate),
            export!(XDspSubmitCommand),
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hle::lookup;
    use std::ptr::null_mut;

    #[test]
    fn registry_exports_expected_stub_names() {
        for (dll, name) in [
            ("chad.dll", "XDspActivate"),
            ("chad.dll", "XDspSubmitCommand"),
            ("acphal.dll", "AcpHalCreate"),
            ("acphal.dll", "ApuMapApuAddress"),
            ("acphal.dll", "ApuIsVirtualAddressValid"),
            ("xcrdapi.dll", "DStorageGetFactory"),
            ("gameinput.dll", "#1"),
        ] {
            assert!(lookup(dll, name).is_some(), "missing {dll}!{name}");
        }
    }

    #[test]
    fn stub_calls_write_safe_null_defaults() {
        let _guard = crate::hle::test_support::lock_globals();
        let mut stream = std::ptr::dangling_mut::<c_void>();
        let mut status = std::ptr::dangling::<c_void>();
        assert_eq!(
            XDspActivate(null_mut(), std::ptr::null(), &mut status, &mut stream),
            S_OK
        );
        assert!(stream.is_null());
        assert!(status.is_null());
        let mut ticket = 5u32;
        assert_eq!(
            XDspSubmitCommand(null_mut(), std::ptr::null(), &mut ticket),
            S_OK
        );
        assert_eq!(ticket, 0);
        assert_eq!(XDspDisconnect(null_mut()), S_OK);
        assert_eq!(XDspDeactivate(null_mut()), S_OK);
        assert_eq!(
            XDspConnectWithMaximumStreamLimit(null_mut(), 0, 0, 0, 0, &mut stream),
            S_OK
        );
    }
}
