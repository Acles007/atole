//! `d3d12_xs.dll`: virtual memory setup, real host device creation, and root
//! signature serialization / deserialization pass-through.
//!
//! `D3D12XboxCreateDevice` now returns the real Hito 3 host `ID3D12Device`
//! (owned by `crate::d3d12_host`), and the root-signature serialization
//! exports forward to `System32\d3d12.dll` via [`RealD3D12`]. Boundaries are
//! recorded only once per API or on failure to avoid spamming boot logs.

#![allow(non_snake_case)]
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::ffi::c_void;
use std::mem::size_of;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, Ordering};

use windows_sys::core::{GUID, HRESULT};
use windows_sys::Win32::Foundation::{E_FAIL, E_INVALIDARG, E_NOTIMPL, S_OK};
use windows_sys::Win32::System::SystemInformation::{GetSystemInfo, SYSTEM_INFO};

use super::events;
use super::{HleExport, HleModule};
use crate::logging;

/// A 16-byte COM GUID.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Iid {
    pub data1: u32,
    pub data2: u16,
    pub data3: u16,
    pub data4: [u8; 8],
}

/// `IID_ID3D12Device`, exported as a data import the title reads.
pub static IID: Iid = Iid {
    data1: 0x1898_19f1,
    data2: 0x1db6,
    data3: 0x4b57,
    data4: [0xbe, 0x54, 0x18, 0x21, 0x33, 0x9b, 0x85, 0xf7],
};

/// What `D3D12ConfigureVirtualMemoryX` takes and fills in.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VirtualMemory {
    pub flags: u32,
    pub page_table_pages: u32,
    pub preserved_bytes: u32,
    pub lowest: u64,
    pub highest: u64,
}

const _: () = assert!(size_of::<Iid>() == 16);
const _: () = assert!(size_of::<VirtualMemory>() == 0x20);

/// Console-only root-signature flag bits (`refs/vodka` `larp-gpu::root`).
const CONSOLE_ROOT_SIG_FLAGS: u32 = 0xff00_0000;

#[repr(C)]
#[derive(Clone, Copy)]
struct RootSigDesc {
    parameter_count: u32,
    parameters: *const c_void,
    sampler_count: u32,
    samplers: *const c_void,
    flags: u32,
}

/// Every version's description starts with the fields of [`RootSigDesc`].
#[repr(C)]
#[derive(Clone, Copy)]
struct VersionedRootSigDesc {
    version: u32,
    desc: RootSigDesc,
}

fn without_console_root_flags(desc: RootSigDesc) -> RootSigDesc {
    if desc.flags & CONSOLE_ROOT_SIG_FLAGS == 0 {
        return desc;
    }
    static LOGGED: AtomicBool = AtomicBool::new(false);
    if !LOGGED.swap(true, Ordering::Relaxed) {
        logging::debug(format_args!(
            "stage=root_sig_console_flags_dropped flags=0x{:08x}",
            desc.flags
        ));
    }
    RootSigDesc {
        flags: desc.flags & !CONSOLE_ROOT_SIG_FLAGS,
        ..desc
    }
}

static OTHER_IID_LOGGED: AtomicBool = AtomicBool::new(false);
static SERIALIZE_RS_BOUNDARY: AtomicBool = AtomicBool::new(false);
static SERIALIZE_RSV_BOUNDARY: AtomicBool = AtomicBool::new(false);
static DESERIALIZER_BOUNDARY: AtomicBool = AtomicBool::new(false);
static SERIALIZE_RS_FAILURE: AtomicBool = AtomicBool::new(false);
static SERIALIZE_RSV_FAILURE: AtomicBool = AtomicBool::new(false);
static DESERIALIZER_FAILURE: AtomicBool = AtomicBool::new(false);

fn clear_out(slot: *mut *mut c_void) {
    if !slot.is_null() {
        // SAFETY: slot is checked non-null and callers pass a pointer-sized out slot.
        unsafe { slot.write(null_mut()) };
    }
}

fn note_boundary_once(flag: &AtomicBool, name: &str) {
    if !flag.swap(true, Ordering::Relaxed) {
        events::note_boundary(name);
    }
}

