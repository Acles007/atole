//! Console command-queue COM object backed by a real PC D3D12 command queue.
//!
//! The title's console queue layout is 38 vtable slots wide: slots 0..14 are
//! the PC `ID3D12CommandQueue` prefix, while Signal/Wait/timestamp/desc/
//! Present/`Signal2X`/`ExecuteX` sit at the console offsets (older layout:
//! 14/15/16/26/30/32/33; newer layout: every slot >= 14 shifted by +2).
//! Wrapping a real PC queue lets the title call its own layout without
//! hitting PC slots that mean different methods, while `ExecuteCommandLists`
//! reaches `atole-mh` in-process through [`crate::mh_bridge`].
//!
//! Reference ABI: `refs/vodka/crates/larp-gpu/src/queue.rs` and `object.rs`
//! (read-only reference; no proxy/DLL code is copied).

use std::collections::HashMap;
use std::ffi::c_void;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use mh_d3d12_raw::guids as raw_guids;
use windows_sys::core::{GUID, HRESULT};
use windows_sys::Win32::Foundation::{
    E_FAIL, E_INVALIDARG, E_NOINTERFACE, E_NOTIMPL, E_POINTER, S_OK,
};

use crate::logging;

/// Console queue vtable length (`queue_table` in VODKA's `queue.rs`): 38
/// entries cover the newer layout up to offset 0x128.
const VTABLE_LEN: usize = 38;

// Console queue method slots (older layout; see `newer_slot` for >= 14).
const SLOT_QUERY_INTERFACE: usize = 0;
const SLOT_ADD_REF: usize = 1;
const SLOT_RELEASE: usize = 2;
const SLOT_GET_PRIVATE_DATA: usize = 3;
const SLOT_SET_PRIVATE_DATA: usize = 4;
const SLOT_SET_PRIVATE_DATA_INTERFACE: usize = 5;
const SLOT_SET_NAME: usize = 6;
const SLOT_GET_DEVICE: usize = 7;
const SLOT_EXECUTE_COMMAND_LISTS: usize = 10;
const SLOT_SET_MARKER: usize = 11;
const SLOT_BEGIN_EVENT: usize = 12;
const SLOT_END_EVENT: usize = 13;
const SLOT_SIGNAL_OLD: usize = 14;
const SLOT_WAIT_OLD: usize = 15;
const SLOT_TIMESTAMP_FREQUENCY_OLD: usize = 16;
const SLOT_DESC_OLD: usize = 26;
const SLOT_PRESENT_OLD: usize = 30;
const SLOT_SIGNAL2_X_OLD: usize = 32;
const SLOT_EXECUTE_X_OLD: usize = 33;
/// Older `CopyPageMappingsBatchX`; newer layout shifts it to 31.
const SLOT_COPY_PAGE_MAPPINGS_OLD: usize = 29;

// Newer layout slots (every slot >= 14 is shifted by +2).
const SLOT_SIGNAL_NEW: usize = 16;
const SLOT_WAIT_NEW: usize = 17;
const SLOT_TIMESTAMP_FREQUENCY_NEW: usize = 18;
const SLOT_DESC_NEW: usize = 28;
const SLOT_PRESENT_NEW: usize = 32;
const SLOT_SIGNAL2_X_NEW: usize = 34;
const SLOT_EXECUTE_X_NEW: usize = 35;

// Real PC `ID3D12CommandQueue` vtable slots (Windows SDK 10.0.26100).
const PC_SLOT_QUERY_INTERFACE: usize = 0;
const PC_SLOT_ADD_REF: usize = 1;
const PC_SLOT_RELEASE: usize = 2;
const PC_SLOT_GET_DEVICE: usize = 7;
const PC_SLOT_EXECUTE_COMMAND_LISTS: usize = 10;
const PC_SLOT_SIGNAL: usize = 14;
const PC_SLOT_WAIT: usize = 15;
const PC_SLOT_GET_TIMESTAMP_FREQUENCY: usize = 16;
const PC_SLOT_GET_DESC: usize = 18;

/// `DXGI_ERROR_NOT_FOUND`, returned by `GetPrivateData` when absent.
const E_NOT_FOUND: HRESULT = 0x887A_0002_u32 as i32;

/// Replacement for any unwritten console queue slot: logs once per slot and
/// returns 0 (`S_OK`-like) instead of a null pointer.
static MISSING_LOGGED: [AtomicBool; VTABLE_LEN] = [const { AtomicBool::new(false) }; VTABLE_LEN];

fn trace_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var_os("ATOLE_TRACE_MESH_HOOKS")
            .is_some_and(|v| v != "0" && !v.is_empty())
    })
}

unsafe extern "system" fn missing_slot<const SLOT: usize>(
    _this: *mut c_void,
    _a: usize,
    _b: usize,
    _c: usize,
    _d: usize,
) -> isize {
    if !MISSING_LOGGED[SLOT].swap(true, Ordering::Relaxed) {
        logging::warn(format_args!(
            "stage=console_queue_missing_method slot={SLOT} offset=0x{:x}",
            SLOT * 8
        ));
    }
    0
}

macro_rules! missing_table {
    ($($slot:literal),* $(,)?) => {
        [$(missing_slot::<$slot> as *const ()),*]
    };
}

/// PC `D3D12_COMMAND_QUEUE_DESC` (already translated by the caller).
#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct PcCommandQueueDesc {
    typ: u32,
    priority: i32,
    flags: u32,
    node_mask: u32,
}

/// Console queue description written by slot 26/28 (`desc`).
#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct QueueDesc {
    kind: u32,
    priority: i32,
    flags: u32,
    nodes: u32,
}

/// Console queue COM object header + state.
///
/// Header layout matches VODKA's `Object` (`functions` at 0, `bits` at 8,
/// `refs` at 12) so code looking at the shared header fields keeps working.
#[repr(C)]
struct ConsoleQueue {
    functions: *const *const (),
    bits: u32,
    refs: AtomicU32,
    pc_queue: *mut c_void,
    device: *mut c_void,
    kind: u32,
    flags: u32,
    engine_or_pipe: u32,
    queue: u32,
    newer: bool,
}

// SAFETY: the function table is static and immutable; the reference count is
// atomic; the raw pointers are opaque COM identity values only touched while
// the object is alive.
unsafe impl Sync for ConsoleQueue {}

const _: () = {
    assert!(std::mem::offset_of!(ConsoleQueue, functions) == 0);
    assert!(std::mem::offset_of!(ConsoleQueue, bits) == 8);
    assert!(std::mem::offset_of!(ConsoleQueue, refs) == 12);
};

/// Static wrapper table (function addresses only).
#[repr(transparent)]
struct QueueTable([*const (); VTABLE_LEN]);

// SAFETY: function addresses only.
unsafe impl Sync for QueueTable {}

/// Global registry mapping live console queue pointer -> real PC queue pointer.
fn registry() -> &'static Mutex<HashMap<usize, usize>> {
    static REGISTRY: OnceLock<Mutex<HashMap<usize, usize>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

fn with_registry<T>(f: impl FnOnce(&mut HashMap<usize, usize>) -> T) -> T {
    let mut guard = registry().lock().unwrap_or_else(|e| e.into_inner());
    f(&mut guard)
}

