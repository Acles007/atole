//! Minimal fake exports for console DLLs observed in a Series title exe.
//!
//! These keep import binding working until the real modules land. Signatures
//! match the upstream console APIs; calls log once and return zero/null.

#![allow(non_snake_case)]
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::ffi::{c_char, c_void};
use std::mem::size_of;
use std::os::windows::fs::FileExt;
use std::os::windows::io::FromRawHandle;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicI32, AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use windows_sys::core::HRESULT;
use windows_sys::Win32::Foundation::{
    E_FAIL, E_INVALIDARG, E_NOINTERFACE, E_NOTIMPL, INVALID_HANDLE_VALUE, S_OK,
};

use super::xgameruntime::Guid;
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
        unsafe { slot.write(null_mut()) };
    }
}

fn write_zero_u32(slot: *mut u32) {
    if !slot.is_null() {
        // SAFETY: slot is checked non-null and callers pass a u32 out slot.
        unsafe { slot.write(0) };
    }
}

// --- xapu.dll --------------------------------------------------------------

pub extern "system" fn XApuConnect(
    _input: *const c_void,
    _output: *mut c_void,
    handle: *mut *mut c_void,
) -> HRESULT {
    note_stub("xapu!XApuConnect");
    write_null(handle);
    S_OK
}

pub extern "system" fn XApuDisconnect(_handle: *mut c_void) -> HRESULT {
    note_stub("xapu!XApuDisconnect");
    S_OK
}

pub extern "system" fn XApuEnqueueCommand(
    _handle: *mut c_void,
    _command: *const c_void,
    total: *mut u32,
) -> HRESULT {
    note_stub("xapu!XApuEnqueueCommand");
    write_zero_u32(total);
    S_OK
}

pub extern "system" fn XApuDequeueResult(_handle: *mut c_void, _out: *mut c_void) -> HRESULT {
    note_stub("xapu!XApuDequeueResult");
    S_OK
}

pub extern "system" fn XApuGetResultCount(_handle: *mut c_void, total: *mut u32) -> u32 {
    note_stub("xapu!XApuGetResultCount");
    write_zero_u32(total);
    0
}

// --- chad.dll --------------------------------------------------------------

