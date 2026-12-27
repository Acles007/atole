//! `xgameruntime.dll`: runtime initialisation, `QueryApiImpl` dispatch and the
//! shared runtime-object scaffolding ported from `refs/vodka` `larp-hle`.
//!
//! Titles rarely import this DLL. A stub linked into the title loads the DLL,
//! looks up the `*ApiImpl` functions and `XErrorReport`, initialises, and then
//! asks `QueryApiImpl` for a COM-style object per API area (provider and
//! interface GUIDs). Each implemented area declares its `(provider, iid)`
//! pairs in `INTERFACES`; unknown pairs are logged once (bounded) and fail
//! with `NOT_SUPPORTED`.
#![allow(non_snake_case)]
#![allow(clippy::not_unsafe_ptr_arg_deref)]
#![allow(clippy::upper_case_acronyms)]

use std::ffi::{c_char, c_void, CStr};
use std::fmt;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use super::{
    display, speech, storage, xasync, xgame, xgamesave, xnetworking, xpackage, xstore, xsystem, xuser,
};
use super::{HleExport, HleModule};
use crate::logging;

pub type HRESULT = i32;
pub const S_OK: HRESULT = 0;
/// `HRESULT_FROM_WIN32(ERROR_NOT_SUPPORTED)`.
pub const NOT_SUPPORTED: HRESULT = 0x8007_0032_u32 as i32;

/// A 16-byte COM GUID.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Guid {
    pub data1: u32,
    pub data2: u16,
    pub data3: u16,
    pub data4: [u8; 8],
}

impl Guid {
    pub const fn new(data1: u32, data2: u16, data3: u16, data4: [u8; 8]) -> Guid {
        Guid {
            data1,
            data2,
            data3,
            data4,
        }
    }
}

impl fmt::Display for Guid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{:08x}-{:04x}-{:04x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
            self.data1,
            self.data2,
            self.data3,
            self.data4[0],
            self.data4[1],
            self.data4[2],
            self.data4[3],
            self.data4[4],
            self.data4[5],
            self.data4[6],
            self.data4[7],
        )
    }
}

/// A runtime object as title code calls it: its first word points at the
/// method table. Ours are static, so reference counting is a no-op.
#[repr(C)]
pub struct Object {
    vtable: *const *const (),
    /// Named in the log when a title calls a method we lack.
    area: &'static str,
}

// SAFETY: the table is a static array of function addresses.
unsafe impl Sync for Object {}

impl Object {
    pub const fn new<const N: usize>(area: &'static str, methods: &'static Methods<N>) -> Object {
        Object {
            vtable: methods.0.as_ptr(),
            area,
        }
    }
}

/// An object's method table, by slot (`QueryInterface`, `AddRef`,
/// `Release`, then the area's methods from offset 0x18).
pub struct Methods<const N: usize>(pub [*const (); N]);

// SAFETY: function addresses only.
unsafe impl<const N: usize> Sync for Methods<N> {}

