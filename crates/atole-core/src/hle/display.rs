//! The display and what the system shell does for a title: HDR mode, screen
//! timeout deferrals, launching URIs, screenshots.
//!
//! Hito 2 simplification: HDR reports disabled (SDR presentation), screen
//! timeout deferrals are accepted as no-ops (no OS power request), and
//! screenshots fail cleanly until the capture pipeline is wired in.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::ffi::{c_char, c_void};

use super::xgameruntime::{
    Guid, HRESULT, Interface, Methods, NOT_SUPPORTED, Object, add_ref, missing, put, text,
};
use crate::logging;

/// HDR mode; asked for with this interface id since 2020.
pub const HDR_PROVIDER: Guid = Guid::new(
    0x03f0_fe74,
    0xfdd9,
    0x4e5c,
    [0xb6, 0x30, 0xf9, 0x33, 0x9c, 0x47, 0xac, 0xc5],
);
pub const HDR_IID: Guid = Guid::new(
    0x35f0_7670,
    0x706e,
    0x4bfb,
    [0x94, 0x76, 0x09, 0x07, 0x98, 0xc5, 0xeb, 0xf3],
);
/// Launching URIs and screen timeout deferrals; the interface id is the
/// provider's.
pub const SHELL: Guid = Guid::new(
    0x1b33_9674,
    0x328d,
    0x4283,
    [0xa2, 0x00, 0x31, 0x71, 0xf1, 0x8d, 0x36, 0x39],
);
/// Screenshots and clips.
pub const CAPTURE_PROVIDER: Guid = Guid::new(
    0xa4f1_aee2,
    0x4bf1,
    0x4485,
    [0xb0, 0x08, 0xa7, 0xc2, 0x6d, 0x52, 0xac, 0x27],
);
/// As the title (2026) asks for it; it calls 0x28 (take a
/// screenshot) with the public API's arguments.
pub const CAPTURE_IID_2026: Guid = Guid::new(
    0x22e6_72d7,
    0xb4e3,
    0x406c,
    [0xbd, 0x50, 0x8f, 0x0d, 0x25, 0x23, 0x6f, 0x9e],
);

pub static HDR_OBJECT: Object = Object::new("hdr", &HDR_VTABLE);
pub static SHELL_OBJECT: Object = Object::new("shell", &SHELL_VTABLE);
pub static CAPTURE_OBJECT: Object = Object::new("capture", &CAPTURE_VTABLE);

pub const INTERFACES: &[Interface] = &[
    (HDR_PROVIDER, HDR_IID, &HDR_OBJECT),
    (SHELL, SHELL, &SHELL_OBJECT),
    (CAPTURE_PROVIDER, CAPTURE_IID_2026, &CAPTURE_OBJECT),
];

type This = *const Object;

/// 2: disabled (SDR presentation). HDR output is not enabled until the host
/// GPU/display path is wired in Hito 3.
extern "system" fn try_enable_hdr(_: This, preference: u32, _info: *mut c_void) -> u32 {
    logging::debug(format_args!(
        "stage=display_hdr preference={preference} mode=disabled reason=sdr_default"
    ));
    2
}

/// Nothing launches URIs for the title: no store, browser or console app
/// exists here, and the console's are online services.
extern "system" fn launch_uri(_: This, _user: *const c_void, uri: *const c_char) -> HRESULT {
    logging::debug(format_args!(
        "stage=display_uri_not_launched uri=\"{}\"",
        text(uri).unwrap_or_default()
    ));
    NOT_SUPPORTED
}

/// Simulated deferral handle: the OS power request is not wired in Hito 2.
static DEFERRAL: u8 = 0;

extern "system" fn acquire_deferral(_: This, out: *mut *mut c_void) -> HRESULT {
    if out.is_null() {
        return super::xasync::E_INVALIDARG;
    }
    logging::debug(format_args!(
        "stage=display_deferral_acquired simulated=true"
    ));
    put(out, (&raw const DEFERRAL).cast_mut().cast())
}

extern "system" fn close_deferral(_: This, handle: *mut c_void) {
    if !handle.is_null() {
        logging::debug(format_args!("stage=display_deferral_released simulated=true"));
    }
}

/// XAppCaptureTakeScreenshotResult from XAppCapture.h.
#[repr(C)]
struct XAppCaptureTakeScreenshotResult {
    local_id: [u8; 250],
    available_formats: u16,
}