pub extern "system" fn XDspConnectWithMaximumStreamLimit(
    _base: *mut c_void,
    _base_length: u32,
    _ir_seconds: u32,
    _max_streams: u32,
    _max_channels: u32,
    out: *mut *mut c_void,
) -> HRESULT {
    note_stub("chad!XDspConnectWithMaximumStreamLimit");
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

// --- xcrdapi.dll -----------------------------------------------------------

const FACTORY: Guid = Guid::new(
    0x6295_9d11,
    0xd45f,
    0x4884,
    [0xa0, 0xa3, 0xf7, 0x86, 0x2e, 0xa2, 0x43, 0xae],
);

#[allow(dead_code)]
#[repr(C)]
struct FactoryObject {
    vtable: &'static Table<16>,
}

#[allow(dead_code)]
#[repr(C)]
struct ComObject<T> {
    vtable: *const (),
    refs: AtomicU32,
    state: T,
}

fn new_com<T>(vtable: *const (), state: T) -> *mut c_void {
    Box::into_raw(Box::new(ComObject {
        vtable,
        refs: AtomicU32::new(1),
        state,
    })) as *mut c_void
}

unsafe extern "system" fn com_add_ref<T>(this: *mut ComObject<T>) -> u32 {
    if this.is_null() {
        return 0;
    }
    // SAFETY: `this` is a live ComObject<T> allocated by `new_com`; only its atomic reference count is touched.
    let previous = unsafe { (*this).refs.fetch_add(1, Ordering::Relaxed) };
    previous.saturating_add(1)
}

unsafe extern "system" fn com_release<T>(this: *mut ComObject<T>) -> u32 {
    if this.is_null() {
        return 0;
    }
    // SAFETY: `this` is a live ComObject<T> allocated by `new_com`; only its atomic reference count is touched.
    let previous = unsafe { (*this).refs.fetch_sub(1, Ordering::AcqRel) };
    if previous == 1 {
        // SAFETY: the last reference was just released and this pointer came from `Box::into_raw`; reconstructing the Box drops the state exactly once.
        drop(unsafe { Box::from_raw(this) });
        0
    } else {
        previous.saturating_sub(1)
    }
}

fn log_capped(counter: &AtomicU64, limit: u64) -> bool {
    counter.fetch_add(1, Ordering::Relaxed) < limit
}

fn log_unknown_factory_iid_once(iid: Option<&Guid>) {
    static LOGGED: OnceLock<()> = OnceLock::new();
    let _ = LOGGED.get_or_init(|| match iid {
        Some(iid) => logging::warn(format_args!("stage=dstorage_unknown_iid iid={iid}")),
        None => logging::warn(format_args!("stage=dstorage_unknown_iid iid=null")),
    });
}

extern "system" fn dstorage_missing(_this: *const c_void) -> HRESULT {
    E_NOTIMPL
}

// --- DStorage file object ---

struct DStorageFileState {
    file: std::fs::File,
}

static DSTORAGE_OPEN_LOGS: AtomicU64 = AtomicU64::new(0);

static DSTORAGE_FILE_VTABLE: Table<8> = Table([
    no_interface as *const (),
    com_add_ref::<DStorageFileState> as *const (),
    com_release::<DStorageFileState> as *const (),
    dstorage_missing as *const (),
    dstorage_missing as *const (),
    dstorage_missing as *const (),
    dstorage_missing as *const (),
    dstorage_missing as *const (),
]);

extern "system" fn dstorage_open_file(
    _this: *const c_void,
    path: *const u16,
    _iid: *const Guid,
    out: *mut *mut c_void,
) -> HRESULT {
    if out.is_null() {
        return E_INVALIDARG;
    }
    write_null(out);
    if path.is_null() {
        return E_INVALIDARG;
    }
    let handle = super::files::CreateFileW(
        path,
        0x8000_0000,      // GENERIC_READ
        1,                // FILE_SHARE_READ
        std::ptr::null(), // no security attributes
        3,                // OPEN_EXISTING
        0,
        null_mut(),
    );
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        let code = std::io::Error::last_os_error().raw_os_error();
        return match code {
            Some(code) => (0x8007_0000u32 | (code as u32 & 0xffff)) as i32,
            None => E_FAIL,
        };
    }
    // SAFETY: CreateFileW returned a valid owned file handle; FromRawHandle takes ownership and File closes it on drop.
    let file = unsafe { std::fs::File::from_raw_handle(handle) };
    let object = new_com(
        DSTORAGE_FILE_VTABLE.0.as_ptr() as *const (),
        DStorageFileState { file },
    );
    // SAFETY: `out` is checked non-null and callers pass a pointer-sized out slot.
    unsafe { out.write(object) };
    if log_capped(&DSTORAGE_OPEN_LOGS, 8) {
        logging::debug(format_args!("stage=dstorage_open_file"));
    }
    S_OK
}

// --- DStorage status array object ---

struct DStorageStatusState {
    entries: Box<[AtomicI32]>,
}

static DSTORAGE_STATUS_LOGS: AtomicU64 = AtomicU64::new(0);

extern "system" fn dstorage_status_is_complete(
    this: *mut ComObject<DStorageStatusState>,
    index: u32,
) -> bool {
    if this.is_null() {
        return false;
    }
    // SAFETY: `this` is a live DStorageStatusState object created by create_status_array; read-only access to its entries.
    let object = unsafe { &*this };
    object.state.entries.get(index as usize).is_some()
}

extern "system" fn dstorage_status_result(
    this: *mut ComObject<DStorageStatusState>,
    index: u32,
) -> HRESULT {
    if this.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: `this` is a live DStorageStatusState object created by create_status_array; read-only access to its entries.
    let object = unsafe { &*this };
    match object.state.entries.get(index as usize) {
        Some(entry) => entry.load(Ordering::Acquire),
        None => E_INVALIDARG,
    }
}