/// Logs once when a PC queue vtable slot is unexpectedly missing.
fn log_pc_slot_missing(slot: usize) {
    static LOGGED: [AtomicBool; 19] = [const { AtomicBool::new(false) }; 19];
    if let Some(flag) = LOGGED.get(slot) {
        if !flag.swap(true, Ordering::Relaxed) {
            logging::warn(format_args!(
                "stage=console_queue_pc_slot_missing slot={slot}"
            ));
        }
    }
}

/// Reads a non-null function pointer from slot `slot` of the real PC queue.
unsafe fn pc_slot(pc_queue: *mut c_void, slot: usize) -> Option<*const ()> {
    if pc_queue.is_null() {
        return None;
    }
    // SAFETY: `pc_queue` is a live COM object; its first word is the vtable.
    let vtable = unsafe { *(pc_queue as *const *const *const ()) };
    if vtable.is_null() {
        return None;
    }
    // SAFETY: the PC queue vtable has at least 19 slots (up to `GetDesc`).
    let entry = unsafe { *vtable.add(slot) };
    (!entry.is_null()).then_some(entry)
}

fn guid_eq(a: &GUID, b: &GUID) -> bool {
    a.data1 == b.data1 && a.data2 == b.data2 && a.data3 == b.data3 && a.data4 == b.data4
}

fn guid_text(iid: &GUID) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(36);
    let _ = write!(
        &mut out,
        "{:08x}-{:04x}-{:04x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        iid.data1,
        iid.data2,
        iid.data3,
        iid.data4[0],
        iid.data4[1],
        iid.data4[2],
        iid.data4[3],
        iid.data4[4],
        iid.data4[5],
        iid.data4[6],
        iid.data4[7],
    );
    out
}

/// Queue IIDs accepted by `QueryInterface`: VODKA's `QUEUE_IIDS`
/// (`ID3D12CommandQueue`, `ID3D12Pageable`, `ID3D12DeviceChild`,
/// `ID3D12Object`) plus `IUnknown`.
fn is_queue_iid(iid: &GUID) -> bool {
    guid_eq(iid, &raw_guids::IID_ID3D12_COMMAND_QUEUE)
        || guid_eq(iid, &raw_guids::IID_ID3D12_PAGEABLE)
        || guid_eq(iid, &raw_guids::IID_ID3D12_DEVICE_CHILD)
        || guid_eq(iid, &raw_guids::IID_ID3D12_OBJECT)
        || guid_eq(iid, &raw_guids::IID_IUNKNOWN)
}

unsafe fn clear_out(out: *mut *mut c_void) {
    if !out.is_null() {
        // SAFETY: caller provides a writable out pointer when non-null.
        unsafe { *out = ptr::null_mut() };
    }
}

// ---------------------------------------------------------------------------
// IUnknown / object slots
// ---------------------------------------------------------------------------

unsafe extern "system" fn query_interface(
    this: *mut c_void,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    let result = catch_unwind(AssertUnwindSafe(|| {
        if out.is_null() {
            return E_POINTER;
        }
        // SAFETY: `out` is non-null and writable.
        unsafe { *out = ptr::null_mut() };
        if this.is_null() || iid.is_null() {
            return E_INVALIDARG;
        }
        // SAFETY: `iid` is non-null and points to a 16-byte COM GUID.
        let requested = unsafe { *iid };
        if is_queue_iid(&requested) {
            // SAFETY: `this` is our live boxed ConsoleQueue.
            let object = unsafe { &*(this as *const ConsoleQueue) };
            object.refs.fetch_add(1, Ordering::Relaxed);
            // SAFETY: `out` is non-null and writable.
            unsafe { *out = this };
            S_OK
        } else {
            logging::warn(format_args!(
                "stage=console_queue_qi_unknown iid={}",
                guid_text(&requested)
            ));
            E_NOINTERFACE
        }
    }));
    result.unwrap_or_else(|_| {
        logging::error(format_args!(
            "stage=console_queue_panic method=query_interface"
        ));
        E_FAIL
    })
}

unsafe extern "system" fn add_ref(this: *mut c_void) -> u32 {
    if this.is_null() {
        return 0;
    }
    // SAFETY: `this` is our live boxed ConsoleQueue.
    let object = unsafe { &*(this as *const ConsoleQueue) };
    object.refs.fetch_add(1, Ordering::Relaxed) + 1
}

unsafe extern "system" fn release(this: *mut c_void) -> u32 {
    if this.is_null() {
        return 0;
    }
    let result = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `this` is our live boxed ConsoleQueue.
        let object = unsafe { &*(this as *const ConsoleQueue) };
        let previous = object.refs.fetch_sub(1, Ordering::AcqRel);
        if previous == 0 {
            // Underflow guard: keep the object alive on a stray release.
            object.refs.fetch_add(1, Ordering::Relaxed);
            return 0;
        }
        if previous > 1 {
            return previous - 1;
        }
        let pc_queue = object.pc_queue;
        with_registry(|map| {
            map.remove(&(this as usize));
        });
        // SAFETY: `pc_queue` is the real PC COM queue created for this wrapper;
        // release our owning reference through its IUnknown Release slot.
        if let Some(entry) = unsafe { pc_slot(pc_queue, PC_SLOT_RELEASE) } {
            // SAFETY: slot 2 of ID3D12CommandQueue is Release -> u32.
            let release_pc: unsafe extern "system" fn(*mut c_void) -> u32 =
                unsafe { std::mem::transmute(entry) };
            unsafe { release_pc(pc_queue) };
        }
        // SAFETY: last reference, `this` came from `Box::into_raw`.
        drop(unsafe { Box::from_raw(this as *mut ConsoleQueue) });
        0
    }));
    result.unwrap_or_else(|_| {
        logging::error(format_args!("stage=console_queue_panic method=release"));
        0
    })
}

unsafe extern "system" fn get_private_data(
    _this: *mut c_void,
    _guid: *const GUID,
    size: *mut u32,
    _data: *mut c_void,
) -> HRESULT {
    if !size.is_null() {
        // SAFETY: checked non-null; the title passes a writable size.
        unsafe { *size = 0 };
    }
    E_NOT_FOUND
}

unsafe extern "system" fn set_private_data(
    _this: *mut c_void,
    _guid: *const GUID,
    _size: u32,
    _data: *const c_void,
) -> HRESULT {
    S_OK
}

unsafe extern "system" fn set_private_data_interface(
    _this: *mut c_void,
    _guid: *const GUID,
    _iface: *mut c_void,
) -> HRESULT {
    S_OK
}

unsafe extern "system" fn set_name(_this: *mut c_void, _name: *const u16) -> HRESULT {
    S_OK
}

/// Slot 7 `ID3D12DeviceChild::GetDevice`: forwards to the real PC queue's
/// DeviceChild slot so the title receives the host device.
unsafe extern "system" fn parent_device(
    this: *mut c_void,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    let result = catch_unwind(AssertUnwindSafe(|| {
        if out.is_null() {
            return E_POINTER;
        }
        // SAFETY: `out` is non-null and writable.
        unsafe { *out = ptr::null_mut() };
        if this.is_null() || iid.is_null() {
            return E_INVALIDARG;
        }
        // SAFETY: `this` is our live boxed ConsoleQueue.
        let object = unsafe { &*(this as *const ConsoleQueue) };
        let pc_queue = object.pc_queue;
        if let Some(entry) = unsafe { pc_slot(pc_queue, PC_SLOT_GET_DEVICE) } {
            // SAFETY: PC slot 7 is DeviceChild::GetDevice.
            let get_device: unsafe extern "system" fn(
                *mut c_void,
                *const GUID,
                *mut *mut c_void,
            ) -> HRESULT = unsafe { std::mem::transmute(entry) };
            // SAFETY: `pc_queue` is the wrapped PC queue and args are valid.
            return unsafe { get_device(pc_queue, iid, out) };
        }
        E_NOINTERFACE
    }));
    result.unwrap_or_else(|_| {
        logging::error(format_args!(
            "stage=console_queue_panic method=parent_device"
        ));
        E_FAIL
    })
}