const _: () = assert!(size_of::<XAppCaptureTakeScreenshotResult>() == 252);
const _: () = assert!(align_of::<XAppCaptureTakeScreenshotResult>() == 2);
const _: () = assert!(std::mem::offset_of!(XAppCaptureTakeScreenshotResult, local_id) == 0);
const _: () =
    assert!(std::mem::offset_of!(XAppCaptureTakeScreenshotResult, available_formats) == 250);

impl XAppCaptureTakeScreenshotResult {
    #[allow(dead_code)]
    fn sdr(id: &str) -> Option<Self> {
        const SDR: u16 = 1;
        let mut result = Self {
            local_id: [0; 250],
            available_formats: SDR,
        };
        if id.len() >= result.local_id.len() {
            return None;
        }
        result.local_id[..id.len()].copy_from_slice(id.as_bytes());
        Some(result)
    }
}

extern "system" fn take_screenshot(
    _: This,
    _user: *const c_void,
    result: *mut XAppCaptureTakeScreenshotResult,
) -> HRESULT {
    screenshot_with(result, save_screenshot)
}

type Screenshot = Result<XAppCaptureTakeScreenshotResult, Box<dyn std::error::Error>>;

fn screenshot_with(
    result: *mut XAppCaptureTakeScreenshotResult,
    save: impl FnOnce() -> Screenshot,
) -> HRESULT {
    use windows_sys::Win32::Foundation::E_FAIL;

    if result.is_null() {
        return super::xasync::E_INVALIDARG;
    }
    match save() {
        Ok(value) => put(result, value),
        Err(e) => {
            static FIRST: std::sync::Once = std::sync::Once::new();
            FIRST.call_once(|| {
                logging::warn(format_args!(
                    "stage=display_screenshot_failed error={e} (logged once)"
                ))
            });
            E_FAIL
        }
    }
}

/// Screenshot capture (PNG readback, data directory) is not wired in Hito 2.
fn save_screenshot() -> Screenshot {
    Err("screenshot capture is not wired in Hito 2".into())
}

static HDR_VTABLE: Methods<5> = Methods([
    missing::<0> as *const (),
    add_ref as *const (),
    add_ref as *const (),
    missing::<3> as *const (),
    try_enable_hdr as *const (), // 0x20
]);

static SHELL_VTABLE: Methods<6> = Methods([
    missing::<0> as *const (),
    add_ref as *const (),
    add_ref as *const (),
    launch_uri as *const (),       // 0x18
    acquire_deferral as *const (), // 0x20
    close_deferral as *const (),   // 0x28
]);

static CAPTURE_VTABLE: Methods<6> = Methods([
    missing::<0> as *const (),
    add_ref as *const (),
    add_ref as *const (),
    missing::<3> as *const (),    // 0x18 diagnostic screenshot
    missing::<4> as *const (),    // 0x20 diagnostic clip
    take_screenshot as *const (), // 0x28
]);

#[cfg(test)]
mod tests {
    use super::*;
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::Foundation::E_FAIL;

    #[test]
    fn display_object_calls_are_safe() {
        assert_eq!(try_enable_hdr(null(), 0, null_mut()), 2);
        assert_eq!(launch_uri(null(), null(), null()), NOT_SUPPORTED);

        let mut deferral = null_mut();
        assert_eq!(acquire_deferral(null(), &mut deferral), 0);
        assert!(!deferral.is_null());
        close_deferral(null(), deferral);
        close_deferral(null(), null_mut());
        assert_eq!(
            acquire_deferral(null(), null_mut()),
            super::super::xasync::E_INVALIDARG
        );

        let mut shot = XAppCaptureTakeScreenshotResult::sdr("id").unwrap();
        assert_eq!(take_screenshot(null(), null(), null_mut()), super::super::xasync::E_INVALIDARG);
        assert_eq!(take_screenshot(null(), null(), &mut shot), E_FAIL);
    }

    #[test]
    fn screenshot_layout_and_sdr_id_are_exact() {
        type Output = XAppCaptureTakeScreenshotResult;
        assert_eq!((size_of::<Output>(), align_of::<Output>()), (252, 2));
        assert_eq!(std::mem::offset_of!(Output, local_id), 0);
        assert_eq!(std::mem::offset_of!(Output, available_formats), 250);
        assert_eq!(CAPTURE_VTABLE.0[5], take_screenshot as *const ());
        let max = Output::sdr(&"a".repeat(249)).unwrap();
        assert_eq!(&max.local_id[..249], &[b'a'; 249]);
        assert_eq!(max.local_id[249], 0);
        assert_eq!(max.available_formats, 1);
        assert!(Output::sdr(&"a".repeat(250)).is_none());
    }
}