static DSTORAGE_STATUS_VTABLE: Table<5> = Table([
    no_interface as *const (),
    com_add_ref::<DStorageStatusState> as *const (),
    com_release::<DStorageStatusState> as *const (),
    dstorage_status_is_complete as *const (),
    dstorage_status_result as *const (),
]);

extern "system" fn dstorage_create_status_array(
    _this: *const c_void,
    capacity: u32,
    _name: *const c_char,
    _iid: *const Guid,
    out: *mut *mut c_void,
) -> HRESULT {
    if out.is_null() {
        return E_INVALIDARG;
    }
    write_null(out);
    let capacity = capacity.clamp(1, 1 << 20) as usize;
    let entries: Box<[AtomicI32]> = (0..capacity)
        .map(|_| AtomicI32::new(S_OK))
        .collect::<Vec<_>>()
        .into_boxed_slice();
    let object = new_com(
        DSTORAGE_STATUS_VTABLE.0.as_ptr() as *const (),
        DStorageStatusState { entries },
    );
    // SAFETY: `out` is checked non-null and callers pass a pointer-sized out slot.
    unsafe { out.write(object) };
    if log_capped(&DSTORAGE_STATUS_LOGS, 8) {
        logging::debug(format_args!("stage=dstorage_create_status_array"));
    }
    S_OK
}

// --- DStorage queue object and synchronous request execution ---

#[allow(dead_code)]
#[repr(C)]
#[derive(Clone, Copy)]
struct DStorageRequest {
    options: u64,
    destination: *mut c_void,
    page_offset: u64,
    destination_size: u32,
    _pad: u32,
    source: *const c_void,
    offset: u64,
    source_size: u32,
    intermediate_size: u32,
    tag: u64,
    name: *const c_char,
}

const _: () = assert!(size_of::<DStorageRequest>() == 0x48);

const DSTORAGE_OPTION_ZLIB: u64 = 1;
const DSTORAGE_UNSUPPORTED_OPTIONS: u64 = 1 | (0xf << 1) | (1 << 21) | (1 << 22);
const DSTORAGE_MAX_COPY: u32 = 256 << 20;

struct DStorageQueueState {
    last_error: AtomicI32,
}

static DSTORAGE_QUEUE_LOGS: AtomicU64 = AtomicU64::new(0);
static DSTORAGE_REQUEST_LOGS: AtomicU64 = AtomicU64::new(0);
static DSTORAGE_READ_LOGS: AtomicU64 = AtomicU64::new(0);
static DSTORAGE_SUBMIT_LOGS: AtomicU64 = AtomicU64::new(0);
static DSTORAGE_CLOSE_LOGS: AtomicU64 = AtomicU64::new(0);

fn hresult_from_io_error(err: &std::io::Error) -> i32 {
    match err.raw_os_error() {
        Some(code) => (0x8007_0000u32 | (code as u32 & 0xffff)) as i32,
        None => E_FAIL,
    }
}