fn log_failure_once(flag: &AtomicBool, api: &str, hr: HRESULT) {
    if !flag.swap(true, Ordering::Relaxed) {
        logging::warn(format_args!(
            "stage=root_sig_serialize_failed api={api} hr=0x{:08x}",
            hr as u32
        ));
    }
}

/// Fills the graphics-address range with all of user space, since GPU
/// addresses are CPU addresses here.
pub extern "system" fn D3D12ConfigureVirtualMemoryX(config: *mut VirtualMemory) -> HRESULT {
    if config.is_null() {
        return E_INVALIDARG;
    }
    let mut info = SYSTEM_INFO::default();
    // SAFETY: `info` is a correctly sized SYSTEM_INFO owned by this stack frame.
    unsafe { GetSystemInfo(&mut info) };
    let lowest = info.lpMinimumApplicationAddress as usize as u64;
    let highest = info.lpMaximumApplicationAddress as usize as u64;
    // SAFETY: `config` is checked non-null and the title provides room for VirtualMemory.
    unsafe {
        let config = &mut *config;
        config.lowest = lowest;
        config.highest = highest;
    }
    events::note_boundary("D3D12ConfigureVirtualMemoryX");
    S_OK
}

/// Creates (or returns another reference to) the real host `ID3D12Device`.
///
/// `ATOLE_BOOT_STOP_BOUNDARY` remains an explicit opt-in override: when the
/// caller set it before launching, stop cleanly at this boundary as in Hito 2.
pub extern "system" fn D3D12XboxCreateDevice(
    _adapter: *const c_void,
    _parameters: *const u32,
    iid: *const Iid,
    out: *mut *mut c_void,
) -> HRESULT {
    if out.is_null() {
        return E_INVALIDARG;
    }
    clear_out(out);
    if std::env::var_os("ATOLE_BOOT_STOP_BOUNDARY").is_some() {
        events::note_boundary("D3D12XboxCreateDevice");
        logging::info(format_args!(
            "stage=boundary_stop name=D3D12XboxCreateDevice"
        ));
        logging::flush();
        std::process::exit(0);
    }
    if let Some(requested) = unsafe { iid.as_ref() } {
        if *requested != IID && !OTHER_IID_LOGGED.swap(true, Ordering::Relaxed) {
            logging::info(format_args!(
                "stage=device_iid_other data1=0x{:08x} data2=0x{:04x} data3=0x{:04x}",
                requested.data1, requested.data2, requested.data3
            ));
        }
        // refs/vodka device.rs: creating the device as ID3D12Device11 selects
        // the "newer" console layouts (lists/queues shift slots >=59 / >=14).
        let device11 = mh_d3d12_raw::guids::IID_ID3D12_DEVICE11;
        let requested_guid = GUID {
            data1: requested.data1,
            data2: requested.data2,
            data3: requested.data3,
            data4: requested.data4,
        };
        let newer = requested_guid.data1 == device11.data1
            && requested_guid.data2 == device11.data2
            && requested_guid.data3 == device11.data3
            && requested_guid.data4 == device11.data4;
        crate::console_list::set_newer_layout(newer);
        logging::info(format_args!(
            "stage=console_layout newer={newer} requested_iid_device11={newer}"
        ));
    }
    match crate::d3d12_host::device_with_summary() {
        Ok((ptr, summary)) => {
            // SAFETY: `out` is checked non-null and points to a writable out slot.
            unsafe { out.write(ptr) };
            logging::info(format_args!("stage=host_device_created {summary}"));
            S_OK
        }
        Err(_) => {
            logging::error(format_args!("stage=device_create_failed"));
            E_FAIL
        }
    }
}