// ---------------------------------------------------------------------------
// Markers / desc / present
// ---------------------------------------------------------------------------

unsafe extern "system" fn marker(_this: *mut c_void) {}

/// Slot 26 (older) / 28 (newer): console queue description.
unsafe extern "system" fn desc(this: *mut c_void, out: *mut QueueDesc) {
    if out.is_null() {
        return;
    }
    let value = if this.is_null() {
        QueueDesc {
            kind: 0,
            priority: 0,
            flags: 0,
            nodes: 1,
        }
    } else {
        // SAFETY: `this` is our live boxed ConsoleQueue.
        let object = unsafe { &*(this as *const ConsoleQueue) };
        QueueDesc {
            kind: object.kind,
            priority: 0,
            flags: object.flags,
            nodes: 1,
        }
    };
    // SAFETY: `out` is non-null and writable.
    unsafe { out.write(value) };
}

/// Slot 30 (older) / 32 (newer): real swap-chain present via
/// [`crate::presenter`]. The first call is logged once; the trace switch
/// keeps the original `stage=trace_queue op=present` line.
unsafe extern "system" fn present(
    this: *mut c_void,
    planes: u32,
    plane_parameters: *const c_void,
    _parameters: *const c_void,
) -> HRESULT {
    static LOGGED: AtomicBool = AtomicBool::new(false);
    if !LOGGED.swap(true, Ordering::Relaxed) {
        let tls = crate::loader::current_thread_block().map_or((0, 0, 0), |block| {
            // SAFETY: the title TLS block covers offset 0x12a8.
            unsafe {
                let var = *((block + 0x12a8) as *const usize);
                let vt = if var != 0 {
                    *(var as *const usize)
                } else {
                    0
                };
                (block, var, vt)
            }
        });
        logging::info(format_args!(
            "stage=console_queue_present real_swapchain tid={} tls_block=0x{:x} tls_var12a8=0x{:x} vtable=0x{:x}",
            // SAFETY: GetCurrentThreadId has no preconditions.
            unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() },
            tls.0,
            tls.1,
            tls.2
        ));
    }
    if trace_on() {
        logging::info(format_args!("stage=trace_queue op=present"));
    }
    let result = catch_unwind(AssertUnwindSafe(|| {
        if this.is_null() {
            return S_OK;
        }
        // SAFETY: `this` is our live boxed ConsoleQueue while the title holds
        // a reference and calls its Present slot.
        let object = unsafe { &*(this as *const ConsoleQueue) };
        crate::presenter::present(object.pc_queue, planes, plane_parameters)
    }));
    crate::d3d12_host::check_device_removed("queue_present", || {
        format!("planes={planes}")
    });
    result.unwrap_or_else(|_| {
        logging::error(format_args!("stage=console_queue_panic method=present"));
        S_OK
    })
}

// ---------------------------------------------------------------------------
// ExecuteCommandLists routing
// ---------------------------------------------------------------------------

/// Shared execution path for slot 10 `ExecuteCommandLists` and the console
/// `ExecuteX` slot (33 older / 35 newer).
unsafe fn execute_lists_inner(this: *mut c_void, num: u32, lists: *const *mut c_void) {
    if this.is_null() {
        return;
    }
    if trace_on() {
        logging::info(format_args!(
            "stage=trace_queue op=execute_queue this=0x{:x} num={num} lists=0x{:x}",
            this as usize,
            lists as usize
        ));
    }
    // SAFETY: `this` is our live boxed ConsoleQueue.
    let object = unsafe { &*(this as *const ConsoleQueue) };
    let pc_queue = object.pc_queue;
    let Some(entry) = (unsafe { pc_slot(pc_queue, PC_SLOT_EXECUTE_COMMAND_LISTS) }) else {
        log_pc_slot_missing(PC_SLOT_EXECUTE_COMMAND_LISTS);
        return;
    };
    // SAFETY: PC slot 10 is ID3D12CommandQueue::ExecuteCommandLists.
    let orig: unsafe extern "system" fn(*mut c_void, u32, *const *mut c_void) =
        unsafe { std::mem::transmute(entry) };
    if lists.is_null() || num == 0 {
        // SAFETY: direct forward of a null/empty submission to the real queue.
        unsafe { orig(pc_queue, num, lists) };
        return;
    }
    // Map console list pointers to their underlying PC command-list pointers
    // and let the in-process bridge run the submission (atole-mh hot path).
    let mapped = crate::console_list::map_lists_to_pc(lists, num);
    if trace_on() {
        // SAFETY: `lists` is non-null with `num > 0` (checked above) and
        // `map_lists_to_pc` returns exactly `num` entries.
        let raw = unsafe { std::slice::from_raw_parts(lists, num as usize) };
        for (i, (&console, &pc)) in raw.iter().zip(mapped.iter()).enumerate().take(4) {
            logging::info(format_args!(
                "stage=trace_queue op=execute_list idx={i} console=0x{:x} pc=0x{:x}",
                console as usize, pc as usize
            ));
        }
    }
    crate::mh_bridge::handle_execute_command_lists(pc_queue, num, mapped.as_ptr(), orig);
}

unsafe extern "system" fn execute_command_lists(
    this: *mut c_void,
    num: u32,
    lists: *const *mut c_void,
) {
    let result = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: slot 10 forwards to our wrapper state if `this` is ours.
        crate::api_stats::bump(&crate::api_stats::EXECUTE_LISTS);
        unsafe { execute_lists_inner(this, num, lists) };
    }));
    if result.is_err() {
        logging::error(format_args!(
            "stage=console_queue_panic method=execute_command_lists"
        ));
    }
}

/// Console `ExecuteX` (slot 33 older / 35 newer): same argument shape as
/// ExecuteCommandLists plus `(token, flags)`; runs the lists as a plain
/// submission (frames/tokens are passed through nothing here).
unsafe extern "system" fn execute_x(
    this: *mut c_void,
    count: u32,
    lists: *const *mut c_void,
    _token: u64,
    _flags: u32,
) {
    if trace_on() {
        logging::info(format_args!(
            "stage=trace_queue op=execute_x this=0x{:x} count={count} token=0x{_token:x} flags={_flags}",
            this as usize
        ));
    }
    let result = catch_unwind(AssertUnwindSafe(|| {
        crate::api_stats::bump(&crate::api_stats::EXECUTE_LISTS);
        // SAFETY: forwards to the same wrapped execution path as slot 10.
        unsafe { execute_lists_inner(this, count, lists) };
    }));
    if result.is_err() {
        logging::error(format_args!("stage=console_queue_panic method=execute_x"));
    }
}