extern "system" fn dstorage_enqueue_request(
    this: *mut ComObject<DStorageQueueState>,
    request: *const DStorageRequest,
) {
    if this.is_null() || request.is_null() {
        return;
    }
    // SAFETY: `this` is a live queue object created by create_queue; only its atomic last_error is touched.
    let queue = unsafe { &*this };
    // SAFETY: `request` is checked non-null and the title passes a readable DStorageRequest value.
    let req = unsafe { std::ptr::read(request) };
    if log_capped(&DSTORAGE_REQUEST_LOGS, 16) {
        logging::debug(format_args!(
            "stage=dstorage_request options=0x{:x} offset={} dst=0x{:x} dst_size={} source_size={}",
            req.options,
            req.offset,
            req.destination as usize,
            req.destination_size,
            req.source_size
        ));
    }
    if req.destination.is_null() || req.destination_size == 0 || req.source.is_null() {
        queue
            .state
            .last_error
            .store(E_INVALIDARG, Ordering::Release);
        return;
    }
    // Title asset pages: zlib-compressed read (option bit 0), source_size
    // bytes at file `offset`, inflated into destination_size bytes.
    if req.options == DSTORAGE_OPTION_ZLIB {
        if req.source_size == 0
            || req.source_size > DSTORAGE_MAX_COPY
            || req.destination_size > DSTORAGE_MAX_COPY
        {
            queue
                .state
                .last_error
                .store(E_INVALIDARG, Ordering::Release);
            return;
        }
        // SAFETY: `req.source` is the live file object returned by open_file.
        let file = unsafe { &*(req.source as *const ComObject<DStorageFileState>) };
        let compressed_len = req.source_size as usize;
        let mut compressed = vec![0u8; compressed_len];
        let mut done = 0usize;
        let read_result = loop {
            if done == compressed_len {
                break S_OK;
            }
            let Some(position) = req.offset.checked_add(done as u64) else {
                break E_FAIL;
            };
            match file.state.file.seek_read(&mut compressed[done..], position) {
                Ok(0) => break E_FAIL,
                Ok(n) => done += n,
                Err(err) => break hresult_from_io_error(&err),
            }
        };
        if read_result < 0 {
            queue.state.last_error.store(read_result, Ordering::Release);
            return;
        }
        let want = req.destination_size as usize;
        if !crate::memory::ensure_committed_writable(req.destination as usize, want) {
            if log_capped(&DSTORAGE_SUBMIT_LOGS, 8) {
                logging::warn(format_args!(
                    "stage=dstorage_destination_not_writable dst=0x{:x} size={}",
                    req.destination as usize, want
                ));
            }
            queue.state.last_error.store(E_FAIL, Ordering::Release);
            return;
        }
        // SAFETY: ensure_committed_writable verified and committed the
        // destination as writable for destination_size bytes.
        let dest = unsafe { std::slice::from_raw_parts_mut(req.destination.cast::<u8>(), want) };
        let mut inflater = zlib_rs::Inflate::new(true, 15);
        let result = match inflater.decompress(&compressed, dest, zlib_rs::InflateFlush::Finish) {
            Ok(zlib_rs::Status::StreamEnd) | Ok(zlib_rs::Status::Ok) => {
                let produced = inflater.total_out() as usize;
                if log_capped(&DSTORAGE_READ_LOGS, 16) {
                    logging::debug(format_args!(
                        "stage=dstorage_inflate offset={} compressed={} produced={} expected={}",
                        req.offset, compressed_len, produced, want
                    ));
                }
                if produced == want {
                    S_OK
                } else {
                    logging::warn(format_args!(
                        "stage=dstorage_inflate_size offset={} compressed={} produced={} expected={}",
                        req.offset, compressed_len, produced, want
                    ));
                    S_OK
                }
            }
            Ok(zlib_rs::Status::BufError) => {
                logging::warn(format_args!(
                    "stage=dstorage_inflate_failed offset={} reason=\"buf_error\"",
                    req.offset
                ));
                E_FAIL
            }
            Err(err) => {
                logging::warn(format_args!(
                    "stage=dstorage_inflate_failed offset={} reason=\"{}\"",
                    req.offset,
                    err.as_str()
                ));
                E_FAIL
            }
        };
        queue.state.last_error.store(result, Ordering::Release);
        return;
    }
    if req.options & DSTORAGE_UNSUPPORTED_OPTIONS != 0 {
        logging::warn(format_args!(
            "stage=dstorage_unsupported options=0x{:x}",
            req.options
        ));
        queue.state.last_error.store(E_NOTIMPL, Ordering::Release);
        return;
    }
    if req.options != 0 {
        queue.state.last_error.store(E_NOTIMPL, Ordering::Release);
        return;
    }
    if req.destination_size > DSTORAGE_MAX_COPY {
        queue
            .state
            .last_error
            .store(E_INVALIDARG, Ordering::Release);
        return;
    }
    // SAFETY: `req.source` is the file object returned by open_file and kept alive by the title; read-only access to its state.
    let file = unsafe { &*(req.source as *const ComObject<DStorageFileState>) };
    let want = req.destination_size as usize;
    if !crate::memory::ensure_committed_writable(req.destination as usize, want) {
        if log_capped(&DSTORAGE_SUBMIT_LOGS, 8) {
            logging::warn(format_args!(
                "stage=dstorage_destination_not_writable dst=0x{:x} size={}",
                req.destination as usize, want
            ));
        }
        queue.state.last_error.store(E_FAIL, Ordering::Release);
        return;
    }
    // SAFETY: `ensure_committed_writable` verified and committed the
    // destination as writable for destination_size bytes.
    let dest = unsafe { std::slice::from_raw_parts_mut(req.destination.cast::<u8>(), want) };
    let mut done = 0usize;
    let result = loop {
        if done == want {
            break S_OK;
        }
        let Some(position) = req.offset.checked_add(done as u64) else {
            break E_FAIL;
        };
        match file.state.file.seek_read(&mut dest[done..], position) {
            Ok(0) => break E_FAIL,
            Ok(n) => done += n,
            Err(err) => break hresult_from_io_error(&err),
        }
    };
    queue.state.last_error.store(result, Ordering::Release);
    if log_capped(&DSTORAGE_READ_LOGS, 16) {
        logging::debug(format_args!(
            "stage=dstorage_read offset={} bytes={} result=0x{:x}",
            req.offset, done, result as u32
        ));
    }
}