/// Forwards `D3D12SerializeRootSignature` to the real `d3d12.dll`.
pub extern "system" fn D3D12SerializeRootSignature(
    desc: *const c_void,
    version: u32,
    blob: *mut *mut c_void,
    error: *mut *mut c_void,
) -> HRESULT {
    clear_out(blob);
    clear_out(error);
    if desc.is_null() || blob.is_null() {
        return E_INVALIDARG;
    }
    note_boundary_once(&SERIALIZE_RS_BOUNDARY, "D3D12SerializeRootSignature");
    let d3d12 = match crate::d3d12_host::real_d3d12() {
        Ok(d3d12) => d3d12,
        Err(_) => return E_NOTIMPL,
    };
    let Some(serialize) = d3d12.serialize_root_signature else {
        return E_NOTIMPL;
    };
    // SAFETY: `desc` is caller-owned; `blob`/`error` are writable out slots
    // passed through to the real d3d12 export. Console-only flag bits are
    // stripped first (refs/vodka `larp-gpu::root`).
    let sanitized = unsafe { desc.cast::<RootSigDesc>().as_ref() }
        .map(|&d| without_console_root_flags(d));
    let desc_ptr = sanitized
        .as_ref()
        .map_or(desc, |d| std::ptr::from_ref(d).cast::<c_void>());
    let hr = unsafe {
        serialize(
            desc_ptr,
            version,
            blob.cast::<*mut mh_d3d12_raw::vtables::ID3DBlob>(),
            error.cast::<*mut mh_d3d12_raw::vtables::ID3DBlob>(),
        )
    };
    if hr < 0 {
        log_failure_once(&SERIALIZE_RS_FAILURE, "D3D12SerializeRootSignature", hr);
    }
    hr
}

/// Forwards `D3D12SerializeVersionedRootSignature` to the real `d3d12.dll`.
pub extern "system" fn D3D12SerializeVersionedRootSignature(
    desc: *const c_void,
    blob: *mut *mut c_void,
    error: *mut *mut c_void,
) -> HRESULT {
    clear_out(blob);
    clear_out(error);
    if desc.is_null() || blob.is_null() {
        return E_INVALIDARG;
    }
    note_boundary_once(
        &SERIALIZE_RSV_BOUNDARY,
        "D3D12SerializeVersionedRootSignature",
    );
    let d3d12 = match crate::d3d12_host::real_d3d12() {
        Ok(d3d12) => d3d12,
        Err(_) => return E_NOTIMPL,
    };
    let Some(serialize) = d3d12.serialize_versioned_root_signature else {
        return E_NOTIMPL;
    };
    // SAFETY: pointers are validated and forwarded to the real export, with
    // console-only root-signature flag bits dropped like refs/vodka.
    let sanitized = unsafe { desc.cast::<VersionedRootSigDesc>().as_ref() }.map(|&d| {
        VersionedRootSigDesc {
            version: d.version,
            desc: without_console_root_flags(d.desc),
        }
    });
    let desc_ptr = sanitized
        .as_ref()
        .map_or(desc, |d| std::ptr::from_ref(d).cast::<c_void>());
    let hr = unsafe {
        serialize(
            desc_ptr,
            blob.cast::<*mut mh_d3d12_raw::vtables::ID3DBlob>(),
            error.cast::<*mut mh_d3d12_raw::vtables::ID3DBlob>(),
        )
    };
    if hr < 0 {
        log_failure_once(
            &SERIALIZE_RSV_FAILURE,
            "D3D12SerializeVersionedRootSignature",
            hr,
        );
    }
    hr
}