// ---------------------------------------------------------------------------
// Signal / wait / timestamp / Signal2X forwarding to real PC queue
// ---------------------------------------------------------------------------

fn log_panic(method: &str) {
    logging::error(format_args!("stage=console_queue_panic method={method}"));
}

/// Slot 14 (older) / 16 (newer) `Signal`.
unsafe extern "system" fn signal(this: *mut c_void, fence: *mut c_void, value: u64) -> HRESULT {
    if trace_on() {
        logging::info(format_args!(
            "stage=trace_queue op=signal fence=0x{:x} value={value}",
            fence as usize
        ));
    }
    let result = catch_unwind(AssertUnwindSafe(|| {
        crate::api_stats::bump(&crate::api_stats::SIGNALS);
        if this.is_null() {
            return E_INVALIDARG;
        }
        // SAFETY: `this` is our live boxed ConsoleQueue.
        let object = unsafe { &*(this as *const ConsoleQueue) };
        let pc_queue = object.pc_queue;
        let Some(entry) = (unsafe { pc_slot(pc_queue, PC_SLOT_SIGNAL) }) else {
            log_pc_slot_missing(PC_SLOT_SIGNAL);
            return E_NOTIMPL;
        };
        // SAFETY: PC slot 14 is ID3D12CommandQueue::Signal; the fence may be a
        // console wrapper that must be resolved to its underlying PC fence.
        let pc_signal: unsafe extern "system" fn(*mut c_void, *mut c_void, u64) -> HRESULT =
            unsafe { std::mem::transmute(entry) };
        let pc_fence = unsafe { crate::console_fence::resolve_pc_fence(fence) };
        // SAFETY: forwarding the console call to the real PC queue.
        let hr = unsafe { pc_signal(pc_queue, pc_fence, value) };
        crate::d3d12_host::check_device_removed("queue_signal", || {
            format!("value={value} hr=0x{:08x}", hr as u32)
        });
        if hr >= 0 {
            // SAFETY: updates the title-visible fence mirror when the GPU
            // finishes `value` so `mwaitx` loops wake promptly.
            unsafe { crate::console_fence::track_gpu_signal(fence, value) };
        }
        hr
    }));
    result.unwrap_or_else(|_| {
        log_panic("signal");
        E_FAIL
    })
}

/// Slot 15 (older) / 17 (newer) `Wait`.
unsafe extern "system" fn wait(this: *mut c_void, fence: *mut c_void, value: u64) -> HRESULT {
    if trace_on() {
        logging::info(format_args!(
            "stage=trace_queue op=wait fence=0x{:x} value={value}",
            fence as usize
        ));
    }
    let result = catch_unwind(AssertUnwindSafe(|| {
        if this.is_null() {
            return E_INVALIDARG;
        }
        // SAFETY: `this` is our live boxed ConsoleQueue.
        let object = unsafe { &*(this as *const ConsoleQueue) };
        let pc_queue = object.pc_queue;
        let Some(entry) = (unsafe { pc_slot(pc_queue, PC_SLOT_WAIT) }) else {
            log_pc_slot_missing(PC_SLOT_WAIT);
            return E_NOTIMPL;
        };
        // SAFETY: PC slot 15 is ID3D12CommandQueue::Wait; resolve a console
        // fence wrapper to the underlying PC fence first.
        let pc_wait: unsafe extern "system" fn(*mut c_void, *mut c_void, u64) -> HRESULT =
            unsafe { std::mem::transmute(entry) };
        let pc_fence = unsafe { crate::console_fence::resolve_pc_fence(fence) };
        // SAFETY: forwarding the console call to the real PC queue.
        let hr = unsafe { pc_wait(pc_queue, pc_fence, value) };
        crate::d3d12_host::check_device_removed("queue_wait", || {
            format!("value={value} hr=0x{:08x}", hr as u32)
        });
        hr
    }));
    result.unwrap_or_else(|_| {
        log_panic("wait");
        E_FAIL
    })
}

/// Slot 16 (older) / 18 (newer) `GetTimestampFrequency`.
unsafe extern "system" fn timestamp_frequency(this: *mut c_void, out: *mut u64) -> HRESULT {
    let result = catch_unwind(AssertUnwindSafe(|| {
        if this.is_null() {
            return E_INVALIDARG;
        }
        // SAFETY: `this` is our live boxed ConsoleQueue.
        let object = unsafe { &*(this as *const ConsoleQueue) };
        let pc_queue = object.pc_queue;
        let Some(entry) = (unsafe { pc_slot(pc_queue, PC_SLOT_GET_TIMESTAMP_FREQUENCY) }) else {
            log_pc_slot_missing(PC_SLOT_GET_TIMESTAMP_FREQUENCY);
            return E_NOTIMPL;
        };
        // SAFETY: PC slot 16 is ID3D12CommandQueue::GetTimestampFrequency.
        let pc_frequency: unsafe extern "system" fn(*mut c_void, *mut u64) -> HRESULT =
            unsafe { std::mem::transmute(entry) };
        // SAFETY: forwarding the console call to the real PC queue.
        unsafe { pc_frequency(pc_queue, out) }
    }));
    result.unwrap_or_else(|_| {
        log_panic("timestamp_frequency");
        E_FAIL
    })
}

/// Slot 32 (older) / 34 (newer) `Signal2X`: fence/value signal with sync
/// settings (bottom/top pointers ignored by the layer).
unsafe extern "system" fn signal2_x(
    this: *mut c_void,
    fence: *mut c_void,
    value: u64,
    _bottom: *const u8,
    _top: *const u8,
) -> HRESULT {
    let result = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: same forwarding as Signal.
        unsafe { signal(this, fence, value) }
    }));
    result.unwrap_or_else(|_| {
        log_panic("signal2_x");
        E_FAIL
    })
}

// ---------------------------------------------------------------------------
// Static 38-slot vtables (older and newer layouts)
// ---------------------------------------------------------------------------

/// Newer titles shift every slot >= 14 by +2 (Signal 0x70 -> 0x80, etc.).
const fn newer_slot(slot: usize) -> usize {
    if slot >= 14 {
        slot + 2
    } else {
        slot
    }
}

const METHODS: [(usize, *const ()); 20] = [
    (SLOT_QUERY_INTERFACE, query_interface as *const ()),
    (SLOT_ADD_REF, add_ref as *const ()),
    (SLOT_RELEASE, release as *const ()),
    (SLOT_GET_PRIVATE_DATA, get_private_data as *const ()),
    (SLOT_SET_PRIVATE_DATA, set_private_data as *const ()),
    (
        SLOT_SET_PRIVATE_DATA_INTERFACE,
        set_private_data_interface as *const (),
    ),
    (SLOT_SET_NAME, set_name as *const ()),
    (SLOT_GET_DEVICE, parent_device as *const ()),
    (
        SLOT_EXECUTE_COMMAND_LISTS,
        execute_command_lists as *const (),
    ),
    (SLOT_SET_MARKER, marker as *const ()),
    (SLOT_BEGIN_EVENT, marker as *const ()),
    (SLOT_END_EVENT, marker as *const ()),
    (SLOT_SIGNAL_OLD, signal as *const ()),
    (SLOT_WAIT_OLD, wait as *const ()),
    (
        SLOT_TIMESTAMP_FREQUENCY_OLD,
        timestamp_frequency as *const (),
    ),
    (SLOT_DESC_OLD, desc as *const ()),
    (
        SLOT_COPY_PAGE_MAPPINGS_OLD,
        copy_page_mappings as *const (),
    ),
    (SLOT_PRESENT_OLD, present as *const ()),
    (SLOT_SIGNAL2_X_OLD, signal2_x as *const ()),
    (SLOT_EXECUTE_X_OLD, execute_x as *const ()),
];