extern "system" fn dstorage_enqueue_status(
    this: *mut ComObject<DStorageQueueState>,
    array: *mut ComObject<DStorageStatusState>,
    index: u32,
) {
    if this.is_null() || array.is_null() {
        return;
    }
    // SAFETY: `this` is a live queue object created by create_queue.
    let queue = unsafe { &*this };
    // SAFETY: `array` is a live status array object created by create_status_array.
    let status = unsafe { &*array };
    let Some(entry) = status.state.entries.get(index as usize) else {
        return;
    };
    let result = queue.state.last_error.swap(S_OK, Ordering::AcqRel);
    entry.store(result, Ordering::Release);
}

extern "system" fn dstorage_submit(_this: *mut ComObject<DStorageQueueState>) {
    if log_capped(&DSTORAGE_SUBMIT_LOGS, 8) {
        logging::debug(format_args!("stage=dstorage_submit"));
    }
}

extern "system" fn dstorage_close(_this: *mut ComObject<DStorageQueueState>) {
    if log_capped(&DSTORAGE_CLOSE_LOGS, 8) {
        logging::debug(format_args!("stage=dstorage_close"));
    }
}

static DSTORAGE_QUEUE_VTABLE: Table<12> = Table([
    no_interface as *const (),
    com_add_ref::<DStorageQueueState> as *const (),
    com_release::<DStorageQueueState> as *const (),
    dstorage_enqueue_request as *const (),
    dstorage_enqueue_status as *const (),
    dstorage_missing as *const (),
    dstorage_submit as *const (),
    dstorage_missing as *const (),
    dstorage_close as *const (),
    dstorage_missing as *const (),
    dstorage_missing as *const (),
    dstorage_missing as *const (),
]);

extern "system" fn dstorage_create_queue(
    _this: *const c_void,
    desc: *const c_void,
    _iid: *const Guid,
    out: *mut *mut c_void,
) -> HRESULT {
    if out.is_null() {
        return E_INVALIDARG;
    }
    write_null(out);
    if desc.is_null() {
        return E_INVALIDARG;
    }
    let object = new_com(
        DSTORAGE_QUEUE_VTABLE.0.as_ptr() as *const (),
        DStorageQueueState {
            last_error: AtomicI32::new(S_OK),
        },
    );
    // SAFETY: `out` is checked non-null and callers pass a pointer-sized out slot.
    unsafe { out.write(object) };
    if log_capped(&DSTORAGE_QUEUE_LOGS, 8) {
        logging::debug(format_args!("stage=dstorage_create_queue"));
    }
    S_OK
}

extern "system" fn set_staging_buffer_size(_this: *const c_void, size: u32) -> HRESULT {
    logging::info(format_args!("stage=dstorage_staging size={size}"));
    S_OK
}