/// Forwards `D3D12CreateRootSignatureDeserializer` to the real versioned
/// deserializer export (same ABI).
pub extern "system" fn D3D12CreateRootSignatureDeserializer(
    blob: *const u8,
    size: usize,
    iid: *const Iid,
    out: *mut *mut c_void,
) -> HRESULT {
    if out.is_null() {
        return E_INVALIDARG;
    }
    clear_out(out);
    if blob.is_null() || size == 0 || iid.is_null() {
        return E_INVALIDARG;
    }
    note_boundary_once(
        &DESERIALIZER_BOUNDARY,
        "D3D12CreateRootSignatureDeserializer",
    );
    let d3d12 = match crate::d3d12_host::real_d3d12() {
        Ok(d3d12) => d3d12,
        Err(_) => return E_NOTIMPL,
    };
    let Some(create) = d3d12.create_versioned_rs_deserializer else {
        return E_NOTIMPL;
    };
    // SAFETY: `blob` covers `size` bytes, `iid` is a valid GUID pointer, and
    // `out` is writable.
    let hr = unsafe {
        create(
            blob.cast::<c_void>(),
            size,
            iid.cast::<GUID>(),
            out,
        )
    };
    if hr < 0 {
        log_failure_once(
            &DESERIALIZER_FAILURE,
            "D3D12CreateRootSignatureDeserializer",
            hr,
        );
    }
    hr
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
        name: "d3d12x",
        dlls: &["d3d12_xs.dll"],
        exports: vec![
            export!(D3D12ConfigureVirtualMemoryX),
            export!(D3D12XboxCreateDevice),
            export!(D3D12SerializeRootSignature),
            export!(D3D12SerializeVersionedRootSignature),
            export!(D3D12CreateRootSignatureDeserializer),
            HleExport {
                name: "IID_ID3D12Device",
                address: (&raw const IID) as usize,
            },
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hle::lookup;
    use crate::hle::test_support::lock_globals;

    fn release_com(ptr: *mut c_void) {
        if ptr.is_null() {
            return;
        }
        // SAFETY: `ptr` is a live COM interface; slot 2 is Release.
        unsafe {
            let vtbl = *(ptr as *const *const usize);
            let release: unsafe extern "system" fn(*mut c_void) -> u32 =
                std::mem::transmute(*vtbl.add(2));
            release(ptr);
        }
    }

    #[test]
    fn iid_layout_and_data_export() {
        assert_eq!(size_of::<Iid>(), 16);
        assert_eq!(IID.data1, 0x1898_19f1);
        assert_eq!(IID.data4, [0xbe, 0x54, 0x18, 0x21, 0x33, 0x9b, 0x85, 0xf7]);
        assert_eq!(
            lookup("d3d12_xs.dll", "IID_ID3D12Device"),
            Some((&raw const IID) as usize)
        );
    }

    #[test]
    fn configure_virtual_memory_fills_range_and_records_boundary() {
        let _guard = lock_globals();
        assert_eq!(
            D3D12ConfigureVirtualMemoryX(std::ptr::null_mut()),
            E_INVALIDARG
        );
        let mut config = VirtualMemory::default();
        assert_eq!(D3D12ConfigureVirtualMemoryX(&mut config), S_OK);
        assert!(config.lowest > 0);
        assert!(config.highest > config.lowest);
        assert_eq!(
            events::last_boundary().as_deref(),
            Some("D3D12ConfigureVirtualMemoryX")
        );
    }

    #[test]
    fn device_creation_rejects_null_out() {
        let _guard = lock_globals();
        assert_eq!(
            D3D12XboxCreateDevice(
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null_mut(),
            ),
            E_INVALIDARG
        );
    }

    #[test]
    fn device_creation_returns_host_device_or_fails_cleanly() {
        let _guard = lock_globals();
        let _mesh_test_guard = crate::TEST_MESH_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _layout_guard = crate::console_list::TEST_NEWER_LAYOUT_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for iid in [std::ptr::null(), &raw const IID] {
            let mut out = 0x1234usize as *mut c_void;
            let hr = D3D12XboxCreateDevice(
                std::ptr::null(),
                std::ptr::null(),
                iid,
                &mut out,
            );
            if hr == S_OK {
                assert!(!out.is_null());
                release_com(out);
            } else {
                assert_eq!(hr, E_FAIL);
                assert!(out.is_null());
            }
        }
        // Another IID is accepted and logged but still returns the device.
        let other = Iid {
            data1: 0x30ba_a41e,
            data2: 0xb15b,
            data3: 0x475c,
            data4: [0xa0, 0xbb, 0x1a, 0xf5, 0xc5, 0xb6, 0x43, 0x28],
        };
        let mut out = null_mut();
        let hr = D3D12XboxCreateDevice(
            std::ptr::null(),
            std::ptr::null(),
            &raw const other,
            &mut out,
        );
        if hr == S_OK {
            assert!(!out.is_null());
            release_com(out);
        } else {
            assert_eq!(hr, E_FAIL);
        }
        // Non-Device11 test IIDs select the older console layout; restore the
        // default for the rest of the test binary.
        crate::console_list::set_newer_layout(true);
    }

    #[test]
    fn serialize_exports_validate_pointers() {
        let _guard = lock_globals();
        let mut blob = 0x1234usize as *mut c_void;
        let mut error = 0x5678usize as *mut c_void;
        assert_eq!(
            D3D12SerializeRootSignature(std::ptr::null(), 1, &mut blob, &mut error),
            E_INVALIDARG
        );
        assert!(blob.is_null());
        assert!(error.is_null());

        blob = 0x1234usize as *mut c_void;
        error = 0x5678usize as *mut c_void;
        assert_eq!(
            D3D12SerializeVersionedRootSignature(std::ptr::null(), &mut blob, &mut error),
            E_INVALIDARG
        );
        assert!(blob.is_null());
        assert!(error.is_null());

        blob = 0x1234usize as *mut c_void;
        assert_eq!(
            D3D12SerializeRootSignature(std::ptr::null(), 1, std::ptr::null_mut(), &mut blob),
            E_INVALIDARG
        );
        assert!(blob.is_null());

        blob = 0x1234usize as *mut c_void;
        assert_eq!(
            D3D12CreateRootSignatureDeserializer(
                std::ptr::null(),
                0,
                std::ptr::null(),
                &mut blob
            ),
            E_INVALIDARG
        );
        assert!(blob.is_null());
    }

    #[repr(C)]
    struct EmptyRootSignatureDescV1 {
        num_parameters: u32,
        p_parameters: *const c_void,
        num_static_samplers: u32,
        p_static_samplers: *const c_void,
        flags: u32,
    }

    #[test]
    fn serialize_passthrough_returns_blob_or_not_implemented() {
        let _guard = lock_globals();
        let desc = EmptyRootSignatureDescV1 {
            num_parameters: 0,
            p_parameters: std::ptr::null(),
            num_static_samplers: 0,
            p_static_samplers: std::ptr::null(),
            flags: 0,
        };
        let mut blob = null_mut();
        let mut error = null_mut();
        let hr = D3D12SerializeRootSignature(
            (&desc as *const EmptyRootSignatureDescV1).cast::<c_void>(),
            1,
            &mut blob,
            &mut error,
        );
        if hr == S_OK {
            assert!(!blob.is_null());
            release_com(error);
            release_com(blob);
        } else {
            assert_eq!(hr, E_NOTIMPL, "unexpected serialize failure 0x{:08x}", hr as u32);
            assert!(blob.is_null());
            release_com(error);
        }

        // Empty D3D12_VERSIONED_ROOT_SIGNATURE_DESC (version 1.1 = 2,
        // zero parameters/samplers/flags).
        let mut versioned = [0u8; 48];
        versioned[0..4].copy_from_slice(&2u32.to_le_bytes());
        let mut blob = null_mut();
        let mut error = null_mut();
        let hr = D3D12SerializeVersionedRootSignature(
            versioned.as_ptr().cast::<c_void>(),
            &mut blob,
            &mut error,
        );
        if hr == S_OK {
            assert!(!blob.is_null());
            // Forward a valid blob into the versioned deserializer export.
            let mut deserializer = null_mut();
            let iid = mh_d3d12_raw::guids::IID_ID3D12_VERSIONED_ROOT_SIGNATURE_DESERIALIZER;
            let (ptr, len) = unsafe {
                let blob_ref = &*(blob as *const mh_d3d12_raw::vtables::ID3DBlob);
                let vtbl = &*blob_ref.vtbl;
                (
                    (vtbl.get_buffer_pointer)(blob.cast()),
                    (vtbl.get_buffer_size)(blob.cast()),
                )
            };
            let hr2 = D3D12CreateRootSignatureDeserializer(
                ptr.cast::<u8>(),
                len,
                (&iid as *const GUID).cast::<Iid>(),
                &mut deserializer,
            );
            if hr2 == S_OK {
                assert!(!deserializer.is_null());
                release_com(deserializer);
            } else {
                assert_eq!(hr2, E_NOTIMPL);
            }
            release_com(error);
            release_com(blob);
        } else {
            assert_eq!(
                hr,
                E_NOTIMPL,
                "unexpected versioned serialize failure 0x{:08x}",
                hr as u32
            );
            assert!(blob.is_null());
            release_com(error);
        }
    }
}