/// `CopyPageMappingsBatchX(count, batches, pool, pool_pages, flags)`:
/// maps pages of the streaming pool (addresses in the title's mapped
/// physical-page windows) into the title's heap addresses, as the console
/// page-mapping batch does. Ported ABI from `refs/victory-rx580`
/// `crates/victory-gpu/src/queue.rs`.
#[repr(C)]
struct PageRange {
    kind: u32,
    start: u32,
    count: u32,
}

#[repr(C)]
struct PageBatch {
    destination: u64,
    count: u32,
    ranges: *const PageRange,
}

const PAGE_MAPPING_BYTES: u64 = 64 << 10;

unsafe extern "system" fn copy_page_mappings(
    _this: *mut c_void,
    count: u32,
    batches: *const PageBatch,
    pool: u64,
    pool_pages: u32,
    _flags: u32,
) -> HRESULT {
    let result = catch_unwind(AssertUnwindSafe(|| {
        crate::api_stats::bump(&crate::api_stats::COPY_PAGE_MAPPINGS);
        if batches.is_null() && count > 0 {
            return E_INVALIDARG;
        }
        static CALLS: AtomicU64 = AtomicU64::new(0);
        let call = CALLS.fetch_add(1, Ordering::Relaxed) + 1;
        let mut log_batch = call <= 8 || call.is_multiple_of(256);
        let mut mapped_total = 0usize;
        let mut unmapped_total = 0usize;
        let mut range_total = 0u64;
        let mut ok = true;
        if count > 0 {
            // SAFETY: the title passes `count` readable page batches.
            let slice = unsafe { std::slice::from_raw_parts(batches, count as usize) };
            for batch in slice {
                if batch.ranges.is_null() {
                    continue;
                }
                // SAFETY: each batch carries `count` readable ranges.
                let ranges =
                    unsafe { std::slice::from_raw_parts(batch.ranges, batch.count as usize) };
                let mut at = batch.destination;
                for range in ranges {
                    range_total += 1;
                    let inside = |pages: u32| {
                        range
                            .start
                            .checked_add(pages)
                            .is_some_and(|end| end <= pool_pages)
                    };
                    let len = u64::from(range.count) * PAGE_MAPPING_BYTES;
                    let source = pool.wrapping_add(u64::from(range.start) * PAGE_MAPPING_BYTES);
                    match range.kind {
                        // Map the pool pages onto the destination addresses.
                        0 if inside(range.count) => {
                            let mapped = crate::hle::xmem::map_physical_pages_from_views(
                                source as usize,
                                at as usize,
                                range.count as usize,
                            );
                            mapped_total += mapped;
                            if mapped != range.count as usize {
                                ok = false;
                            }
                        }
                        // Map the same first pool page onto each destination page.
                        1 if inside(1) => {
                            let mut mapped = 0usize;
                            for k in 0..range.count {
                                let dst = at.wrapping_add(u64::from(k) * PAGE_MAPPING_BYTES);
                                mapped += crate::hle::xmem::map_physical_pages_from_views(
                                    source as usize,
                                    dst as usize,
                                    1,
                                );
                            }
                            mapped_total += mapped;
                            if mapped != range.count as usize {
                                ok = false;
                            }
                        }
                        // Unmap the destination pages.
                        2 => {
                            unmapped_total += crate::hle::xmem::unmap_physical_page_views(
                                at as usize,
                                range.count as usize,
                            );
                        }
                        // Already mapped / no-op.
                        3 => {}
                        _ => {
                            ok = false;
                        }
                    }
                    at = at.wrapping_add(len);
                }
            }
        }
        if log_batch && call <= 8 {
            log_batch = true;
        }
        if log_batch {
            crate::logging::info(format_args!(
                "stage=console_page_mappings count={call} batches={count} pool=0x{pool:x} pool_pages={pool_pages} ranges={range_total} mapped={mapped_total} unmapped={unmapped_total} ok={ok}"
            ));
        }
        if !ok {
            static FAIL_LOGGED: AtomicBool = AtomicBool::new(false);
            if !FAIL_LOGGED.swap(true, Ordering::Relaxed) {
                crate::logging::warn(format_args!(
                    "stage=console_page_mappings_partial pool=0x{pool:x} pool_pages={pool_pages} mapped={mapped_total} unmapped={unmapped_total}"
                ));
            }
        }
        S_OK
    }));
    result.unwrap_or_else(|_| {
        logging::warn(format_args!("stage=console_queue_panic slot=29"));
        E_FAIL
    })
}

const fn queue_table(newer: bool) -> [*const (); VTABLE_LEN] {
    let mut table = missing_table!(
        0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24,
        25, 26, 27, 28, 29, 30, 31, 32, 33, 34, 35, 36, 37
    );
    let mut i = 0;
    while i < METHODS.len() {
        let (slot, method) = METHODS[i];
        let target = if newer { newer_slot(slot) } else { slot };
        table[target] = method;
        i += 1;
    }
    table
}

static OLDER_FUNCTIONS: QueueTable = QueueTable(queue_table(false));
static NEWER_FUNCTIONS: QueueTable = QueueTable(queue_table(true));

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// Wraps creation of a console queue. `pc_desc` points to a PC
/// `D3D12_COMMAND_QUEUE_DESC` (`{typ:u32, priority:i32, flags:u32,
/// node_mask:u32}`) already translated by the caller.
///
/// Calls `orig_create_queue(device, pc_desc, &IID_ID3D12_COMMAND_QUEUE,
/// &mut pc_queue)`, wraps the PC queue in a console 38-slot vtable object,
/// registers its mapping and returns it through `out`.
///
/// # Safety
/// `device`, `pc_desc`, `iid` and `out` must be valid pointers as passed to
/// the real device `CreateCommandQueue` method, and `orig_create_queue` must
/// be the real device's slot-8 implementation.
pub unsafe fn create_command_queue(
    device: *mut c_void,
    pc_desc: *const c_void,
    iid: *const GUID,
    out: *mut *mut c_void,
    orig_create_queue: unsafe extern "system" fn(
        *mut c_void,
        *const c_void,
        *const GUID,
        *mut *mut c_void,
    ) -> HRESULT,
) -> HRESULT {
    let result = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: caller guarantees the same argument validity as the real
        // CreateCommandQueue; all pointer checks happen in the helper.
        unsafe { create_command_queue_inner(device, pc_desc, iid, out, orig_create_queue) }
    }));
    result.unwrap_or_else(|_| {
        // SAFETY: clearing a possibly non-null caller out pointer.
        unsafe { clear_out(out) };
        logging::error(format_args!(
            "stage=console_queue_panic method=create_command_queue"
        ));
        E_FAIL
    })
}