static FACTORY_VTABLE: Table<16> = Table([
    no_interface as *const (),                 // 0x00 QueryInterface
    add_ref as *const (),                      // 0x08 AddRef
    add_ref as *const (),                      // 0x10 Release
    dstorage_missing as *const (),             // 0x18
    dstorage_open_file as *const (),           // 0x20
    dstorage_create_status_array as *const (), // 0x28
    dstorage_missing as *const (),             // 0x30
    dstorage_missing as *const (),             // 0x38
    set_staging_buffer_size as *const (),      // 0x40
    dstorage_missing as *const (),             // 0x48
    dstorage_create_queue as *const (),        // 0x50
    dstorage_missing as *const (),             // 0x58
    dstorage_missing as *const (),             // 0x60
    dstorage_missing as *const (),             // 0x68
    dstorage_missing as *const (),             // 0x70
    dstorage_missing as *const (),             // 0x78
]);

static FACTORY_OBJECT: FactoryObject = FactoryObject {
    vtable: &FACTORY_VTABLE,
};

pub extern "system" fn DStorageGetFactory(iid: *const Guid, out: *mut *mut c_void) -> HRESULT {
    if iid.is_null() {
        log_unknown_factory_iid_once(None);
        return E_NOINTERFACE;
    }
    // SAFETY: `iid` is checked non-null and the title passes a readable GUID pointer.
    let iid_ref = unsafe { &*iid };
    if *iid_ref != FACTORY {
        log_unknown_factory_iid_once(Some(iid_ref));
        return E_NOINTERFACE;
    }
    if out.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: `out` is checked non-null and callers pass a pointer-sized out slot; `FACTORY_OBJECT` is a static repr(C) object that lives for the process.
    unsafe {
        out.write((&raw const FACTORY_OBJECT).cast::<c_void>().cast_mut());
    }
    S_OK
}

#[repr(transparent)]
struct Table<const N: usize>([*const (); N]);
// SAFETY: function addresses only.
unsafe impl<const N: usize> Sync for Table<N> {}

extern "system" fn no_interface(_this: *const c_void, _iid: *const c_void, out: *mut *mut c_void) -> HRESULT {
    write_null(out);
    E_NOINTERFACE
}