/// A (provider, interface id) pair a title may ask for, and our object.
pub type Interface = (Guid, Guid, &'static Object);

const AREAS: &[&[Interface]] = &[
    xasync::INTERFACES,
    xuser::INTERFACES,
    xsystem::INTERFACES,
    xgame::INTERFACES,
    storage::INTERFACES,
    xnetworking::INTERFACES,
    xpackage::INTERFACES,
    display::INTERFACES,
    speech::INTERFACES,
    xgamesave::INTERFACES,
    xstore::INTERFACES,
];

/// `AddRef` and `Release`.
pub extern "system" fn add_ref(_: *const Object) -> u32 {
    1
}

/// A slot nobody has needed yet; logged with its area. Wrong for a slot
/// that returns `bool` or a value.
pub extern "system" fn missing<const SLOT: usize>(this: *const Object) -> HRESULT {
    // SAFETY: title code calls methods on objects we handed out.
    let area = unsafe { (*this).area };
    logging::warn(format_args!(
        "stage=runtime_method_missing area={area} slot={:#x}",
        SLOT * 8
    ));
    xasync::E_NOTIMPL
}

/// Writes `value` through `out` if it is non-null.
pub fn put<T>(out: *mut T, value: T) -> HRESULT {
    if out.is_null() {
        return xasync::E_INVALIDARG;
    }
    // SAFETY: checked non-null; the title passes room for a `T`.
    unsafe { out.write(value) };
    S_OK
}

/// Copies `text` and a NUL into the title's `size`-byte buffer and reports
/// the bytes used, as the runtime's string getters do.
pub fn put_string(text: &str, size: usize, buffer: *mut u8, used: *mut usize) -> HRESULT {
    let len = text.len() + 1;
    if buffer.is_null() || size < len {
        return xasync::E_NOT_SUFFICIENT_BUFFER;
    }
    // SAFETY: the buffer holds `size` bytes, checked above.
    unsafe {
        buffer.copy_from_nonoverlapping(text.as_ptr(), text.len());
        buffer.add(text.len()).write(0);
    }
    if !used.is_null() {
        // SAFETY: checked non-null.
        unsafe { used.write(len) };
    }
    S_OK
}

/// The title's NUL-terminated string, if any.
pub fn text(s: *const c_char) -> Option<String> {
    // SAFETY: the title passes a NUL-terminated string or null.
    (!s.is_null()).then(|| unsafe { CStr::from_ptr(s) }.to_string_lossy().into_owned())
}

/// A new registration token for callbacks we never call (events nobody
/// raises offline).
pub fn token() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

pub extern "system" fn XGameRuntimeInitialize() -> HRESULT {
    static LOGGED: AtomicBool = AtomicBool::new(false);
    if !LOGGED.swap(true, Ordering::Relaxed) {
        logging::debug(format_args!("stage=xgameruntime_initialize"));
    }
    S_OK
}

pub extern "system" fn XGameRuntimeUninitialize() {}

/// The arguments identify the title's build of the stub; not checked.
pub extern "system" fn InitializeApiImpl(_version: u64, _build: u64) -> HRESULT {
    S_OK
}

pub extern "system" fn InitializeApiImplEx(_version: u64, _build: u64, _flags: u64) -> HRESULT {
    S_OK
}

pub extern "system" fn InitializeApiImplEx2(
    _version: u64,
    _build: u64,
    _flags: u64,
    _options: *const c_void,
) -> HRESULT {
    S_OK
}

pub extern "system" fn UninitializeApiImpl() {}

fn log_query_once(provider: &Guid, iid: &Guid) {
    static QUERIED: OnceLock<Mutex<Vec<(Guid, Guid)>>> = OnceLock::new();
    let queried = QUERIED.get_or_init(|| Mutex::new(Vec::new()));
    let should_log = {
        let mut list = queried.lock().unwrap_or_else(|e| e.into_inner());
        if list.len() >= 64 || list.contains(&(*provider, *iid)) {
            false
        } else {
            list.push((*provider, *iid));
            true
        }
    };
    if should_log {
        logging::warn(format_args!(
            "stage=xgameruntime_query provider={provider} iid={iid} implemented=false"
        ));
    }
}

/// The object for an implemented (provider, interface id); others fail,
/// each pair logged once.
pub extern "system" fn QueryApiImpl(
    provider: *const Guid,
    iid: *const Guid,
    out: *mut *mut c_void,
) -> HRESULT {
    if !out.is_null() {
        // SAFETY: `out` is checked non-null; callers pass a pointer-sized out slot when not null.
        unsafe { out.write(null_mut()) };
    }
    if provider.is_null() || iid.is_null() || out.is_null() {
        return NOT_SUPPORTED;
    }
    // SAFETY: `provider` is checked non-null and the title passes a readable GUID pointer.
    let provider_ref = unsafe { &*provider };
    // SAFETY: `iid` is checked non-null and the title passes a readable GUID pointer.
    let iid_ref = unsafe { &*iid };
    let found = AREAS
        .iter()
        .flat_map(|area| area.iter())
        .find(|(p, i, _)| (*p, *i) == (*provider_ref, *iid_ref));
    if let Some(&(_, _, object)) = found {
        // SAFETY: checked non-null; the title passes room for a pointer.
        unsafe { out.write((object as *const Object).cast_mut().cast()) };
        return S_OK;
    }
    log_query_once(provider_ref, iid_ref);
    NOT_SUPPORTED
}

pub extern "system" fn XErrorReport(hr: HRESULT, message: *const c_char) {
    let text = if message.is_null() {
        String::new()
    } else {
        // SAFETY: `message` is checked non-null and the title passes a NUL-terminated string; `from_ptr` only reads up to the NUL.
        let raw = unsafe { CStr::from_ptr(message) };
        raw.to_string_lossy()
            .chars()
            .take(256)
            .map(|c| if c.is_control() || c == '"' { ' ' } else { c })
            .collect()
    };
    logging::warn(format_args!(
        "stage=xgameruntime_error_report hr=0x{:08x} message=\"{text}\"",
        hr as u32
    ));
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
        name: "xgameruntime",
        dlls: &["xgameruntime.dll"],
        exports: vec![
            export!(XGameRuntimeInitialize),
            export!(XGameRuntimeUninitialize),
            export!(InitializeApiImpl),
            export!(InitializeApiImplEx),
            export!(InitializeApiImplEx2),
            export!(UninitializeApiImpl),
            export!(QueryApiImpl),
            export!(XErrorReport),
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hle::lookup;

    fn query(provider: Guid, iid: Guid) -> (i32, *mut c_void) {
        let mut out = std::ptr::dangling_mut::<c_void>();
        let hr = QueryApiImpl(&provider, &iid, &mut out);
        (hr, out)
    }

    #[test]
    fn exports_resolve_and_initialize_succeeds() {
        for name in [
            "XGameRuntimeInitialize",
            "XGameRuntimeUninitialize",
            "InitializeApiImpl",
            "InitializeApiImplEx",
            "InitializeApiImplEx2",
            "UninitializeApiImpl",
            "QueryApiImpl",
            "XErrorReport",
        ] {
            assert!(lookup("xgameruntime.dll", name).is_some(), "missing {name}");
        }
        assert_eq!(XGameRuntimeInitialize(), S_OK);
        assert_eq!(InitializeApiImpl(0, 0), S_OK);
        assert_eq!(InitializeApiImplEx(0, 0, 0), S_OK);
        assert_eq!(InitializeApiImplEx2(0, 0, 0, std::ptr::null()), S_OK);
        UninitializeApiImpl();
        XGameRuntimeUninitialize();
    }

    #[test]
    fn query_api_impl_null_and_unknown_return_not_supported() {
        let mut out = std::ptr::dangling_mut::<c_void>();
        assert_eq!(
            QueryApiImpl(std::ptr::null(), std::ptr::null(), &mut out),
            NOT_SUPPORTED
        );
        assert!(out.is_null());
        assert_eq!(
            QueryApiImpl(std::ptr::null(), std::ptr::null(), null_mut()),
            NOT_SUPPORTED
        );

        let provider = Guid {
            data1: 0x1111_2222,
            data2: 0x3333,
            data3: 0x4444,
            data4: [1, 2, 3, 4, 5, 6, 7, 8],
        };
        let iid = Guid {
            data1: 0x5555_6666,
            data2: 0x7777,
            data3: 0x8888,
            data4: [9, 10, 11, 12, 13, 14, 15, 16],
        };
        let mut out = std::ptr::dangling_mut::<c_void>();
        assert_eq!(QueryApiImpl(&provider, &iid, &mut out), NOT_SUPPORTED);
        assert!(out.is_null());
        // Repeating the same pair is safe and stays bounded/deduplicated.
        let mut again = std::ptr::dangling_mut::<c_void>();
        assert_eq!(QueryApiImpl(&provider, &iid, &mut again), NOT_SUPPORTED);
        assert!(again.is_null());
    }

    #[test]
    fn known_provider_pairs_resolve_to_objects() {
        use crate::hle::{xasync, xgame, xnetworking, xsystem, xuser};

        let cases: &[(Guid, Guid, &'static Object)] = &[
            // xasync
            (xasync::PROVIDER, xasync::PROVIDER, &xasync::OBJECT),
            // xnetworking
            (
                xnetworking::PROVIDER,
                xnetworking::PROVIDER,
                &xnetworking::OBJECT,
            ),
            (
                xnetworking::PROVIDER,
                xnetworking::IID_2026,
                &xnetworking::OBJECT,
            ),
            // xuser
            (xuser::PROVIDER, xuser::IID, &xuser::OBJECT),
            (xuser::PROVIDER, xuser::PROVIDER, &xuser::OBJECT),
            (xuser::PROVIDER, xuser::GAMERTAG_IID, &xuser::GAMERTAG_OBJECT),
            (
                xuser::DEVICE_PROVIDER,
                xuser::DEVICE_IID,
                &xuser::DEVICE_OBJECT,
            ),
            // xgame
            (xgame::TITLE_PROVIDER, xgame::TITLE_IID, &xgame::TITLE_OBJECT),
            (xgame::FEATURES, xgame::FEATURES, &xgame::FEATURES_OBJECT),
            (xgame::INVITES, xgame::INVITES, &xgame::INVITES_OBJECT),
            (xgame::EVENTS, xgame::EVENTS, &xgame::EVENTS_OBJECT),
            // xsystem
            (xsystem::PROVIDER, xsystem::IID, &xsystem::OBJECT),
            (xsystem::PROVIDER, xsystem::IID_2026, &xsystem::OBJECT),
            (
                xsystem::ANALYTICS,
                xsystem::ANALYTICS,
                &xsystem::ANALYTICS_OBJECT,
            ),
            // xpackage
            (xpackage::PROVIDER, xpackage::IID_2026, &xpackage::OBJECT),
            // storage
            (storage::PROVIDER, storage::IID, &storage::OBJECT),
            (storage::PROVIDER, storage::IID_2026, &storage::OBJECT),
            // display
            (display::HDR_PROVIDER, display::HDR_IID, &display::HDR_OBJECT),
            (display::SHELL, display::SHELL, &display::SHELL_OBJECT),
            (
                display::CAPTURE_PROVIDER,
                display::CAPTURE_IID_2026,
                &display::CAPTURE_OBJECT,
            ),
        ];
        for (provider, iid, object) in cases {
            let (hr, out) = query(*provider, *iid);
            assert_eq!(hr, S_OK, "pair {provider}/{iid} should resolve");
            assert_eq!(
                out,
                (*object as *const Object).cast_mut().cast::<c_void>(),
                "pair {provider}/{iid} returned the wrong object"
            );
        }

        // Title probe's literal GUIDs must match the ports' constants too.
        let xnet_provider = Guid::new(
            0x37e5_6907,
            0x2f10,
            0x41e8,
            [0xb7, 0x2f, 0x36, 0xed, 0xb1, 0x85, 0x33, 0x1a],
        );
        let xnet_iid_2026 = Guid::new(
            0xbf23_46b2,
            0x39af,
            0x4658,
            [0xb5, 0xea, 0x44, 0x71, 0x3c, 0x7e, 0x83, 0xb3],
        );
        let xsys_provider = Guid::new(
            0xe349_bd1a,
            0xfc20,
            0x4e40,
            [0xb9, 0x9c, 0x41, 0x78, 0xcc, 0x6b, 0x40, 0x9f],
        );
        let xsys_iid_2026 = Guid::new(
            0x1861_cf2e,
            0xe18b,
            0x4834,
            [0xa9, 0xf5, 0xb4, 0xa4, 0xe6, 0xef, 0xb4, 0xcf],
        );
        assert_eq!(query(xnet_provider, xnet_iid_2026).0, S_OK);
        assert_eq!(query(xsys_provider, xsys_iid_2026).0, S_OK);
    }

    #[test]
    fn boot_probe_package_storage_display_pairs_resolve() {
        let cases = [
            (
                Guid::new(
                    0xaf40_6016,
                    0xe850,
                    0x4aa8,
                    [0xa8, 0x8d, 0x2f, 0x3d, 0xcb, 0x9d, 0xac, 0x7e],
                ),
                Guid::new(
                    0x0b9d_556e,
                    0xab70,
                    0x43f4,
                    [0xba, 0xa0, 0x99, 0x99, 0xac, 0x4c, 0xb0, 0x40],
                ),
            ),
            (
                Guid::new(
                    0xf4fa_f4d4,
                    0x2d04,
                    0x4fce,
                    [0xb3, 0xe0, 0x47, 0x4a, 0x71, 0x3a, 0x3e, 0x84],
                ),
                Guid::new(
                    0x41a4_e10c,
                    0x5a7e,
                    0x41d9,
                    [0x8c, 0x37, 0x37, 0xbd, 0xe6, 0x2a, 0x07, 0xd6],
                ),
            ),
            (
                Guid::new(
                    0x03f0_fe74,
                    0xfdd9,
                    0x4e5c,
                    [0xb6, 0x30, 0xf9, 0x33, 0x9c, 0x47, 0xac, 0xc5],
                ),
                Guid::new(
                    0x35f0_7670,
                    0x706e,
                    0x4bfb,
                    [0x94, 0x76, 0x09, 0x07, 0x98, 0xc5, 0xeb, 0xf3],
                ),
            ),
        ];
        for (provider, iid) in cases {
            let (hr, out) = query(provider, iid);
            assert_eq!(hr, S_OK, "pair {provider}/{iid} should resolve");
            assert!(!out.is_null());
        }
    }

    #[test]
    fn error_report_tolerates_null_and_text() {
        XErrorReport(0x8007_0032_u32 as i32, std::ptr::null());
        XErrorReport(0, c"title error message".as_ptr());
    }
}