unsafe fn create_command_queue_inner(
    device: *mut c_void,
    pc_desc: *const c_void,
    iid: *const GUID,
    out: *mut *mut c_void,
    orig_create_queue: unsafe extern "system" fn(
        *mut c_void,
        *const c_void,
        *const GUID,
        *mut *mut c_void,
    ) -> HRESULT,
) -> HRESULT {
    if out.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: `out` is checked non-null and writable.
    unsafe { *out = ptr::null_mut() };
    if device.is_null() || pc_desc.is_null() || iid.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: `iid` is non-null and points to a COM GUID.
    let requested_iid = unsafe { *iid };
    if !is_queue_iid(&requested_iid) {
        logging::warn(format_args!(
            "stage=console_queue_create_failed hr=0x{:08x} reason=iid_unsupported iid={}",
            E_NOINTERFACE as u32,
            guid_text(&requested_iid),
        ));
        return E_NOINTERFACE;
    }
    // SAFETY: `pc_desc` is non-null and points to a PC queue description.
    let pc_desc_value = unsafe { *(pc_desc as *const PcCommandQueueDesc) };
    let mut pc_queue: *mut c_void = ptr::null_mut();
    // SAFETY: forwarding valid device/desc/iid/out to the real slot-8 method;
    // the underlying PC queue is always requested as plain D3D12CommandQueue.
    let hr = unsafe {
        orig_create_queue(
            device,
            pc_desc,
            &raw_guids::IID_ID3D12_COMMAND_QUEUE,
            &mut pc_queue,
        )
    };
    if hr < 0 || pc_queue.is_null() {
        let final_hr = if hr < 0 { hr } else { E_FAIL };
        logging::warn(format_args!(
            "stage=console_queue_create_failed hr=0x{:08x} reason=pc_create_failed kind={} flags={}",
            final_hr as u32,
            pc_desc_value.typ,
            pc_desc_value.flags,
        ));
        return final_hr;
    }
    let newer = crate::console_list::newer_layout();
    // SAFETY: `pc_queue` is a fresh owning PC COM reference and the desc was
    // read from a valid pointer.
    let console = unsafe { wrap_pc_queue(pc_queue, device, pc_desc_value, newer) };
    // SAFETY: `out` is checked non-null and writable.
    unsafe { *out = console };
    // SAFETY: `console` is the live wrapper just allocated above.
    let object = unsafe { &*(console as *const ConsoleQueue) };
    logging::info(format_args!(
        "stage=console_queue_created kind={} flags={} engine={} queue={} newer={} device=0x{:x} pc=0x{:x} out=0x{:x}",
        object.kind,
        object.flags,
        object.engine_or_pipe,
        object.queue,
        object.newer,
        object.device as usize,
        pc_queue as usize,
        console as usize,
    ));
    S_OK
}

/// Allocates the console COM wrapper around `pc_queue` (one owning reference)
/// and registers its mapping. Split out so lifecycle tests need no real
/// D3D12 device.
unsafe fn wrap_pc_queue(
    pc_queue: *mut c_void,
    device: *mut c_void,
    desc: PcCommandQueueDesc,
    newer: bool,
) -> *mut c_void {
    let functions = if newer {
        NEWER_FUNCTIONS.0.as_ptr()
    } else {
        OLDER_FUNCTIONS.0.as_ptr()
    };
    let object = Box::new(ConsoleQueue {
        functions,
        bits: 0,
        refs: AtomicU32::new(1),
        pc_queue,
        device,
        kind: desc.typ,
        flags: desc.flags,
        engine_or_pipe: 0,
        queue: 0,
        newer,
    });
    let raw = Box::into_raw(object);
    let console = raw as *mut c_void;
    with_registry(|map| {
        map.insert(console as usize, pc_queue as usize);
    });
    console
}

/// Owning reference to a wrapped PC queue used while waiting for idle, so a
/// concurrent wrapper `Release` cannot release the queue under the waiter.
struct PcQueueRef(*mut c_void);

impl PcQueueRef {
    /// Adds a reference; must be called while the queue registry lock is held,
    /// because `release` removes the entry under that same lock before it
    /// drops its owning PC queue reference.
    unsafe fn add(pc_queue: *mut c_void) -> Option<Self> {
        if pc_queue.is_null() {
            return None;
        }
        // SAFETY: `pc_queue` is a live PC `ID3D12CommandQueue*` taken from
        // the registry under its lock; slot 1 is IUnknown::AddRef.
        let entry = unsafe { pc_slot(pc_queue, PC_SLOT_ADD_REF) }?;
        // SAFETY: slot 1 of the COM vtable is IUnknown::AddRef -> u32.
        let add_ref: unsafe extern "system" fn(*mut c_void) -> u32 =
            unsafe { std::mem::transmute(entry) };
        // SAFETY: `add_ref` is the live PC queue's AddRef and `pc_queue` is live.
        if unsafe { add_ref(pc_queue) } == 0 {
            return None;
        }
        Some(Self(pc_queue))
    }

    fn as_ptr(&self) -> *mut c_void {
        self.0
    }
}

impl Drop for PcQueueRef {
    fn drop(&mut self) {
        // SAFETY: `self.0` is a live PC queue kept alive by our AddRef; slot 2
        // is IUnknown::Release.
        if let Some(entry) = unsafe { pc_slot(self.0, PC_SLOT_RELEASE) } {
            // SAFETY: slot 2 of the COM vtable is IUnknown::Release -> u32.
            let release: unsafe extern "system" fn(*mut c_void) -> u32 =
                unsafe { std::mem::transmute(entry) };
            // SAFETY: `release` is the live PC queue's Release.
            unsafe { release(self.0) };
        }
    }
}

unsafe fn release_pc_object(object: *mut c_void) {
    if object.is_null() {
        return;
    }
    // SAFETY: `object` is a live PC COM object; slot 2 is IUnknown::Release.
    if let Some(entry) = unsafe { pc_slot(object, PC_SLOT_RELEASE) } {
        // SAFETY: slot 2 of the COM vtable is IUnknown::Release -> u32.
        let release: unsafe extern "system" fn(*mut c_void) -> u32 =
            unsafe { std::mem::transmute(entry) };
        // SAFETY: `release` is the object's Release and the reference is ours.
        unsafe { release(object) };
    }
}

/// Waits until every wrapped host command queue has finished its currently
/// submitted work, using one shared PC fence. Called from the console
/// headless `WaitFrame` so the title can safely reset and reuse its command
/// lists (the PC debug layer otherwise reports COMMAND_LIST_SYNC).
pub(crate) fn wait_all_queues_idle() -> bool {
    queues_idle(Some(Duration::from_secs(2)))
}

/// Non-blocking variant of [`wait_all_queues_idle`]: signals the shared fence
/// on every wrapped queue and reports whether they all completed without
/// waiting. Used on the present path so a queue that waits on a fence the
/// title signals after the frame never stalls the render thread (which would
/// starve the GPU and trip a TDR).
pub(crate) fn queues_currently_idle() -> bool {
    queues_idle(None)
}