extern "system" fn add_ref(_this: *const c_void) -> u32 { 1 }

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
        dlls: &[
            "xg_xs.dll",
            "xapu.dll",
            "chad.dll",
            "xcrdapi.dll",
        ],
        exports: vec![
            export!(XApuConnect),
            export!(XApuDisconnect),
            export!(XApuEnqueueCommand),
            export!(XApuDequeueResult),
            export!(XApuGetResultCount),
            export!(XDspConnectWithMaximumStreamLimit),
            export!(XDspDisconnect),
            export!(XDspActivate),
            export!(XDspDeactivate),
            export!(XDspSubmitCommand),
            export!(DStorageGetFactory),
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hle::lookup;

    #[test]
    fn registry_exports_expected_stub_names() {
        for (dll, name) in [
            ("xg_xs.dll", "XGCreateTextureComputer"),
            ("xg_xs.dll", "XGSuggestSwizzleMode"),
            ("xapu.dll", "XApuConnect"),
            ("xapu.dll", "XApuGetResultCount"),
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
        let mut handle = std::ptr::dangling_mut::<c_void>();
        assert_eq!(XApuConnect(std::ptr::null(), null_mut(), &mut handle), S_OK);
        assert!(handle.is_null());
        let mut total = 9u32;
        assert_eq!(XApuGetResultCount(null_mut(), &mut total), 0);
        assert_eq!(total, 0);
        assert_eq!(
            XApuEnqueueCommand(null_mut(), std::ptr::null(), &mut total),
            S_OK
        );
        assert_eq!(XApuDisconnect(null_mut()), S_OK);
        assert_eq!(XApuDequeueResult(null_mut(), null_mut()), S_OK);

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

        let initial = std::ptr::dangling_mut::<c_void>();
        let mut out = initial;
        assert_eq!(
            DStorageGetFactory(std::ptr::null(), &mut out),
            E_NOINTERFACE
        );
        assert_eq!(out, initial);
    }

    #[test]
    fn dstorage_factory_exposes_minimal_vtable() {
        assert!(lookup("xcrdapi.dll", "DStorageGetFactory").is_some());

        let mut factory = null_mut();
        assert_eq!(DStorageGetFactory(&FACTORY, &mut factory), S_OK);
        assert!(!factory.is_null());

        let initial = std::ptr::dangling_mut::<c_void>();
        let mut out = initial;
        assert_eq!(
            DStorageGetFactory(std::ptr::null(), &mut out),
            E_NOINTERFACE
        );
        assert_eq!(out, initial);

        let wrong = Guid::new(0x1234_5678, 0x9abc, 0xdef0, [1, 2, 3, 4, 5, 6, 7, 8]);
        let mut out = initial;
        assert_eq!(DStorageGetFactory(&wrong, &mut out), E_NOINTERFACE);
        assert_eq!(out, initial);
        assert_eq!(DStorageGetFactory(&FACTORY, null_mut()), E_INVALIDARG);

        // SAFETY: DStorageGetFactory returned a non-null pointer to the static repr(C) FactoryObject whose first word is the vtable pointer.
        let first_word = unsafe { *factory.cast::<usize>() };
        assert_eq!(first_word, FACTORY_VTABLE.0.as_ptr() as usize);

        let release_addr = FACTORY_VTABLE.0[2];
        // SAFETY: slot 2 of the table is `add_ref` with signature extern "system" fn(*const c_void) -> u32, and the table stores valid function addresses.
        let release: extern "system" fn(*const c_void) -> u32 = unsafe {
            std::mem::transmute::<*const (), extern "system" fn(*const c_void) -> u32>(release_addr)
        };
        assert_eq!(release(factory), 1);

        let staging_addr = FACTORY_VTABLE.0[8];
        // SAFETY: slot 8 of the table is `set_staging_buffer_size` with signature extern "system" fn(*const c_void, u32) -> HRESULT, and the table stores valid function addresses.
        let staging: extern "system" fn(*const c_void, u32) -> HRESULT = unsafe {
            std::mem::transmute::<*const (), extern "system" fn(*const c_void, u32) -> HRESULT>(
                staging_addr,
            )
        };
        assert_eq!(staging(factory, 0x0200_0000), S_OK);

        let query_addr = FACTORY_VTABLE.0[0];
        // SAFETY: slot 0 of the table is `no_interface` with signature extern "system" fn(*const c_void, *const c_void, *mut *mut c_void) -> HRESULT, and the table stores valid function addresses.
        let query: extern "system" fn(*const c_void, *const c_void, *mut *mut c_void) -> HRESULT = unsafe {
            std::mem::transmute::<
                *const (),
                extern "system" fn(*const c_void, *const c_void, *mut *mut c_void) -> HRESULT,
            >(query_addr)
        };
        let mut out = std::ptr::dangling_mut::<c_void>();
        assert_eq!(query(factory, std::ptr::null(), &mut out), E_NOINTERFACE);
        assert!(out.is_null());
    }

    fn vtable_ptr(object: *mut c_void) -> *const () {
        // SAFETY: `object` is a live COM object allocated by our helpers whose first word is the vtable pointer.
        unsafe { *(object.cast::<*const *const ()>()) as *const () }
    }

    fn vtable_slot(object: *mut c_void, index: usize) -> *const () {
        let vtable = vtable_ptr(object).cast::<*const ()>();
        // SAFETY: `object` is a live COM object whose vtable has more than `index` slots, as asserted by the caller.
        unsafe { *vtable.add(index) }
    }

    fn slot<T: Copy>(address: *const ()) -> T {
        assert_eq!(size_of::<T>(), size_of::<*const ()>());
        // SAFETY: the caller passes the exact ABI-compatible function pointer type for the vtable slot address.
        unsafe { std::mem::transmute_copy::<*const (), T>(&address) }
    }

    #[test]
    fn dstorage_file_status_queue_roundtrip() {
        use std::os::windows::ffi::OsStrExt;

        let path = std::env::temp_dir().join(format!("atole-dstorage-{}.bin", std::process::id()));
        std::fs::write(&path, b"0123456789").expect("write temp file");
        let wide: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();

        let mut factory = null_mut();
        assert_eq!(DStorageGetFactory(&FACTORY, &mut factory), S_OK);
        assert!(!factory.is_null());
        assert_eq!(vtable_ptr(factory), FACTORY_VTABLE.0.as_ptr() as *const ());

        let open_file: extern "system" fn(
            *mut c_void,
            *const u16,
            *const Guid,
            *mut *mut c_void,
        ) -> HRESULT = slot(vtable_slot(factory, 4));
        let mut file = null_mut();
        assert_eq!(
            open_file(factory, wide.as_ptr(), std::ptr::null(), &mut file),
            S_OK
        );
        assert!(!file.is_null());
        assert_eq!(
            vtable_ptr(file),
            DSTORAGE_FILE_VTABLE.0.as_ptr() as *const ()
        );

        let create_status: extern "system" fn(
            *mut c_void,
            u32,
            *const c_char,
            *const Guid,
            *mut *mut c_void,
        ) -> HRESULT = slot(vtable_slot(factory, 5));
        let mut status = null_mut();
        assert_eq!(
            create_status(factory, 4, std::ptr::null(), std::ptr::null(), &mut status),
            S_OK
        );
        assert!(!status.is_null());
        assert_eq!(
            vtable_ptr(status),
            DSTORAGE_STATUS_VTABLE.0.as_ptr() as *const ()
        );

        let create_queue: extern "system" fn(
            *mut c_void,
            *const c_void,
            *const Guid,
            *mut *mut c_void,
        ) -> HRESULT = slot(vtable_slot(factory, 10));
        let desc = [0u8; 64];
        let mut queue = null_mut();
        assert_eq!(
            create_queue(factory, desc.as_ptr().cast(), std::ptr::null(), &mut queue),
            S_OK
        );
        assert!(!queue.is_null());
        assert_eq!(
            vtable_ptr(queue),
            DSTORAGE_QUEUE_VTABLE.0.as_ptr() as *const ()
        );

        let mut destination = [0u8; 5];
        let request = DStorageRequest {
            options: 0,
            destination: destination.as_mut_ptr().cast(),
            page_offset: 0,
            destination_size: 5,
            _pad: 0,
            source: file.cast_const(),
            offset: 2,
            source_size: 5,
            intermediate_size: 0,
            tag: 0,
            name: std::ptr::null(),
        };
        let enqueue_request: extern "system" fn(*mut c_void, *const DStorageRequest) =
            slot(vtable_slot(queue, 3));
        enqueue_request(queue, &request);
        let enqueue_status: extern "system" fn(*mut c_void, *mut c_void, u32) =
            slot(vtable_slot(queue, 4));
        enqueue_status(queue, status, 0);
        assert_eq!(&destination, b"23456");

        let status_result: extern "system" fn(*mut c_void, u32) -> HRESULT =
            slot(vtable_slot(status, 4));
        assert_eq!(status_result(status, 0), S_OK);
        let is_complete: extern "system" fn(*mut c_void, u32) -> bool =
            slot(vtable_slot(status, 3));
        assert!(is_complete(status, 0));
        assert!(!is_complete(status, 4));

        let no_interface: extern "system" fn(
            *mut c_void,
            *const c_void,
            *mut *mut c_void,
        ) -> HRESULT = slot(vtable_slot(queue, 0));
        let mut out = std::ptr::dangling_mut::<c_void>();
        assert_eq!(
            no_interface(queue, std::ptr::null(), &mut out),
            E_NOINTERFACE
        );
        assert!(out.is_null());

        let release_queue: extern "system" fn(*mut c_void) -> u32 = slot(vtable_slot(queue, 2));
        let release_status: extern "system" fn(*mut c_void) -> u32 = slot(vtable_slot(status, 2));
        let release_file: extern "system" fn(*mut c_void) -> u32 = slot(vtable_slot(file, 2));
        assert_eq!(release_queue(queue), 0);
        assert_eq!(release_status(status), 0);
        assert_eq!(release_file(file), 0);
        let _ = std::fs::remove_file(&path);
    }

}