fn queues_idle(budget: Option<Duration>) -> bool {
    static SYNC_FENCE: OnceLock<Mutex<Option<usize>>> = OnceLock::new();
    static SIGNAL_VALUE: AtomicU64 = AtomicU64::new(1);

    let queues: Vec<PcQueueRef> = with_registry(|map| {
        map.values()
            // SAFETY: every value is a live PC queue pointer whose wrapper
            // holds a reference while the registry lock is held; release
            // removes the entry under this same lock before releasing it.
            .filter_map(|&pc_queue| unsafe { PcQueueRef::add(pc_queue as *mut c_void) })
            .collect()
    });
    if queues.is_empty() {
        // Nothing to wait for: a blocking wait reports failure (no queue
        // proved idle), while the poll reports idle since no GPU work is
        // tracked.
        return budget.is_none();
    }
    let mut guard = SYNC_FENCE
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if guard.is_none() {
        let first_queue = queues[0].as_ptr();
        // SAFETY: `first_queue` is a live PC queue held by `queues`; slot 7
        // is ID3D12DeviceChild::GetDevice.
        let Some(get_device_entry) = (unsafe { pc_slot(first_queue, PC_SLOT_GET_DEVICE) }) else {
            return false;
        };
        // SAFETY: PC slot 7 is ID3D12DeviceChild::GetDevice(REFIID, void**).
        let get_device: unsafe extern "system" fn(
            *mut c_void,
            *const GUID,
            *mut *mut c_void,
        ) -> HRESULT = unsafe { std::mem::transmute(get_device_entry) };
        let mut device: *mut c_void = ptr::null_mut();
        // SAFETY: `first_queue` is a live PC queue; device out pointer is writable.
        if unsafe {
            get_device(
                first_queue,
                &raw_guids::IID_ID3D12_DEVICE,
                &mut device,
            )
        } < 0
            || device.is_null()
        {
            return false;
        }
        // SAFETY: `device` is a live device returned by GetDevice; slot 36 is
        // ID3D12Device::CreateFence.
        let Some(create_fence_entry) = (unsafe { pc_slot(device, 36) }) else {
            // GetDevice returned an owning reference; never leak it.
            unsafe { release_pc_object(device) };
            return false;
        };
        // SAFETY: PC device slot 36 is ID3D12Device::CreateFence.
        let create_fence: unsafe extern "system" fn(
            *mut c_void,
            u64,
            u32,
            *const GUID,
            *mut *mut c_void,
        ) -> HRESULT = unsafe { std::mem::transmute(create_fence_entry) };
        let mut fence_wrapper: *mut c_void = ptr::null_mut();
        // SAFETY: `device` is live; out pointer is writable. Note that the
        // device vtable is patched, so this returns the console fence wrapper;
        // resolve it to the underlying PC fence below.
        let create_hr = unsafe {
            create_fence(
                device,
                0,
                0,
                &raw_guids::IID_ID3D12_FENCE,
                &mut fence_wrapper,
            )
        };
        // GetDevice returned an owning reference; release it after CreateFence.
        unsafe { release_pc_object(device) };
        if create_hr < 0 || fence_wrapper.is_null() {
            logging::warn(format_args!("stage=queue_idle_fence_failed"));
            return false;
        }
        let pc_fence = unsafe { crate::console_fence::resolve_pc_fence(fence_wrapper) };
        if pc_fence.is_null() {
            return false;
        }
        *guard = Some(pc_fence as usize);
    }
    let fence = guard.expect("sync fence set above") as *mut c_void;
    let Some(get_completed_entry) = (unsafe { pc_slot(fence, 8) }) else {
        return false;
    };
    let get_completed: unsafe extern "system" fn(*mut c_void) -> u64 =
        // SAFETY: ID3D12Fence slot 8 is GetCompletedValue -> UINT64.
        unsafe { std::mem::transmute(get_completed_entry) };
    let mut all_signaled = true;
    for (index, queue) in queues.iter().enumerate() {
        let pc_queue = queue.as_ptr();
        let Some(signal_entry) = (unsafe { pc_slot(pc_queue, PC_SLOT_SIGNAL) }) else {
            all_signaled = false;
            continue;
        };
        // SAFETY: PC queue slot 14 is Signal(ID3D12Fence*, UINT64).
        let signal: unsafe extern "system" fn(*mut c_void, *mut c_void, u64) -> HRESULT =
            unsafe { std::mem::transmute(signal_entry) };
        let value = SIGNAL_VALUE.fetch_add(1, Ordering::AcqRel);
        // SAFETY: `pc_queue` and `fence` are live COM objects.
        let hr = unsafe { signal(pc_queue, fence, value) };
        if hr < 0 {
            all_signaled = false;
            continue;
        }
        let started = Instant::now();
        loop {
            // SAFETY: `fence` is a live ID3D12Fence.
            let completed = unsafe { get_completed(fence) };
            if completed >= value {
                break;
            }
            let Some(budget) = budget else {
                all_signaled = false;
                break;
            };
            if started.elapsed() > budget {
                logging::warn(format_args!(
                    "stage=queue_idle_wait_timed_out queue={index} queues={} value={value} completed={completed} elapsed_ms={} pc=0x{:x}",
                    queues.len(),
                    started.elapsed().as_millis(),
                    pc_queue as usize
                ));
                all_signaled = false;
                break;
            }
            std::thread::sleep(Duration::from_micros(200));
        }
    }
    all_signaled
}

/// If `ptr` is a live console queue wrapper, returns its underlying PC queue
/// pointer; otherwise returns `ptr` unchanged.
///
/// # Safety
/// `ptr` may be any COM identity value; this function does not dereference
/// it, only looks it up in the wrapper registry.
pub unsafe fn resolve_pc_queue(ptr: *mut c_void) -> *mut c_void {
    if ptr.is_null() {
        return ptr;
    }
    let found = with_registry(|map| map.get(&(ptr as usize)).copied());
    match found {
        Some(pc) => pc as *mut c_void,
        None => ptr,
    }
}

/// Whether `ptr` is a live console queue wrapper registered by
/// [`create_command_queue`].
pub fn is_console_queue(ptr: *mut c_void) -> bool {
    if ptr.is_null() {
        return false;
    }
    with_registry(|map| map.contains_key(&(ptr as usize)))
}

// Keep PC-slot constants referenced even if a forwarding path changes.
const _: () = {
    assert!(PC_SLOT_QUERY_INTERFACE == 0);
    assert!(PC_SLOT_ADD_REF == 1);
    assert!(PC_SLOT_GET_DESC == 18);
    assert!(SLOT_DESC_NEW == SLOT_DESC_OLD + 2);
    assert!(SLOT_SIGNAL_NEW == SLOT_SIGNAL_OLD + 2);
    assert!(SLOT_WAIT_NEW == SLOT_WAIT_OLD + 2);
    assert!(SLOT_TIMESTAMP_FREQUENCY_NEW == SLOT_TIMESTAMP_FREQUENCY_OLD + 2);
    assert!(SLOT_PRESENT_NEW == SLOT_PRESENT_OLD + 2);
    assert!(SLOT_SIGNAL2_X_NEW == SLOT_SIGNAL2_X_OLD + 2);
    assert!(SLOT_EXECUTE_X_NEW == SLOT_EXECUTE_X_OLD + 2);
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_slots_non_null_in_both_layouts() {
        for (name, table) in [("older", &OLDER_FUNCTIONS.0), ("newer", &NEWER_FUNCTIONS.0)] {
            for (slot, &entry) in table.iter().enumerate() {
                assert!(!entry.is_null(), "{name} slot {slot} must not be null");
            }
        }
    }

    #[test]
    fn required_slot_mappings() {
        let f_qi = query_interface as *const () as usize;
        let f_add_ref = add_ref as *const () as usize;
        let f_release = release as *const () as usize;
        let f_parent = parent_device as *const () as usize;
        let f_execute = execute_command_lists as *const () as usize;
        let f_marker = marker as *const () as usize;
        let f_signal = signal as *const () as usize;
        let f_wait = wait as *const () as usize;
        let f_timestamp = timestamp_frequency as *const () as usize;
        let f_desc = desc as *const () as usize;
        let f_present = present as *const () as usize;
        let f_signal2_x = signal2_x as *const () as usize;
        let f_execute_x = execute_x as *const () as usize;

        let old = &OLDER_FUNCTIONS.0;
        let new = &NEWER_FUNCTIONS.0;

        // Header / object slots exist in both layouts.
        for table in [old, new] {
            assert_eq!(table[SLOT_QUERY_INTERFACE] as usize, f_qi);
            assert_eq!(table[SLOT_ADD_REF] as usize, f_add_ref);
            assert_eq!(table[SLOT_RELEASE] as usize, f_release);
            assert_eq!(
                table[SLOT_GET_PRIVATE_DATA] as usize,
                get_private_data as *const () as usize
            );
            assert_eq!(
                table[SLOT_SET_PRIVATE_DATA] as usize,
                set_private_data as *const () as usize
            );
            assert_eq!(
                table[SLOT_SET_PRIVATE_DATA_INTERFACE] as usize,
                set_private_data_interface as *const () as usize
            );
            assert_eq!(
                table[SLOT_SET_NAME] as usize,
                set_name as *const () as usize
            );
            assert_eq!(table[SLOT_GET_DEVICE] as usize, f_parent);
            assert_eq!(table[SLOT_SET_MARKER] as usize, f_marker);
            assert_eq!(table[SLOT_BEGIN_EVENT] as usize, f_marker);
            assert_eq!(table[SLOT_END_EVENT] as usize, f_marker);
        }

        // ExecuteCommandLists stays at slot 10 in both layouts.
        assert_eq!(old[10] as usize, f_execute);
        assert_eq!(new[10] as usize, f_execute);

        // Older layout.
        assert_eq!(old[14] as usize, f_signal);
        assert_eq!(old[15] as usize, f_wait);
        assert_eq!(old[16] as usize, f_timestamp);
        assert_eq!(old[26] as usize, f_desc);
        assert_eq!(old[30] as usize, f_present);
        assert_eq!(old[32] as usize, f_signal2_x);
        assert_eq!(old[33] as usize, f_execute_x);

        // Newer layout: signal/wait/timestamp/desc/present/shift by +2.
        assert_eq!(new[16] as usize, f_signal);
        assert_eq!(new[17] as usize, f_wait);
        assert_eq!(new[18] as usize, f_timestamp);
        assert_eq!(new[28] as usize, f_desc);
        assert_eq!(new[32] as usize, f_present);
        assert_eq!(new[34] as usize, f_signal2_x);
        assert_eq!(new[35] as usize, f_execute_x);
    }

    #[test]
    fn unknown_pointers_pass_through() {
        let unknown = 0x1234usize as *mut c_void;
        // SAFETY: resolver only looks the value up in the registry.
        assert_eq!(unsafe { resolve_pc_queue(unknown) }, unknown);
        assert!(!is_console_queue(unknown));
        // SAFETY: null is accepted and passed through.
        assert_eq!(
            unsafe { resolve_pc_queue(ptr::null_mut()) },
            ptr::null_mut()
        );
        assert!(!is_console_queue(ptr::null_mut()));
        assert!(!is_console_queue(0xdead_beefusize as *mut c_void));
    }

    #[repr(C)]
    struct FakePcQueue {
        vtbl: *const *const (),
        release_calls: AtomicU32,
    }

    #[repr(transparent)]
    struct FakeTable([*const (); 19]);
    // SAFETY: function addresses only.
    unsafe impl Sync for FakeTable {}

    unsafe extern "system" fn fake_pc_release(this: *mut c_void) -> u32 {
        // SAFETY: test passes a pointer to a live FakePcQueue.
        let queue = unsafe { &*(this as *const FakePcQueue) };
        queue.release_calls.fetch_add(1, Ordering::Relaxed);
        0
    }

    static FAKE_PC_TABLE: FakeTable = {
        let mut table = [missing_slot::<0> as *const (); 19];
        table[PC_SLOT_RELEASE] = fake_pc_release as *const ();
        FakeTable(table)
    };

    #[test]
    fn wrapper_lifecycle_registers_resolves_and_releases_pc_queue() {
        let mut fake = FakePcQueue {
            vtbl: FAKE_PC_TABLE.0.as_ptr(),
            release_calls: AtomicU32::new(0),
        };
        let fake_ptr = &mut fake as *mut FakePcQueue as *mut c_void;
        let desc = PcCommandQueueDesc {
            typ: 0,
            priority: 0,
            flags: 0,
            node_mask: 1,
        };
        // SAFETY: fake_ptr points to a live stack object with a table whose
        // Release slot is `fake_pc_release`.
        let console = unsafe { wrap_pc_queue(fake_ptr, ptr::null_mut(), desc, true) };

        assert!(is_console_queue(console));
        // SAFETY: resolver only looks pointers up in the registry.
        assert_eq!(unsafe { resolve_pc_queue(console) }, fake_ptr);
        assert!(!is_console_queue(fake_ptr));
        // SAFETY: unknown pointer passthrough.
        assert_eq!(unsafe { resolve_pc_queue(fake_ptr) }, fake_ptr);

        // SAFETY: `console` is a live wrapper; its vtable is static.
        let vtable = unsafe { *(console as *const *const *const ()) };
        // SAFETY: slot 0 = QueryInterface, slot 2 = Release.
        let qi: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT =
            unsafe { std::mem::transmute(*vtable.add(SLOT_QUERY_INTERFACE)) };
        let release_fn: unsafe extern "system" fn(*mut c_void) -> u32 =
            unsafe { std::mem::transmute(*vtable.add(SLOT_RELEASE)) };

        let mut out: *mut c_void = ptr::null_mut();
        // SAFETY: valid iid/out for QueryInterface.
        let hr = unsafe { qi(console, &raw_guids::IID_ID3D12_COMMAND_QUEUE, &mut out) };
        assert_eq!(hr, S_OK);
        assert_eq!(out, console);

        let unknown_iid = GUID::from_u128(0x1111_2222_3333_4444_5555_6666_7777_8888);
        let mut unknown_out = console;
        // SAFETY: valid iid/out for QueryInterface.
        let hr = unsafe { qi(console, &unknown_iid, &mut unknown_out) };
        assert_eq!(hr, E_NOINTERFACE);
        assert!(unknown_out.is_null());

        // One extra reference came from the successful QueryInterface.
        // SAFETY: `console` is still live (two references).
        assert_eq!(unsafe { release_fn(console) }, 1);
        assert_eq!(fake.release_calls.load(Ordering::Relaxed), 0);
        assert!(is_console_queue(console));

        // SAFETY: last reference; frees wrapper and releases fake PC queue.
        assert_eq!(unsafe { release_fn(console) }, 0);
        assert_eq!(fake.release_calls.load(Ordering::Relaxed), 1);
        assert!(!is_console_queue(console));
        // SAFETY: pointer is no longer registered, so passthrough.
        assert_eq!(unsafe { resolve_pc_queue(console) }, console);
    }
}
