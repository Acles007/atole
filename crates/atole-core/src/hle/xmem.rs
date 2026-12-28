//! `xmem.dll`: console memory, served from host virtual allocations with the
//! UMA watchdog in front of every new reservation.

#![allow(non_snake_case)]
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::ffi::c_void;
use std::mem::size_of;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};

use windows_sys::core::BOOL;
use windows_sys::Win32::Foundation::{ERROR_NOT_ENOUGH_MEMORY, HANDLE};
use windows_sys::Win32::System::Memory::{
    VirtualAlloc, VirtualFree, VirtualQuery, VirtualQueryEx, MEMORY_BASIC_INFORMATION, MEM_COMMIT,
    MEM_RELEASE, MEM_RESERVE, PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE, PAGE_EXECUTE_WRITECOPY,
    PAGE_NOACCESS, PAGE_READONLY, PAGE_READWRITE, PAGE_WRITECOPY,
};
use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

use super::host;
use super::{HleExport, HleModule};
use crate::logging;
use crate::memory::{
    admit_global_allocation_with_kind, admit_global_reservation_with_kind,
    apply_watchdog_decision, check_global_allocation, check_global_reservation,
    is_lazy_commit_range, register_lazy_commit_range, release_global_reservation,
    unregister_lazy_commit_ranges, PAGE_4K,
};

/// Console physical page size used by `XMemAllocatePhysicalPages` and friends.
const PAGE: usize = 64 * 1024;
/// Page numbers count 4 KiB frames, so a 64 KiB page's number is a multiple of 16.
const FRAMES_PER_PAGE: usize = PAGE >> 12;
/// Host protection bits; console GPU-access bits above these are dropped.
const HOST_PROTECTION: u32 = 0x1ff;
/// XMem flags of memory both processors reach (graphics memory).
const GRAPHICS_FLAGS: u64 = 3;
/// Console allocation-kind bit for 2 MiB pages.
const PAGES_2M: u32 = 0x2000_0000;
/// With [`PAGES_2M`]: 64 KiB pages / placeholder flag.
const PAGES_64K_BIT: u32 = 0x40_0000;
/// Console 64 KiB placeholder kind.
const PAGES_64K: u32 = PAGES_2M | PAGES_64K_BIT;
/// Requests at or above this size get a dedicated `stage=xmem_request` log line.
const LARGE_LOG_BYTES: usize = 64 << 20;
/// Host placeholder allocation types (`VirtualAlloc2`).
const MEM_RESERVE_PLACEHOLDER: u32 = 0x0004_0000;
const MEM_REPLACE_PLACEHOLDER: u32 = 0x0000_4000;
const MEM_PRESERVE_PLACEHOLDER: u32 = 0x2;
/// Result/free diagnostic logging is bounded to the first 64 calls per export.
const MAX_RESULT_LOGS: u64 = 64;
/// XMemAlloc/XMemAllocDefault also log any large call in that bounded window,
/// even after the first 32 calls.
const ALLOC_FIRST_CALLS: u64 = 32;
const ALLOC_LARGE_BYTES: usize = 64 * 1024;

static VIRTUAL_ALLOC_RESULT_LOGS: AtomicU64 = AtomicU64::new(0);
static XMEM_ALLOC_RESULT_LOGS: AtomicU64 = AtomicU64::new(0);
static XMEM_ALLOC_DEFAULT_RESULT_LOGS: AtomicU64 = AtomicU64::new(0);
static XMEM_FREE_RESULT_LOGS: AtomicU64 = AtomicU64::new(0);
static XMEM_FREE_DEFAULT_RESULT_LOGS: AtomicU64 = AtomicU64::new(0);

fn log_alloc_null(site: &'static str, kind: u32, bytes: usize, error: u32) {
    logging::warn(format_args!(
        "stage=xmem_alloc_null site={site} kind={kind:#x} bytes={bytes} err={error}"
    ));
}

fn log_physical(op: &'static str, n: usize, address: usize, counter: &AtomicU64) {
    let call = counter.fetch_add(1, Ordering::Relaxed);
    if call < 8 {
        logging::info(format_args!(
            "stage=xmem_physical op={op} n={n} address=0x{address:x}"
        ));
    }
}

fn log_free_result(
    site: &'static str,
    address: usize,
    attributes: u64,
    known: bool,
    reserved: bool,
    counter: &AtomicU64,
) {
    let call = counter.fetch_add(1, Ordering::Relaxed);
    if call < MAX_RESULT_LOGS {
        logging::info(format_args!(
            "stage=xmem_free site={site} address=0x{address:x} attributes=0x{attributes:x} known={known} reserved={reserved}"
        ));
    }
}

/// One live allocation, keyed by the pointer handed to the title.
#[derive(Debug, Clone, Copy)]
struct Allocation {
    base: usize,
    len: usize,
    /// True when this entry was admitted through the reservation watchdog only.
    reserved: bool,
}

fn allocations() -> &'static Mutex<HashMap<usize, Allocation>> {
    static ALLOCATIONS: OnceLock<Mutex<HashMap<usize, Allocation>>> = OnceLock::new();
    ALLOCATIONS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn round_len(size: usize) -> Option<usize> {
    size.max(1).checked_next_multiple_of(PAGE)
}

/// Asks the UMA watchdog about a new allocation or reservation.
///
/// `Ok` proceeds; `TrimCaches` logs the trim boundary and still proceeds;
/// `AbortClean` logs the abort boundary and refuses without crashing.
fn admit(len: usize, site: &'static str, kind: u32, flags: u64, reserve_only: bool) -> bool {
    let decision = if reserve_only {
        check_global_reservation(len)
    } else {
        check_global_allocation(len, None)
    };
    if len >= LARGE_LOG_BYTES {
        let requested_2m = kind & PAGES_2M != 0;
        let requested_64k = kind & PAGES_64K == PAGES_64K;
        logging::info(format_args!(
            "stage=xmem_request site={site} bytes={len} kind={kind:#x} flags={flags:#x} decision={decision:?} reserve_only={reserve_only} p2m={requested_2m} p64k={requested_64k}"
        ));
    }
    apply_watchdog_decision(decision, len, site, kind)
}

/// Tracks a fresh block, or accepts a commit inside an already tracked reservation.
fn register_allocation(base: usize, len: usize, reserved: bool) -> bool {
    let mut map = allocations().lock().unwrap_or_else(|e| e.into_inner());
    if map.contains_key(&base) {
        return false;
    }
    if map
        .values()
        .any(|a| base >= a.base && base < a.base.saturating_add(a.len))
    {
        return true;
    }
    map.insert(
        base,
        Allocation {
            base,
            len,
            reserved,
        },
    );
    true
}

fn xmem_alloc(
    size: usize,
    site: &'static str,
    attributes: u64,
    counter: &AtomicU64,
) -> *mut c_void {
    let kind = MEM_COMMIT | MEM_RESERVE;
    let log_result = |base_out: usize, error: u32| {
        let call = counter.fetch_add(1, Ordering::Relaxed);
        if call < MAX_RESULT_LOGS && (size >= ALLOC_LARGE_BYTES || call < ALLOC_FIRST_CALLS) {
            logging::info(format_args!(
                "stage=xmem_result site={site} size={size} attributes=0x{attributes:x} base_out=0x{base_out:x} err={error}"
            ));
        }
    };
    let Some(len) = round_len(size) else {
        logging::warn(format_args!(
            "xmem: allocation size overflow site={site} size={size}"
        ));
        host::set_last_error(ERROR_NOT_ENOUGH_MEMORY);
        log_alloc_null(site, kind, size, ERROR_NOT_ENOUGH_MEMORY);
        log_result(0, ERROR_NOT_ENOUGH_MEMORY);
        return null_mut();
    };
    if !admit(len, site, kind, attributes, false) {
        host::set_last_error(ERROR_NOT_ENOUGH_MEMORY);
        log_alloc_null(site, kind, len, ERROR_NOT_ENOUGH_MEMORY);
        log_result(0, ERROR_NOT_ENOUGH_MEMORY);
        return null_mut();
    }
    // SAFETY: a null base lets the OS pick fresh pages; `len` is a nonzero 64 KiB multiple committed and reserved read-write for the title.
    let base = unsafe { VirtualAlloc(null(), len, kind, PAGE_READWRITE) };
    if base.is_null() {
        let error = host::get_last_error();
        log_alloc_null(site, kind, len, error);
        log_result(0, error);
        host::set_last_error(error);
        return null_mut();
    }
    if !register_allocation(base as usize, len, false) {
        // SAFETY: `base` was just allocated above and is not tracked in the live registry; releasing it avoids a leak.
        unsafe { VirtualFree(base, 0, MEM_RELEASE) };
        host::set_last_error(ERROR_NOT_ENOUGH_MEMORY);
        log_alloc_null(site, kind, len, ERROR_NOT_ENOUGH_MEMORY);
        log_result(0, ERROR_NOT_ENOUGH_MEMORY);
        return null_mut();
    }
    logging::debug(format_args!(
        "xmem: allocated site={site} base={:#x} bytes={len} kind={kind:#x} flags={attributes:#x}",
        base as usize
    ));
    log_result(base as usize, 0);
    base
}

fn xmem_free(address: *mut c_void, attributes: u64, site: &'static str, counter: &AtomicU64) {
    if address.is_null() {
        log_free_result(site, 0, attributes, false, false, counter);
        return;
    }
    let key = address as usize;
    let removed = {
        let mut map = allocations().lock().unwrap_or_else(|e| e.into_inner());
        map.remove(&key)
    };
    let Some(allocation) = removed else {
        log_free_result(site, key, attributes, false, false, counter);
        logging::warn(format_args!(
            "xmem: ignoring free of unknown block ptr={key:#x}"
        ));
        return;
    };
    log_free_result(site, key, attributes, true, allocation.reserved, counter);
    if allocation.reserved {
        release_global_reservation(allocation.len);
    }
    detach_views_in_range(allocation.base, allocation.len);
    for charged in unregister_lazy_commit_ranges(allocation.base, allocation.len) {
        release_global_reservation(charged);
    }
    // SAFETY: the registry entry is removed exactly once and records a block created by VirtualAlloc at `allocation.base`; MEM_RELEASE with size 0 frees the whole reservation.
    let ok = unsafe { VirtualFree(allocation.base as *mut c_void, 0, MEM_RELEASE) };
    if ok == 0 {
        let error = host::get_last_error();
        logging::warn(format_args!(
            "xmem: VirtualFree failed base={:#x} bytes={} reserved={} error={error}",
            allocation.base, allocation.len, allocation.reserved
        ));
    } else {
        logging::debug(format_args!(
            "xmem: freed base={:#x} bytes={} reserved={}",
            allocation.base, allocation.len, allocation.reserved
        ));
    }
}

type AllocRoutine = unsafe extern "system" fn(usize, u64) -> *mut c_void;
type FreeRoutine = unsafe extern "system" fn(*mut c_void, u64);

/// Reads the title's exported `__XMemAllocationHooks__` table: routine
/// pointers for `XMemAlloc` and `XMemFree` (at `at`, or zero when absent).
fn read_allocation_hooks(at: usize) -> [usize; 2] {
    if at == 0 {
        return [0; 2];
    }
    // SAFETY: `at` is the export address reported by the loader for
    // `__XMemAllocationHooks__`, which is two routine pointers in the title
    // image; `at == 0` is handled above.
    unsafe { (at as *const [usize; 2]).read() }
}

/// The allocation and free routines the title exports as
/// `__XMemAllocationHooks__`. `XMemAlloc`/`XMemFree` call them (the `Default`
/// exports do not), matching the console runtime.
fn allocation_hooks() -> [usize; 2] {
    let Some(base) = super::runtime::main_image() else {
        return [0; 2];
    };
    type HooksCache = OnceLock<Mutex<Option<(usize, [usize; 2])>>>;
    static CACHE: HooksCache = OnceLock::new();
    let mut cached = CACHE
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some((cached_base, hooks)) = *cached {
        if cached_base == base {
            return hooks;
        }
    }
    let at = host::host_get_proc_address(
        base as *mut c_void,
        c"__XMemAllocationHooks__".as_ptr().cast(),
    )
    .map_or(0, |f| f as *const () as usize);
    let hooks = read_allocation_hooks(at);
    logging::info(format_args!(
        "stage=xmem_allocation_hooks found={} alloc=0x{:x} free=0x{:x}",
        u8::from(at != 0),
        hooks[0],
        hooks[1]
    ));
    *cached = Some((base, hooks));
    hooks
}

type RecentHookCall = (u8, usize, u64, u32);

fn recent_hook_calls() -> &'static Mutex<VecDeque<RecentHookCall>> {
    static RECENT: OnceLock<Mutex<VecDeque<RecentHookCall>>> = OnceLock::new();
    RECENT.get_or_init(|| Mutex::new(VecDeque::with_capacity(64)))
}

fn record_hook_call(kind: u8, value: usize, attributes: u64) {
    let tid = unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() };
    let mut ring = recent_hook_calls()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if ring.len() >= 64 {
        ring.pop_front();
    }
    ring.push_back((kind, value, attributes, tid));
}

pub(crate) fn recent_hook_calls_text() -> String {
    let ring = recent_hook_calls()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    ring.iter()
        .map(|&(kind, value, attributes, tid)| {
            let op = match kind {
                1 => "alloc",
                2 => "free",
                _ => "other",
            };
            format!("{op}:0x{value:x}/0x{attributes:x}/t{tid}")
        })
        .collect::<Vec<_>>()
        .join(",")
}

/// The title's general allocator: its `__XMemAllocationHooks__` routine when
/// exported, otherwise our default host allocator. `XMemAllocDefault` never
/// calls the title hooks.
pub extern "system" fn XMemAlloc(size: usize, attributes: u64) -> *mut c_void {
    let [hook, _] = allocation_hooks();
    if hook != 0 {
        record_hook_call(1, size, attributes);
        // SAFETY: the export table stores a routine of this signature.
        let alloc: AllocRoutine = unsafe { std::mem::transmute(hook) };
        // SAFETY: the title's own allocator routine receives its original
        // arguments and is called while the title is mapped.
        return unsafe { alloc(size, attributes) };
    }
    xmem_alloc(size, "XMemAlloc", attributes, &XMEM_ALLOC_RESULT_LOGS)
}

/// See [`XMemAlloc`].
pub extern "system" fn XMemFree(address: *mut c_void, attributes: u64) {
    let [_, hook] = allocation_hooks();
    if hook != 0 {
        record_hook_call(2, address as usize, attributes);
        // SAFETY: the export table stores a routine of this signature.
        let free: FreeRoutine = unsafe { std::mem::transmute(hook) };
        // SAFETY: the title's own free routine receives the original
        // pointer/attributes and is called while the title is mapped.
        unsafe { free(address, attributes) };
        return;
    }
    xmem_free(address, attributes, "XMemFree", &XMEM_FREE_RESULT_LOGS);
}

/// The system allocator behind [`XMemAlloc`].
pub extern "system" fn XMemAllocDefault(size: usize, attributes: u64) -> *mut c_void {
    xmem_alloc(
        size,
        "XMemAllocDefault",
        attributes,
        &XMEM_ALLOC_DEFAULT_RESULT_LOGS,
    )
}

/// Frees what [`XMemAllocDefault`] returned; unknown pointers are ignored.
pub extern "system" fn XMemFreeDefault(address: *mut c_void, attributes: u64) {
    xmem_free(
        address,
        attributes,
        "XMemFreeDefault",
        &XMEM_FREE_DEFAULT_RESULT_LOGS,
    );
}

/// A retail console has no tools memory.
pub extern "system" fn XMemIsToolsMemAvailable() -> BOOL {
    0
}

/// `MEMORY_BASIC_INFORMATION` (the console's first 0x30 bytes are the same),
/// then the XMem flags and tag.
#[repr(C)]
pub struct BasicInformation {
    pub host: MEMORY_BASIC_INFORMATION,
    pub flags: u64,
    pub tag_code: u32,
    pub tag: [u8; 4],
}

/// Console allocation flag bit selecting 32-bit (low 4 GiB) addresses; the
/// other address-bit field (flags bits 12..14) selects 47..40 bits.
const ADDRESS_32BIT: u64 = 4;

/// Address range (inclusive low, inclusive high) the console's XMem flags
/// allow, matching `refs/vodka` `larp-hle/src/modules/xmem.rs::address_range`.
fn address_range(flags: u64) -> (usize, usize) {
    let bits = match (flags & ADDRESS_32BIT, (flags >> 12) & 7) {
        (0, 0) => 40,
        (0, field) => 47 - field,
        _ => return (0, u32::MAX as usize),
    };
    (1usize << 32, (1usize << bits) - 1)
}

/// `VirtualAlloc2` resolved dynamically from kernelbase/kernel32 (placeholders
/// and other extended allocation types are not exposed by `VirtualAlloc`).
/// When `requirements` is `Some((lowest, highest, alignment))` the host is
/// asked to place the allocation inside that console address range.
fn host_virtual_alloc2(
    base: *const c_void,
    size: usize,
    allocation_type: u32,
    protect: u32,
    requirements: Option<(usize, usize, usize)>,
) -> *mut c_void {
    type PfnVirtualAlloc2 = unsafe extern "system" fn(
        HANDLE,
        *const c_void,
        usize,
        u32,
        u32,
        *const windows_sys::Win32::System::Memory::MEM_EXTENDED_PARAMETER,
        u32,
    ) -> *mut c_void;
    static ADDRESS: OnceLock<Option<usize>> = OnceLock::new();
    let address = *ADDRESS.get_or_init(|| {
        host::host_function("kernelbase.dll", "VirtualAlloc2")
            .or_else(|| host::host_function("kernel32.dll", "VirtualAlloc2"))
    });
    let Some(address) = address else {
        host::set_last_error(ERROR_NOT_ENOUGH_MEMORY);
        return null_mut();
    };
    // SAFETY: `address` is `VirtualAlloc2` resolved from System32 and the
    // argument layout matches the documented six-parameter signature plus the
    // optional extended-parameter count.
    let func: PfnVirtualAlloc2 = unsafe { std::mem::transmute(address) };
    let mut req = windows_sys::Win32::System::Memory::MEM_ADDRESS_REQUIREMENTS {
        LowestStartingAddress: null_mut(),
        HighestEndingAddress: null_mut(),
        Alignment: 0,
    };
    let mut param =
        windows_sys::Win32::System::Memory::MEM_EXTENDED_PARAMETER::default();
    let (param_ptr, param_count) = match requirements {
        Some((lowest, highest, alignment)) => {
            req.LowestStartingAddress = lowest as *mut c_void;
            req.HighestEndingAddress = highest as *mut c_void;
            req.Alignment = alignment;
            param.Anonymous1._bitfield =
                windows_sys::Win32::System::Memory::MemExtendedParameterAddressRequirements as u64;
            param.Anonymous2.Pointer = (&raw mut req).cast();
            (&raw const param, 1)
        }
        None => (null(), 0),
    };
    // SAFETY: forwards validated arguments to the OS allocator; `req`/`param`
    // stay alive across the call.
    unsafe {
        func(
            -1isize as HANDLE,
            base,
            size,
            allocation_type,
            protect,
            param_ptr,
            param_count,
        )
    }
}

/// `(base, size, allocation kind, flags, protection)` translated to the host.
pub extern "system" fn XMemVirtualAlloc(
    base: *mut c_void,
    size: usize,
    kind: u32,
    flags: u64,
    protect: u32,
) -> *mut c_void {
    let base_in = base as usize;
    if crate::d3d12_host::trace_device_removal_enabled()
        && (0x7_0000_0000..0xd_0000_0000).contains(&base_in)
    {
        static HIGH_CALLS: AtomicU64 = AtomicU64::new(0);
        if HIGH_CALLS.fetch_add(1, Ordering::Relaxed) < 2048 {
            logging::info(format_args!(
                "stage=xmem_high_call base_in=0x{base_in:x} size=0x{size:x} kind=0x{kind:x} flags=0x{flags:x} protect=0x{protect:x}"
            ));
        }
    }
    let requested_64k = kind & PAGES_64K == PAGES_64K;
    let requested_protect = protect & HOST_PROTECTION;
    let replace_placeholder = kind & MEM_REPLACE_PLACEHOLDER != 0;
    // A reserve-only 64 KiB-page request is a placeholder on the console
    // (VODKA `XMemVirtualAlloc`): physical pages are mapped later with
    // `XMemMapPhysicalPages`, which replaces parts of the placeholder.
    let placeholder_kind = kind & MEM_RESERVE_PLACEHOLDER != 0
        || (requested_64k && kind & MEM_COMMIT == 0);
    let mut alloc_kind = kind
        & (MEM_COMMIT | MEM_RESERVE | MEM_RESERVE_PLACEHOLDER | MEM_REPLACE_PLACEHOLDER);
    let reserve_only = alloc_kind & MEM_COMMIT == 0;
    let host_protect = if reserve_only {
        if requested_protect == 0 || requested_64k || placeholder_kind {
            PAGE_NOACCESS
        } else {
            requested_protect
        }
    } else {
        match requested_protect {
            0 => PAGE_READWRITE,
            p => p,
        }
    };
    if placeholder_kind && !replace_placeholder && reserve_only {
        alloc_kind = MEM_RESERVE | MEM_RESERVE_PLACEHOLDER;
    } else if reserve_only {
        alloc_kind = MEM_RESERVE;
    }
    let log_result = |base_out: usize, error: u32| {
        let call = VIRTUAL_ALLOC_RESULT_LOGS.fetch_add(1, Ordering::Relaxed);
        if call < MAX_RESULT_LOGS {
            logging::info(format_args!(
                "stage=xmem_result site=XMemVirtualAlloc base_in=0x{base_in:x} size={size} kind=0x{kind:x} flags=0x{flags:x} masked_kind=0x{alloc_kind:x} protect=0x{protect:x} host_protect=0x{host_protect:x} base_out=0x{base_out:x} err={error} reserve_only={reserve_only} requested_64k={requested_64k}"
            ));
        }
    };
    // 64 KiB page reservations with MEM_REPLACE_PLACEHOLDER operate on a
    // placeholder the title already split: it stays a placeholder and the
    // physical pages are mapped later by XMemMapPhysicalPages.
    if requested_64k && kind & MEM_COMMIT == 0 && replace_placeholder && !base.is_null() {
        log_result(base as usize, 0);
        return base;
    }
    if size == 0 {
        log_alloc_null("XMemVirtualAlloc", kind, 0, ERROR_NOT_ENOUGH_MEMORY);
        log_result(0, ERROR_NOT_ENOUGH_MEMORY);
        host::set_last_error(ERROR_NOT_ENOUGH_MEMORY);
        return null_mut();
    }
    let Some(len) = round_len(size) else {
        log_alloc_null("XMemVirtualAlloc", kind, size, ERROR_NOT_ENOUGH_MEMORY);
        log_result(0, ERROR_NOT_ENOUGH_MEMORY);
        host::set_last_error(ERROR_NOT_ENOUGH_MEMORY);
        return null_mut();
    };
    if !admit(len, "XMemVirtualAlloc", kind, flags, reserve_only) {
        log_alloc_null("XMemVirtualAlloc", kind, len, ERROR_NOT_ENOUGH_MEMORY);
        log_result(0, ERROR_NOT_ENOUGH_MEMORY);
        host::set_last_error(ERROR_NOT_ENOUGH_MEMORY);
        return null_mut();
    }
    let needs_virtual_alloc2 = alloc_kind & (MEM_RESERVE_PLACEHOLDER | MEM_REPLACE_PLACEHOLDER) != 0;
    if base.is_null() {
        // SAFETY: a null base lets the OS choose fresh pages and the allocation type/protection are masked to host-safe bits.
        let at = if needs_virtual_alloc2 || size >= 64 * 1024 * 1024 {
            let alignment = if kind & (PAGES_2M | PAGES_64K_BIT) == PAGES_2M {
                2 * 1024 * 1024
            } else {
                0
            };
            let (lowest, highest) = address_range(flags);
            host_virtual_alloc2(
                null(),
                len,
                alloc_kind,
                host_protect,
                Some((lowest, highest, alignment)),
            )
        } else {
            // Small allocations also stay within the console's address range.
            let (lowest, highest) = address_range(flags);
            let at = host_virtual_alloc2(
                null(),
                len,
                alloc_kind,
                host_protect,
                Some((lowest, highest, 0)),
            );
            if at.is_null() {
                unsafe { VirtualAlloc(null(), len, alloc_kind, host_protect) }
            } else {
                at
            }
        };
        if at.is_null() {
            let error = host::get_last_error();
            if reserve_only {
                release_global_reservation(len);
            }
            log_alloc_null("XMemVirtualAlloc", kind, len, error);
            log_result(0, error);
            host::set_last_error(error);
            return null_mut();
        }
        if !register_allocation(at as usize, len, reserve_only) {
            // SAFETY: the just-allocated block is untracked and would otherwise leak.
            unsafe { VirtualFree(at, 0, MEM_RELEASE) };
            if reserve_only {
                release_global_reservation(len);
            }
            log_alloc_null("XMemVirtualAlloc", kind, len, ERROR_NOT_ENOUGH_MEMORY);
            log_result(0, ERROR_NOT_ENOUGH_MEMORY);
            host::set_last_error(ERROR_NOT_ENOUGH_MEMORY);
            return null_mut();
        }
        log_result(at as usize, 0);
        return at;
    }
    // A non-null base is assumed to be a reserved placeholder we commit or reserve in place.
    // SAFETY: `base` is supplied by the title, and VirtualAlloc validates address availability rather than dereferencing it.
    let at = if needs_virtual_alloc2 {
        host_virtual_alloc2(base, len, alloc_kind, host_protect, None)
    } else {
        unsafe { VirtualAlloc(base as *const c_void, len, alloc_kind, host_protect) }
    };
    if crate::d3d12_host::trace_device_removal_enabled() {
        static HIGH_LOG: AtomicU64 = AtomicU64::new(0);
        let in_window = |addr: usize| (0x7_0000_0000..0xd_0000_0000).contains(&addr);
        if (in_window(base_in) || in_window(at as usize))
            && HIGH_LOG.fetch_add(1, Ordering::Relaxed) < 1024
        {
            logging::info(format_args!(
                "stage=xmem_high_alloc base_in=0x{base_in:x} request_len=0x{len:x} size=0x{size:x} kind=0x{kind:x} flags=0x{flags:x} alloc_kind=0x{alloc_kind:x} host_protect=0x{host_protect:x} reserve_only={reserve_only} requested_64k={requested_64k} at=0x{:x}",
                at as usize
            ));
        }
    }
    if at.is_null() {
        let error = host::get_last_error();
        if reserve_only {
            release_global_reservation(len);
        }
        log_alloc_null("XMemVirtualAlloc", kind, len, error);
        log_result(0, error);
        host::set_last_error(error);
        return null_mut();
    }
    let tracked = register_allocation(at as usize, len, reserve_only);
    if !tracked && reserve_only {
        release_global_reservation(len);
    }
    log_result(at as usize, 0);
    at
}

/// Queries the host mapping and reports committed pages as graphics memory.
pub extern "system" fn XMemVirtualQuery(
    process: HANDLE,
    address: *const c_void,
    out: *mut BasicInformation,
) -> BOOL {
    if out.is_null() || address.is_null() {
        return 0;
    }
    let size = size_of::<MEMORY_BASIC_INFORMATION>();
    // SAFETY: `out` is checked non-null and the title provides room for the whole structure; VirtualQueryEx writes at most `size` bytes.
    let written = unsafe {
        VirtualQueryEx(
            process,
            address,
            out.cast::<MEMORY_BASIC_INFORMATION>(),
            size,
        )
    };
    if written == 0 {
        return 0;
    }
    let lazy = is_lazy_commit_range(address as usize);
    // SAFETY: VirtualQueryEx succeeded and initialized the leading MEMORY_BASIC_INFORMATION of `out`.
    unsafe {
        let info = &mut *out;
        if lazy && (info.host.State & MEM_COMMIT) == 0 {
            // Lazily mapped pages report the committed/graphics state the
            // console expects even while the host keeps them PAGE_NOACCESS
            // until first touch.
            info.host.State = MEM_COMMIT;
            info.host.Protect = PAGE_READWRITE;
            info.host.AllocationProtect = PAGE_READWRITE;
            info.flags = GRAPHICS_FLAGS;
        } else {
            info.flags = if info.host.State == MEM_COMMIT {
                GRAPHICS_FLAGS
            } else {
                0
            };
        }
        info.tag_code = 0;
        info.tag = [0; 4];
    }
    1
}

/// Physical page numbers handed out by [`XMemAllocatePhysicalPages`].
static NEXT_PAGE: AtomicUsize = AtomicUsize::new(FRAMES_PER_PAGE);
static PHYS_ALLOC_LOG: AtomicU64 = AtomicU64::new(0);
static PHYS_FREE_LOG: AtomicU64 = AtomicU64::new(0);
static PHYS_MAP_LOG: AtomicU64 = AtomicU64::new(0);
static PHYS_SCATTER_LOG: AtomicU64 = AtomicU64::new(0);
static PHYS_SCATTER_CALLS: AtomicU64 = AtomicU64::new(0);
static PHYS_SCATTER_PAGES: AtomicU64 = AtomicU64::new(0);
static PHYS_SCATTER_DEBUG: AtomicU64 = AtomicU64::new(0);
static PHYS_WRITE_CALLS: AtomicU64 = AtomicU64::new(0);
static PHYS_WRITE_PAGES: AtomicU64 = AtomicU64::new(0);
static PHYS_WRITE_BYTES: AtomicU64 = AtomicU64::new(0);

/// One physical page allocated by [`XMemAllocatePhysicalPages`]: the host
/// views showing it (CPU window, GPU pool) and, while no view is live, the
/// bytes written through a `PAGE_DESTINATION` DStorage request.
#[derive(Default)]
struct PhysicalPage {
    views: Vec<usize>,
    backing: Option<Box<[u8]>>,
    has_content: bool,
}

#[derive(Default)]
struct PhysicalState {
    pages: HashMap<usize, PhysicalPage>,
    views: BTreeMap<usize, usize>,
}

fn physical_state() -> &'static Mutex<PhysicalState> {
    static STATE: OnceLock<Mutex<PhysicalState>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(PhysicalState::default()))
}

fn committed_readable(address: usize, len: usize) -> bool {
    let mut info = MEMORY_BASIC_INFORMATION::default();
    // SAFETY: queries the current process address space; `address` is only a lookup key.
    let queried = unsafe {
        VirtualQuery(
            address as *const c_void,
            &mut info,
            size_of::<MEMORY_BASIC_INFORMATION>(),
        )
    };
    if queried == 0 || (info.State & MEM_COMMIT) == 0 {
        return false;
    }
    let protect = info.Protect & 0xff;
    let readable = matches!(
        protect,
        PAGE_READONLY
            | PAGE_READWRITE
            | PAGE_WRITECOPY
            | PAGE_EXECUTE_READ
            | PAGE_EXECUTE_READWRITE
            | PAGE_EXECUTE_WRITECOPY
    );
    readable && len <= info.RegionSize
}

/// Removes a tracked physical-page view at `address`, preserving the last
/// view's bytes in the page backing before it goes away.
fn detach_view_locked(state: &mut PhysicalState, address: usize) {
    let Some(page_number) = state.views.remove(&address) else {
        return;
    };
    let Some(mut page) = state.pages.remove(&page_number) else {
        return;
    };
    page.views.retain(|&view| view != address);
    if page.views.is_empty() && page.has_content && committed_readable(address, PAGE) {
        let backing = page
            .backing
            .get_or_insert_with(|| vec![0u8; PAGE].into_boxed_slice());
        // SAFETY: `address` is a live tracked page view and `committed_readable` verified PAGE readable bytes.
        unsafe { std::ptr::copy_nonoverlapping(address as *const u8, backing.as_mut_ptr(), PAGE) };
    }
    state.pages.insert(page_number, page);
}

/// Associates `address` with physical `page_number`, copying existing bytes
/// (from another view or the backing) so all views show the same content.
fn attach_view_locked(state: &mut PhysicalState, address: usize, page_number: usize) {
    detach_view_locked(state, address);
    let Some(mut page) = state.pages.remove(&page_number) else {
        return;
    };
    let source_view = page
        .views
        .first()
        .copied()
        .filter(|&view| committed_readable(view, PAGE));
    let backing = page.backing.take();
    let mut copied = false;
    if page.has_content && crate::memory::ensure_committed_writable(address, PAGE) {
        if let Some(source) = source_view {
            // SAFETY: `source` is readable for PAGE bytes, `address` was committed writable for PAGE bytes, and both are distinct page-aligned views.
            unsafe { std::ptr::copy_nonoverlapping(source as *const u8, address as *mut u8, PAGE) };
            copied = true;
        } else if let Some(bytes) = backing.as_deref() {
            // SAFETY: `bytes` has PAGE bytes and `address` was committed writable for PAGE bytes.
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), address as *mut u8, PAGE) };
            copied = true;
        }
    }
    if !copied {
        page.backing = backing;
    }
    page.views.push(address);
    state.views.insert(address, page_number);
    state.pages.insert(page_number, page);
}

/// Detaches every physical-page view inside `base..base+len` (used before a
/// reservation is released so no write can touch freed memory).
fn detach_views_in_range(base: usize, len: usize) {
    if base == 0 || len == 0 {
        return;
    }
    let mut state = physical_state()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let end = base.saturating_add(len);
    let addresses: Vec<usize> = state
        .views
        .range(base..end)
        .map(|(&address, _)| address)
        .collect();
    for address in addresses {
        detach_view_locked(&mut state, address);
    }
}

fn page_committed_writable(address: usize) -> bool {
    let mut info = MEMORY_BASIC_INFORMATION::default();
    // SAFETY: queries the current process address space into an owned structure.
    let queried = unsafe {
        VirtualQuery(
            address as *const c_void,
            &mut info,
            size_of::<MEMORY_BASIC_INFORMATION>(),
        )
    };
    if queried == 0 || (info.State & MEM_COMMIT) == 0 {
        return false;
    }
    matches!(
        info.Protect & 0xff,
        PAGE_READWRITE | PAGE_WRITECOPY | PAGE_EXECUTE_READWRITE | PAGE_EXECUTE_WRITECOPY
    )
}

/// Makes `[address, address + pages * 64 KiB)` committed read-write so
/// `CopyPageMappingsBatchX` can map physical-page views into it. The title's
/// GPU window B is a 64 KiB placeholder reservation, so committed ranges that
/// are still placeholders must be split/replaced first.
fn ensure_mapped_destination(address: usize, pages: usize) -> bool {
    let Some(bytes) = pages.checked_mul(PAGE).filter(|&bytes| bytes > 0) else {
        return false;
    };
    if address == 0 {
        return false;
    }
    let mut all_writable = true;
    for i in 0..pages {
        if !page_committed_writable(address.wrapping_add(i * PAGE)) {
            all_writable = false;
            break;
        }
    }
    if all_writable {
        return true;
    }
    if !admit_global_allocation_with_kind(bytes, "CopyPageMappingsBatchX", 0) {
        return false;
    }
    // SAFETY: `address` is the title's reserved window range; isolating the
    // range and replacing it as committed preserves the rest of the placeholder.
    let freed = unsafe {
        VirtualFree(
            address as *mut c_void,
            bytes,
            MEM_RELEASE | MEM_PRESERVE_PLACEHOLDER,
        )
    };
    if freed != 0 {
        let replaced = host_virtual_alloc2(
            address as *const c_void,
            bytes,
            MEM_COMMIT | MEM_RESERVE | MEM_REPLACE_PLACEHOLDER,
            PAGE_READWRITE,
            None,
        );
        if !replaced.is_null() {
            let _ = register_allocation(replaced as usize, bytes, false);
            return true;
        }
    }
    // Mixed ranges (or a non-placeholder reservation): commit page by page.
    for i in 0..pages {
        let page = address.wrapping_add(i * PAGE);
        if page_committed_writable(page) {
            continue;
        }
        // SAFETY: `page` lies inside the title's reserved destination range.
        let _ = unsafe {
            VirtualFree(
                page as *mut c_void,
                PAGE,
                MEM_RELEASE | MEM_PRESERVE_PLACEHOLDER,
            )
        };
        let mut at = host_virtual_alloc2(
            page as *const c_void,
            PAGE,
            MEM_COMMIT | MEM_RESERVE | MEM_REPLACE_PLACEHOLDER,
            PAGE_READWRITE,
            None,
        );
        if at.is_null() {
            // SAFETY: `page` is a previously reserved or free console range;
            // committing it read-write makes the mapped view writable.
            at = unsafe { VirtualAlloc(page as *const c_void, PAGE, MEM_COMMIT, PAGE_READWRITE) };
        }
        if at.is_null() {
            return false;
        }
        let _ = register_allocation(at as usize, PAGE, false);
    }
    true
}

/// Maps the physical pages currently backing the views at `source_address`
/// onto `destination_address` for `pages` 64 KiB pages, copying their bytes
/// through the shared physical-page state (`CopyPageMappingsBatchX`). Returns
/// how many destination pages were mapped.
pub(crate) fn map_physical_pages_from_views(
    source_address: usize,
    destination_address: usize,
    pages: usize,
) -> usize {
    if source_address == 0 || destination_address == 0 || pages == 0 {
        return 0;
    }
    if !ensure_mapped_destination(destination_address, pages) {
        static LOGGED: AtomicBool = AtomicBool::new(false);
        if !LOGGED.swap(true, Ordering::Relaxed) {
            logging::warn(format_args!(
                "stage=console_page_mappings_unwritable dest=0x{destination_address:x} pages={pages}"
            ));
        }
        return 0;
    }
    let mut mapped = 0usize;
    let mut state = physical_state()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    for i in 0..pages {
        let src = source_address.wrapping_add(i * PAGE);
        let Some(&page_number) = state.views.get(&src) else {
            continue;
        };
        let dst = destination_address.wrapping_add(i * PAGE);
        attach_view_locked(&mut state, dst, page_number);
        mapped += 1;
    }
    mapped
}

/// Removes the physical-page views mapped at `address` for `pages` 64 KiB
/// pages (`CopyPageMappingsBatchX` unmap ranges). Later DStorage writes to
/// those physical pages no longer update the unmapped addresses.
pub(crate) fn unmap_physical_page_views(address: usize, pages: usize) -> usize {
    if address == 0 || pages == 0 {
        return 0;
    }
    let mut state = physical_state()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut removed = 0usize;
    for i in 0..pages {
        let dst = address.wrapping_add(i * PAGE);
        if state.views.contains_key(&dst) {
            detach_view_locked(&mut state, dst);
            removed += 1;
        }
    }
    removed
}

/// Writes `data` into the given physical 64 KiB pages starting at
/// `page_offset` bytes into the first page. Every live view of each page is
/// updated, and pages without a view keep the bytes in their backing.
pub(crate) fn write_physical_pages(
    pages: &[usize],
    page_offset: usize,
    data: &[u8],
) -> Result<(), PhysicalWriteError> {
    if data.is_empty() {
        return Ok(());
    }
    let offset = page_offset & (PAGE - 1);
    let total = pages
        .len()
        .checked_mul(PAGE)
        .ok_or(PhysicalWriteError::RangeTooSmall)?;
    if offset
        .checked_add(data.len())
        .is_none_or(|end| end > total)
    {
        return Err(PhysicalWriteError::RangeTooSmall);
    }
    let mut written = 0usize;
    let mut index = 0usize;
    let mut in_page = offset;
    while written < data.len() {
        let Some(&page_number) = pages.get(index) else {
            return Err(PhysicalWriteError::RangeTooSmall);
        };
        let take = (PAGE - in_page).min(data.len() - written);
        write_page_slice(
            page_number,
            in_page,
            &data[written..written + take],
        )?;
        written += take;
        index += 1;
        in_page = 0;
    }
    let calls = PHYS_WRITE_CALLS.fetch_add(1, Ordering::Relaxed) + 1;
    let pages_total = PHYS_WRITE_PAGES.fetch_add(index as u64, Ordering::Relaxed) + index as u64;
    let bytes_total =
        PHYS_WRITE_BYTES.fetch_add(data.len() as u64, Ordering::Relaxed) + data.len() as u64;
    if calls <= 4 || calls.is_multiple_of(64) {
        logging::info(format_args!(
            "stage=xmem_page_write_summary calls={calls} pages={pages_total} bytes={bytes_total} last_bytes={}",
            data.len()
        ));
    }
    Ok(())
}

fn write_page_slice(
    page_number: usize,
    offset: usize,
    bytes: &[u8],
) -> Result<(), PhysicalWriteError> {
    if page_number == 0 {
        return Err(PhysicalWriteError::UnknownPage(0));
    }
    let mut state = physical_state()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let Some(mut page) = state.pages.remove(&page_number) else {
        return Err(PhysicalWriteError::UnknownPage(page_number));
    };
    let mut result = Ok(());
    if page.views.is_empty() {
        let backing = page
            .backing
            .get_or_insert_with(|| vec![0u8; PAGE].into_boxed_slice());
        backing[offset..offset + bytes.len()].copy_from_slice(bytes);
    } else {
        for &view in &page.views {
            if !crate::memory::ensure_committed_writable(view + offset, bytes.len()) {
                result = Err(PhysicalWriteError::NotWritable(view));
                break;
            }
            // SAFETY: `view + offset` was committed writable for `bytes.len()` bytes and lies within the tracked page.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    bytes.as_ptr(),
                    (view + offset) as *mut u8,
                    bytes.len(),
                );
            }
        }
        if result.is_ok() {
            page.backing = None;
        }
    }
    if result.is_ok() {
        page.has_content = true;
    }
    state.pages.insert(page_number, page);
    result
}

pub(crate) fn is_known_physical_page(page_number: usize) -> bool {
    if page_number == 0 {
        return false;
    }
    let state = physical_state()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    state.pages.contains_key(&page_number)
}

/// Failure reason of [`write_physical_pages`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PhysicalWriteError {
    RangeTooSmall,
    UnknownPage(usize),
    NotWritable(usize),
}

impl std::fmt::Display for PhysicalWriteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::RangeTooSmall => write!(f, "range exceeds pages or destination_size"),
            Self::UnknownPage(page) => write!(f, "unknown physical page 0x{page:x}"),
            Self::NotWritable(address) => {
                write!(f, "page view 0x{address:x} is not writable")
            }
        }
    }
}

/// Allocates `count` physical 64 KiB pages and returns their page numbers.
pub extern "system" fn XMemAllocatePhysicalPages(
    _flags: u64,
    count: *mut usize,
    pages: *mut usize,
) -> BOOL {
    let n = if count.is_null() || pages.is_null() {
        0
    } else {
        // SAFETY: `count` is checked non-null and the title passes the count in/out slot.
        unsafe { *count }
    };
    log_physical(
        "XMemAllocatePhysicalPages",
        n,
        pages as usize,
        &PHYS_ALLOC_LOG,
    );
    if count.is_null() || pages.is_null() {
        return 0;
    }
    if n == 0 || n.checked_mul(PAGE).is_none() {
        return 0;
    }
    let mut first = NEXT_PAGE.fetch_add(n * FRAMES_PER_PAGE, Ordering::Relaxed);
    let mut state = physical_state()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    for index in 0..n {
        state.pages.insert(first, PhysicalPage::default());
        // SAFETY: the title provides room for `n` page numbers in `pages`.
        unsafe { pages.add(index).write(first) };
        first = first.wrapping_add(FRAMES_PER_PAGE);
    }
    1
}

/// Releases page numbers from [`XMemAllocatePhysicalPages`]; views already
/// mapped stay readable until the title unmaps them, but are no longer
/// updated by `PAGE_DESTINATION` writes.
pub extern "system" fn XMemFreePhysicalPages(n: usize, pages: *const usize) -> BOOL {
    crate::api_stats::bump(&crate::api_stats::XMEM_FREE);
    log_physical("XMemFreePhysicalPages", n, pages as usize, &PHYS_FREE_LOG);
    if pages.is_null() {
        return 0;
    }
    let numbers: Vec<usize> = (0..n)
        // SAFETY: the title passes `n` page numbers.
        .map(|i| unsafe { *pages.add(i) })
        .collect();
    let mut state = physical_state()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    for number in &numbers {
        state.pages.remove(number);
    }
    state
        .views
        .retain(|_, number| !numbers.contains(number));
    1
}

/// Ranges at or above this size use reserve + commit-on-demand (the ~6.2 GiB
/// title block must not be committed up front). Smaller ranges keep the eager
/// commit path because the GPU/driver may touch them without a CPU fault.
const LAZY_COMMIT_MIN_BYTES: usize = 1 << 30;

#[cfg(test)]
static LAZY_COMMIT_THRESHOLD_OVERRIDE: AtomicUsize = AtomicUsize::new(usize::MAX);

fn lazy_commit_min_bytes() -> usize {
    #[cfg(test)]
    {
        let override_value = LAZY_COMMIT_THRESHOLD_OVERRIDE.load(Ordering::Relaxed);
        if override_value != usize::MAX {
            return override_value;
        }
    }
    LAZY_COMMIT_MIN_BYTES
}

#[cfg(test)]
struct LazyCommitThresholdGuard;

#[cfg(test)]
impl Drop for LazyCommitThresholdGuard {
    fn drop(&mut self) {
        LAZY_COMMIT_THRESHOLD_OVERRIDE.store(usize::MAX, Ordering::Relaxed);
    }
}

#[cfg(test)]
fn set_lazy_commit_threshold_for_test(bytes: usize) -> LazyCommitThresholdGuard {
    LAZY_COMMIT_THRESHOLD_OVERRIDE.store(bytes, Ordering::Relaxed);
    LazyCommitThresholdGuard
}

/// Records (or clears, with null `pages`) the physical views mapped by
/// [`XMemMapPhysicalPages`] at `address`.
fn track_mapping(address: usize, n: usize, pages: *const usize) {
    let mut state = physical_state()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    for i in 0..n {
        detach_view_locked(&mut state, address + i * PAGE);
    }
    if pages.is_null() || n == 0 {
        return;
    }
    // SAFETY: the caller verified `pages` is non-null and the title passes `n` page numbers.
    let numbers = unsafe { std::slice::from_raw_parts(pages, n) };
    for (i, &page_number) in numbers.iter().enumerate() {
        if page_number == 0 {
            continue;
        }
        if state.pages.contains_key(&page_number) {
            attach_view_locked(&mut state, address + i * PAGE, page_number);
        } else {
            static UNKNOWN_LOGS: AtomicU64 = AtomicU64::new(0);
            if UNKNOWN_LOGS.fetch_add(1, Ordering::Relaxed) < 8 {
                logging::debug(format_args!(
                    "stage=xmem_map_unknown_page page=0x{page_number:x} addr=0x{:x}",
                    address + i * PAGE
                ));
            }
        }
    }
}

/// Maps physical pages at `address`. Large ranges (>= 1 GiB) are reserved
/// immediately and each page is committed read-write on demand through the VEH
/// or an explicit GPU resource commit, so the ~6.2 GiB title block does not
/// commit its whole size up front. Smaller ranges commit eagerly with watchdog
/// admission.
pub extern "system" fn XMemMapPhysicalPages(
    address: *mut c_void,
    n: usize,
    pages: *const usize,
) -> *mut c_void {
    crate::api_stats::bump(&crate::api_stats::XMEM_MAP);
    log_physical("XMemMapPhysicalPages", n, address as usize, &PHYS_MAP_LOG);
    if address.is_null() {
        return null_mut();
    }
    let Some(bytes) = n.max(1).checked_mul(PAGE) else {
        return null_mut();
    };
    let mut info = MEMORY_BASIC_INFORMATION::default();
    // SAFETY: queries the current process address space into an owned sized structure; `address` is only a query key.
    let queried = unsafe {
        VirtualQuery(
            address as *const c_void,
            &mut info,
            size_of::<MEMORY_BASIC_INFORMATION>(),
        )
    };
    let start = address as usize;
    if crate::d3d12_host::trace_device_removal_enabled()
        && (0x7_0000_0000..0xd_0000_0000).contains(&start)
    {
        static WINDOW_B_LOGS: AtomicU64 = AtomicU64::new(0);
        if WINDOW_B_LOGS.fetch_add(1, Ordering::Relaxed) < 16 {
            logging::info(format_args!(
                "stage=xmem_map_window_b address=0x{start:x} n={n} pages_null={}",
                pages.is_null()
            ));
        }
    }
    let Some(end) = start.checked_add(bytes) else {
        return null_mut();
    };
    let region_base = info.BaseAddress as usize;
    let region_end = region_base.saturating_add(info.RegionSize);
    let first_committed = queried != 0 && (info.State & MEM_COMMIT) != 0;
    // A query only describes the page's containing region. The mapped range
    // spans `n` pages, and a previous call may have committed only a prefix
    // (for example one page of a multi-page request). Require the first
    // region to cover the whole range before taking the already-committed
    // fast path; otherwise commit the missing tail in place.
    let committed = first_committed && region_base <= start && region_end >= end;
    if committed || pages.is_null() || is_lazy_commit_range(start) {
        track_mapping(start, n, pages);
        return address;
    }
    if first_committed {
        // Mixed committed/reserved range: keep the committed prefix intact and
        // commit only the missing pages so the title can write the whole
        // mapped block (decompressors write across page boundaries).
        let mut cur = start;
        while cur < end {
            let mut region = MEMORY_BASIC_INFORMATION::default();
            // SAFETY: queries the current process address space into an owned
            // sized structure; `cur` is only a query key.
            let q = unsafe {
                VirtualQuery(
                    cur as *const c_void,
                    &mut region,
                    size_of::<MEMORY_BASIC_INFORMATION>(),
                )
            };
            if q == 0 {
                return null_mut();
            }
            let base = region.BaseAddress as usize;
            let Some(region_end) = base.checked_add(region.RegionSize) else {
                return null_mut();
            };
            if region.RegionSize == 0 || region_end <= cur {
                return null_mut();
            }
            if (region.State & MEM_COMMIT) != 0 {
                cur = region_end.min(end);
                continue;
            }
            let span = region_end.min(end) - cur;
            if !admit_global_allocation_with_kind(span, "XMemMapPhysicalPages", 0) {
                return null_mut();
            }
            // SAFETY: `cur..cur+span` lies in a live reservation and is not
            // committed; committing read-write makes the mapped pages writable.
            let mut at = unsafe {
                VirtualAlloc(cur as *const c_void, span, MEM_COMMIT, PAGE_READWRITE)
            };
            if at.is_null() {
                // A 64 KiB placeholder must be replaced rather than committed.
                at = host_virtual_alloc2(
                    cur as *const c_void,
                    span,
                    MEM_COMMIT | MEM_REPLACE_PLACEHOLDER,
                    PAGE_READWRITE,
                    None,
                );
            }
            if at.is_null() {
                return null_mut();
            }
            let _ = register_allocation(at as usize, span, false);
            cur += span;
        }
        track_mapping(start, n, pages);
        return address;
    }
    let requested = address as *const c_void;
    if bytes < lazy_commit_min_bytes() {
        if !admit_global_allocation_with_kind(bytes, "XMemMapPhysicalPages", 0) {
            return null_mut();
        }
        // SAFETY: `address` is the title's placeholder reservation; freeing
        // only the requested subrange with MEM_PRESERVE_PLACEHOLDER isolates it.
        let _ = unsafe { VirtualFree(address, bytes, MEM_RELEASE | MEM_PRESERVE_PLACEHOLDER) };
        let replaced = host_virtual_alloc2(
            requested,
            bytes,
            MEM_COMMIT | MEM_RESERVE | MEM_REPLACE_PLACEHOLDER,
            PAGE_READWRITE,
            None,
        );
        if !replaced.is_null() {
            let _ = register_allocation(replaced as usize, bytes, false);
            track_mapping(address as usize, n, pages);
            return address;
        }
        // SAFETY: `requested` is a previously reserved range supplied by the
        // title; committing read-write makes it accessible.
        let at = unsafe { VirtualAlloc(requested, bytes, MEM_COMMIT, PAGE_READWRITE) };
        if !at.is_null() {
            let _ = register_allocation(at as usize, bytes, false);
            track_mapping(address as usize, n, pages);
            return address;
        }
        // SAFETY: fallback reserves and commits the fixed range if it is free.
        let at =
            unsafe { VirtualAlloc(requested, bytes, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE) };
        if !at.is_null() {
            let _ = register_allocation(at as usize, bytes, false);
            track_mapping(address as usize, n, pages);
            return address;
        }
        return null_mut();
    }
    // Reserve-only admission: the commit charge is checked per page by the VEH
    // when the title first touches each page.
    if !admit_global_reservation_with_kind(bytes, "XMemMapPhysicalPages", 0) {
        return null_mut();
    }
    let charge_bytes = bytes;

    // Placeholder-backed reservation: isolate [address, address + bytes) with
    // MEM_PRESERVE_PLACEHOLDER, then replace that placeholder with a reserved
    // (not committed) PAGE_NOACCESS range that the VEH commits lazily.
    // SAFETY: `address` is the title's placeholder reservation; releasing the
    // subrange with MEM_PRESERVE_PLACEHOLDER keeps the rest intact.
    let _ = unsafe { VirtualFree(address, bytes, MEM_RELEASE | MEM_PRESERVE_PLACEHOLDER) };
    let replaced = host_virtual_alloc2(
        requested,
        bytes,
        MEM_RESERVE | MEM_REPLACE_PLACEHOLDER,
        PAGE_NOACCESS,
        None,
    );
    let (reserved_base, created_new_reservation) = if !replaced.is_null() {
        (replaced as usize, true)
    } else {
        // The title may have reserved this range already (for example via
        // XMemVirtualAlloc with MEM_RESERVE); reuse that reservation instead of
        // reserving over it.
        let mut existing = MEMORY_BASIC_INFORMATION::default();
        // SAFETY: queries the current process address space into an owned sized structure; `requested` is only a query key.
        let existing_written = unsafe {
            VirtualQuery(
                requested,
                &mut existing,
                size_of::<MEMORY_BASIC_INFORMATION>(),
            )
        };
        let address_addr = address as usize;
        let requested_end = address_addr.checked_add(bytes);
        if existing_written != 0
            && (existing.State & MEM_RESERVE) != 0
            && (existing.State & MEM_COMMIT) == 0
            && (existing.BaseAddress as usize) <= address_addr
            && requested_end.is_some_and(|requested_end| {
                (existing.BaseAddress as usize)
                    .checked_add(existing.RegionSize)
                    .is_some_and(|region_end| region_end >= requested_end)
            })
        {
            (address as usize, false)
        } else {
            // SAFETY: `requested` is supplied by the title, and VirtualAlloc
            // validates it instead of dereferencing; only MEM_RESERVE is
            // requested here on a free (split or unreserved) range.
            let at = unsafe { VirtualAlloc(requested, bytes, MEM_RESERVE, PAGE_NOACCESS) };
            if at.is_null() {
                release_global_reservation(charge_bytes);
                return null_mut();
            }
            (at as usize, true)
        }
    };
    let lazy_page_size = if reserved_base.is_multiple_of(PAGE) {
        PAGE
    } else {
        PAGE_4K
    };
    if register_lazy_commit_range(reserved_base, bytes, lazy_page_size, charge_bytes).is_err() {
        if created_new_reservation {
            // SAFETY: `reserved_base` was just created above as a reserved
            // range and is not tracked in any registry, so release it.
            let _ = unsafe { VirtualFree(reserved_base as *mut c_void, 0, MEM_RELEASE) };
        }
        release_global_reservation(charge_bytes);
        return null_mut();
    }
    let _ = register_allocation(reserved_base, bytes, false);
    track_mapping(address as usize, n, pages);
    address
}

/// Scatters physical pages: commits each page address so the title can access
/// the mapped memory. Runs of contiguous mapped pages go through
/// [`XMemMapPhysicalPages`]; null `pages` or a zero page number is treated as
/// unmapped/no-op.
pub extern "system" fn XMemMapPhysicalPagesScatter(
    addresses: *const *mut c_void,
    n: usize,
    pages: *const usize,
) -> BOOL {
    crate::api_stats::bump(&crate::api_stats::XMEM_SCATTER);
    log_physical(
        "XMemMapPhysicalPagesScatter",
        n,
        addresses as usize,
        &PHYS_SCATTER_LOG,
    );
    let scatter_ordinal = PHYS_SCATTER_DEBUG.fetch_add(1, Ordering::Relaxed);
    if scatter_ordinal < 16 {
        logging::debug(format_args!(
            "stage=xmem_physical_scatter ord={scatter_ordinal} n={n} addresses=0x{:x} pages=0x{:x}",
            addresses as usize, pages as usize
        ));
    }
    if addresses.is_null() || n == 0 {
        return 0;
    }
    // SAFETY: the title passes `n` readable addresses and, when non-null, `n`
    // readable page numbers.
    let addrs = unsafe { std::slice::from_raw_parts(addresses, n) };
    let page_at = |i: usize| -> usize {
        if pages.is_null() {
            0
        } else {
            // SAFETY: `i < n` and pages was provided for n entries.
            unsafe { *pages.add(i) }
        }
    };
    let mut i = 0usize;
    while i < n {
        if page_at(i) == 0 {
            i += 1;
            continue;
        }
        let base = addrs[i] as usize;
        if base == 0 {
            return 0;
        }
        let mut run = 1usize;
        while i + run < n
            && page_at(i + run) != 0
            && addrs[i + run] as usize == base + run * PAGE
        {
            run += 1;
        }
        let mapped = XMemMapPhysicalPages(
            addrs[i],
            run,
            if pages.is_null() {
                std::ptr::null()
            } else {
                // SAFETY: `i < n`; run stays within n.
                unsafe { pages.add(i) }
            },
        );
        if mapped.is_null() {
            // A run at/above the lazy threshold must stay lazy: decomposing it
            // into per-page eager calls would bypass the reservation admission
            // that just refused it.
            if run
                .checked_mul(PAGE)
                .is_none_or(|bytes| bytes >= lazy_commit_min_bytes())
            {
                return 0;
            }
            // Retry page by page in case a mixed placeholder region failed as
            // one small range.
            for k in 0..run {
                // SAFETY: `i + k < n`; pages has n entries when non-null.
                let one = XMemMapPhysicalPages(addrs[i + k], 1, unsafe { pages.add(i + k) });
                if one.is_null() {
                    return 0;
                }
            }
        }
        i += run;
    }
    let calls = PHYS_SCATTER_CALLS.fetch_add(1, Ordering::Relaxed) + 1;
    let pages_total = PHYS_SCATTER_PAGES.fetch_add(n as u64, Ordering::Relaxed) + n as u64;
    if calls == 1 || calls.is_multiple_of(256) {
        logging::info(format_args!(
            "stage=xmem_scatter_summary calls={calls} pages={pages_total} last_n={n}"
        ));
    }
    1
}

/// Working-set statistics structure shared with the title.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WorkingSet {
    pub title_limit: usize,
    pub title_used: usize,
    pub tools_limit: usize,
    pub tools_used: usize,
    pub stack_used: u32,
    pub physical_pages: u32,
    pub gpu_optimal_limit: usize,
    pub gpu_optimal_used: usize,
    pub tools_gpu_optimal_limit: usize,
    pub tools_gpu_optimal_used: usize,
    pub kernel_pool_used: u32,
    pub kernel_pool_limit: u32,
}

/// Returns this process's pseudo-handle.
fn current_process() -> HANDLE {
    // SAFETY: GetCurrentProcess takes no pointers and just returns the calling process pseudo-handle.
    unsafe { GetCurrentProcess() }
}

const GIB: usize = 1 << 30;
const MIB: usize = 1 << 20;
/// Series X memory profile (`refs/vodka` `larp-gpu::console::Console::SeriesX`):
/// 10 GiB of GPU-optimal memory and 3.5 GiB of standard memory.
const SERIES_X_GPU_OPTIMAL: usize = 10 * GIB;
const SERIES_X_STANDARD: usize = 7 * GIB / 2;
static TRANSFERRED: AtomicUsize = AtomicUsize::new(0);
static WORKING_SET_LOGS: AtomicU64 = AtomicU64::new(0);

/// Fills the title's budget and the process's commit usage.
pub extern "system" fn XMemGetWorkingSetStatistics(which: u32, out: *mut WorkingSet) -> BOOL {
    if out.is_null() {
        return 0;
    }
    let mut counters = PROCESS_MEMORY_COUNTERS {
        cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        ..Default::default()
    };
    // SAFETY: queries our own process pseudo-handle into a correctly sized structure owned by this frame.
    unsafe { K32GetProcessMemoryInfo(current_process(), &mut counters, counters.cb) };
    let transferred = TRANSFERRED.load(Ordering::Relaxed);
    let gpu_optimal = SERIES_X_GPU_OPTIMAL;
    let standard = SERIES_X_STANDARD;
    let stats = WorkingSet {
        title_limit: gpu_optimal
            .saturating_add(standard)
            .saturating_sub(transferred),
        title_used: counters.PagefileUsage,
        gpu_optimal_limit: gpu_optimal,
        ..Default::default()
    };
    let asked = WORKING_SET_LOGS.fetch_add(1, Ordering::Relaxed);
    if asked < 8 || asked.is_multiple_of(1024) {
        logging::debug(format_args!(
            "stage=xmem_working_set which=0x{which:x} limit_mb={} used_mb={} gpu_optimal_limit_mb={} transferred_mb={}",
            stats.title_limit >> 20,
            stats.title_used >> 20,
            stats.gpu_optimal_limit >> 20,
            transferred >> 20
        ));
    }
    // SAFETY: `out` is checked non-null and the title provides room for the whole WorkingSet.
    unsafe { out.write(stats) };
    1
}

/// Hands title memory (standard, in 2 MiB pages) to the system; other
/// transfers involve tools memory, which a retail console has none of.
pub extern "system" fn XMemTransferMemory(kind: u32, size: usize) -> BOOL {
    const TITLE_TO_SYSTEM: u32 = 0;
    if size == 0 {
        return 1;
    }
    let Some(size) = size.checked_next_multiple_of(2 * MIB) else {
        return 0;
    };
    let mut moved = false;
    if kind == TITLE_TO_SYSTEM {
        let mut current = TRANSFERRED.load(Ordering::Relaxed);
        while let Some(next) = current
            .checked_add(size)
            .filter(|&t| t <= SERIES_X_STANDARD)
        {
            match TRANSFERRED.compare_exchange_weak(
                current,
                next,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    moved = true;
                    break;
                }
                Err(actual) => current = actual,
            }
        }
    }
    if moved {
        logging::debug(format_args!(
            "stage=xmem_transfer kind={kind} bytes={size} transferred_mb={}",
            TRANSFERRED.load(Ordering::Relaxed) >> 20
        ));
    }
    moved.into()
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
        name: "xmem",
        dlls: &["xmem.dll"],
        exports: vec![
            export!(XMemAlloc),
            export!(XMemFree),
            export!(XMemAllocDefault),
            export!(XMemFreeDefault),
            export!(XMemIsToolsMemAvailable),
            export!(XMemAllocatePhysicalPages),
            export!(XMemFreePhysicalPages),
            export!(XMemMapPhysicalPages),
            export!(XMemMapPhysicalPagesScatter),
            export!(XMemVirtualAlloc),
            export!(XMemVirtualQuery),
            export!(XMemGetWorkingSetStatistics),
            export!(XMemTransferMemory),
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn is_tracked(ptr: *mut c_void) -> bool {
        allocations()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&(ptr as usize))
    }

    #[test]
    fn allocation_hook_table_reads_two_routine_pointers_and_handles_absent_export() {
        let table = [0x1234usize, 0x5678usize];
        assert_eq!(
            read_allocation_hooks(table.as_ptr() as usize),
            [0x1234, 0x5678]
        );
        assert_eq!(read_allocation_hooks(0), [0, 0]);
    }

    #[test]
    fn allocate_free_roundtrip_and_double_free_is_ignored() {
        let _guard = crate::hle::test_support::lock_globals();
        let ptr = XMemAlloc(1, 0);
        assert!(!ptr.is_null());
        assert_eq!(ptr as usize % PAGE, 0);
        assert!(is_tracked(ptr));
        XMemFree(ptr, 0);
        assert!(!is_tracked(ptr));
        // A second free of the same (now stale) address must be ignored safely.
        XMemFree(ptr, 0);

        let default = XMemAllocDefault(0, 0);
        assert!(!default.is_null());
        assert_eq!(default as usize % PAGE, 0);
        XMemFreeDefault(default, 0);
        assert!(!is_tracked(default));
    }

    #[test]
    fn virtual_alloc_query_and_free() {
        let _guard = crate::hle::test_support::lock_globals();
        let ptr = XMemVirtualAlloc(null_mut(), 4096, MEM_RESERVE | MEM_COMMIT, 0, 0);
        assert!(!ptr.is_null());
        assert!(is_tracked(ptr));

        let mut info = BasicInformation {
            host: MEMORY_BASIC_INFORMATION::default(),
            flags: 0,
            tag_code: 1,
            tag: [1; 4],
        };
        let ok = XMemVirtualQuery(current_process(), ptr as *const c_void, &mut info);
        assert_eq!(ok, 1);
        assert_eq!(info.host.State & MEM_COMMIT, MEM_COMMIT);
        assert_eq!(info.flags, GRAPHICS_FLAGS);
        assert_eq!(info.tag_code, 0);
        assert_eq!(info.tag, [0; 4]);

        assert!(XMemVirtualAlloc(null_mut(), 0, MEM_COMMIT, 0, 0).is_null());
        XMemFree(ptr, 0);
        assert!(!is_tracked(ptr));
    }

    #[test]
    fn reserve_only_virtual_alloc_is_tracked_and_freeable() {
        let _guard = crate::hle::test_support::lock_globals();
        let len = 64 << 20;
        let ptr = XMemVirtualAlloc(null_mut(), len, MEM_RESERVE, 0, 0);
        assert!(!ptr.is_null());
        assert_eq!(ptr as usize % PAGE, 0);
        {
            let map = allocations().lock().unwrap_or_else(|e| e.into_inner());
            let entry = map.get(&(ptr as usize)).expect("reservation is tracked");
            assert!(entry.reserved);
            assert!(entry.len >= len);
        }

        let mut info = BasicInformation {
            host: MEMORY_BASIC_INFORMATION::default(),
            flags: 9,
            tag_code: 1,
            tag: [1; 4],
        };
        let ok = XMemVirtualQuery(current_process(), ptr as *const c_void, &mut info);
        assert_eq!(ok, 1);
        assert_eq!(info.host.State & MEM_RESERVE, MEM_RESERVE);
        assert_eq!(info.host.State & MEM_COMMIT, 0);
        assert_eq!(info.flags, 0);

        XMemFree(ptr, 0);
        assert!(!is_tracked(ptr));
        XMemFree(ptr, 0);
    }

    #[test]
    fn console_64k_commit_request_is_committed_and_writable() {
        let _guard = crate::hle::test_support::lock_globals();
        let len = 2 << 20;
        let ptr = XMemVirtualAlloc(null_mut(), len, MEM_COMMIT | PAGES_64K, 0, 0);
        assert!(!ptr.is_null());
        {
            let map = allocations().lock().unwrap_or_else(|e| e.into_inner());
            let entry = map
                .get(&(ptr as usize))
                .expect("committed 64K allocation is tracked");
            assert!(!entry.reserved);
        }
        let mut info = BasicInformation {
            host: MEMORY_BASIC_INFORMATION::default(),
            flags: 9,
            tag_code: 1,
            tag: [1; 4],
        };
        let ok = XMemVirtualQuery(current_process(), ptr as *const c_void, &mut info);
        assert_eq!(ok, 1);
        assert_eq!(info.host.State & MEM_COMMIT, MEM_COMMIT);
        assert_eq!(info.flags, GRAPHICS_FLAGS);
        // SAFETY: the allocation is tracked, live, and committed read-write for `len` bytes, so base+0x10 is valid to write and read back.
        unsafe {
            *ptr.cast::<u8>().add(0x10) = 0x5a;
            assert_eq!(*ptr.cast::<u8>().add(0x10), 0x5a);
        }
        XMemFree(ptr, 0);
        assert!(!is_tracked(ptr));
    }

    #[test]
    fn console_64k_reserve_only_is_page_noaccess() {
        let _guard = crate::hle::test_support::lock_globals();
        let len = 2 << 20;
        let ptr = XMemVirtualAlloc(null_mut(), len, MEM_RESERVE | PAGES_64K, 0, 0);
        assert!(!ptr.is_null());
        {
            let map = allocations().lock().unwrap_or_else(|e| e.into_inner());
            let entry = map
                .get(&(ptr as usize))
                .expect("reserve-only 64K placeholder is tracked");
            assert!(entry.reserved);
        }
        let mut info = BasicInformation {
            host: MEMORY_BASIC_INFORMATION::default(),
            flags: 9,
            tag_code: 1,
            tag: [1; 4],
        };
        let ok = XMemVirtualQuery(current_process(), ptr as *const c_void, &mut info);
        assert_eq!(ok, 1);
        assert_eq!(info.host.State & MEM_RESERVE, MEM_RESERVE);
        assert_eq!(info.host.State & MEM_COMMIT, 0);
        // Reserved-only pages report Protect 0 from VirtualQuery until committed;
        // the allocation itself was requested with PAGE_NOACCESS.
        assert_eq!(info.host.Protect, 0);
        XMemFree(ptr, 0);
        assert!(!is_tracked(ptr));
    }

    #[test]
    fn physical_pages_and_working_set_stubs_are_safe() {
        assert_eq!(XMemIsToolsMemAvailable(), 0);
        assert_eq!(XMemTransferMemory(0, 0), 1);
        assert_eq!(XMemTransferMemory(1, 2 * MIB), 0);

        let mut count = 2usize;
        let mut pages = [0usize; 2];
        assert_eq!(
            XMemAllocatePhysicalPages(0, &mut count, pages.as_mut_ptr()),
            1
        );
        assert_ne!(pages[0], 0);
        assert_eq!(pages[0] % FRAMES_PER_PAGE, 0);
        assert_eq!(pages[1], pages[0] + FRAMES_PER_PAGE);
        assert_eq!(XMemFreePhysicalPages(2, pages.as_ptr()), 1);
        assert_eq!(XMemFreePhysicalPages(0, std::ptr::null()), 0);
        assert_eq!(
            XMemAllocatePhysicalPages(0, std::ptr::null_mut(), pages.as_mut_ptr()),
            0
        );

        let mut ws = WorkingSet::default();
        assert_eq!(XMemGetWorkingSetStatistics(0, &mut ws), 1);
        assert_eq!(
            ws.title_limit,
            SERIES_X_GPU_OPTIMAL + SERIES_X_STANDARD - TRANSFERRED.load(Ordering::Relaxed)
        );
        assert_eq!(ws.gpu_optimal_limit, SERIES_X_GPU_OPTIMAL);
        assert!(ws.title_used > 0);
        assert_eq!(XMemGetWorkingSetStatistics(0, std::ptr::null_mut()), 0);

        assert!(XMemMapPhysicalPages(null_mut(), 1, std::ptr::null()).is_null());
        let addrs = [null_mut::<c_void>()];
        assert_eq!(
            XMemMapPhysicalPagesScatter(addrs.as_ptr(), addrs.len(), std::ptr::null()),
            1
        );
        assert_eq!(
            XMemMapPhysicalPagesScatter(std::ptr::null(), 0, std::ptr::null()),
            0
        );
    }

    fn host_query(address: *const c_void) -> MEMORY_BASIC_INFORMATION {
        let mut info = MEMORY_BASIC_INFORMATION::default();
        // SAFETY: queries the current process address space into an owned,
        // correctly sized structure; `address` is only a query key.
        let written = unsafe {
            VirtualQuery(address, &mut info, size_of::<MEMORY_BASIC_INFORMATION>())
        };
        assert_eq!(written, size_of::<MEMORY_BASIC_INFORMATION>());
        info
    }

    #[test]
    fn map_physical_pages_commits_lazily_on_first_access_and_free_clears_ranges() {
        let _guard = crate::hle::test_support::lock_globals();
        let _threshold = set_lazy_commit_threshold_for_test(0);
        let len = 2 * PAGE;
        let ptr = XMemVirtualAlloc(null_mut(), len, MEM_RESERVE, 0, 0);
        assert!(!ptr.is_null());
        assert!(is_tracked(ptr));
        let pages = [FRAMES_PER_PAGE, 2 * FRAMES_PER_PAGE];
        assert_eq!(XMemMapPhysicalPages(ptr, 2, pages.as_ptr()), ptr);
        assert_eq!(crate::memory::lazy_commit_range_count(), 1);

        let base = ptr.cast::<u8>();
        let before = host_query(base.cast());
        assert_eq!(before.State & MEM_RESERVE, MEM_RESERVE);
        assert_eq!(before.State & MEM_COMMIT, 0);
        assert!(
            before.Protect == PAGE_NOACCESS || before.Protect == 0,
            "reserved lazy page protect was {:#x}",
            before.Protect
        );

        let mut view = BasicInformation {
            host: MEMORY_BASIC_INFORMATION::default(),
            flags: 0,
            tag_code: 1,
            tag: [1; 4],
        };
        assert_eq!(
            XMemVirtualQuery(current_process(), ptr as *const c_void, &mut view),
            1
        );
        assert_eq!(view.host.State & MEM_COMMIT, MEM_COMMIT);
        assert_eq!(view.flags, GRAPHICS_FLAGS);

        // SAFETY: the first page lies in the live reserved range and the VEH
        // commits it read-write on this first access.
        unsafe { base.add(0x10).write_volatile(0x5a) };
        // SAFETY: the page was committed by the handler above.
        assert_eq!(unsafe { base.add(0x10).read_volatile() }, 0x5a);

        let first = host_query(base.cast());
        assert_eq!(first.State & MEM_COMMIT, MEM_COMMIT);
        assert_eq!(first.Protect, PAGE_READWRITE);
        // SAFETY: the second page is one 64 KiB page past the tracked base.
        let second = host_query(unsafe { base.add(PAGE) }.cast());
        assert_eq!(second.State & MEM_RESERVE, MEM_RESERVE);
        assert_eq!(second.State & MEM_COMMIT, 0);

        XMemFree(ptr, 0);
        assert!(!is_tracked(ptr));
        assert_eq!(crate::memory::lazy_commit_range_count(), 0);
    }

    #[test]
    fn map_physical_pages_admission_denial_returns_null_and_keeps_reservation() {
        let _guard = crate::hle::test_support::lock_globals();
        let _threshold = set_lazy_commit_threshold_for_test(0);
        let len = PAGE;
        let ptr = XMemVirtualAlloc(null_mut(), len, MEM_RESERVE, 0, 0);
        assert!(!ptr.is_null());
        let pages = [FRAMES_PER_PAGE];
        {
            let _deny = crate::memory::deny_global_watchdog_for_test();
            assert!(XMemMapPhysicalPages(ptr, 1, pages.as_ptr()).is_null());
            let addrs = [ptr];
            assert_eq!(
                XMemMapPhysicalPagesScatter(addrs.as_ptr(), 1, pages.as_ptr()),
                0
            );
        }
        assert_eq!(crate::memory::lazy_commit_range_count(), 0);
        let state = host_query(ptr.cast());
        assert_eq!(state.State & MEM_RESERVE, MEM_RESERVE);
        assert_eq!(state.State & MEM_COMMIT, 0);

        assert_eq!(XMemMapPhysicalPages(ptr, 1, pages.as_ptr()), ptr);
        assert_eq!(crate::memory::lazy_commit_range_count(), 1);
        XMemFree(ptr, 0);
        assert_eq!(crate::memory::lazy_commit_range_count(), 0);
    }

    #[test]
    fn map_destination_commits_placeholder_window_pages() {
        let _guard = crate::hle::test_support::lock_globals();
        let len = 2 * PAGE;
        let base = XMemVirtualAlloc(
            null_mut(),
            len,
            MEM_RESERVE | PAGES_2M | PAGES_64K_BIT,
            0x21,
            PAGE_READWRITE,
        );
        assert!(!base.is_null());
        assert!(ensure_mapped_destination(base as usize, 2));
        for page in 0..2 {
            let at = unsafe { base.cast::<u8>().add(page * PAGE) };
            assert_eq!(host_query(at.cast()).State & MEM_COMMIT, MEM_COMMIT);
            assert!(page_committed_writable(at as usize));
            // SAFETY: the destination was just committed writable.
            unsafe { at.write_volatile(0x5a) };
        }
        XMemFree(base, 0);
        assert!(!is_tracked(base));
    }

    #[test]
    fn map_physical_pages_commits_tail_when_prefix_is_already_committed() {
        let _guard = crate::hle::test_support::lock_globals();
        let len = 4 * PAGE;
        let ptr = XMemVirtualAlloc(null_mut(), len, MEM_RESERVE, 0, 0);
        assert!(!ptr.is_null());
        let pages = [
            3 * FRAMES_PER_PAGE,
            4 * FRAMES_PER_PAGE,
            5 * FRAMES_PER_PAGE,
            6 * FRAMES_PER_PAGE,
        ];
        // Commit the first page only, leaving pages 1..3 reserved.
        assert_eq!(XMemMapPhysicalPages(ptr, 1, pages.as_ptr()), ptr);
        let first = host_query(ptr);
        assert_eq!(first.State & MEM_COMMIT, MEM_COMMIT);
        let second = host_query(unsafe { ptr.cast::<u8>().add(PAGE).cast() });
        assert_eq!(second.State & MEM_COMMIT, 0);
        // A four-page request must top up the reserved tail instead of
        // returning early because the first page's region is committed.
        assert_eq!(XMemMapPhysicalPages(ptr, 4, pages.as_ptr()), ptr);
        for page in 0..4 {
            let state = host_query(unsafe { ptr.cast::<u8>().add(page * PAGE).cast() });
            assert_eq!(state.State & MEM_COMMIT, MEM_COMMIT, "page {page}");
        }
        // SAFETY: all four pages are committed read-write by the mapping above.
        unsafe { ptr.cast::<u8>().add(3 * PAGE + 0x20).write_volatile(0x5a) };
        // SAFETY: same live committed range.
        assert_eq!(
            unsafe { ptr.cast::<u8>().add(3 * PAGE + 0x20).read_volatile() },
            0x5a
        );
        XMemFree(ptr, 0);
        assert!(!is_tracked(ptr));
    }

    #[test]
    fn map_physical_pages_commits_small_ranges_eagerly_with_admission() {
        let _guard = crate::hle::test_support::lock_globals();
        let len = 2 * PAGE;
        let ptr = XMemVirtualAlloc(null_mut(), len, MEM_RESERVE, 0, 0);
        assert!(!ptr.is_null());
        let pages = [FRAMES_PER_PAGE, 2 * FRAMES_PER_PAGE];
        {
            let _deny = crate::memory::deny_global_watchdog_for_test();
            assert!(XMemMapPhysicalPages(ptr, 2, pages.as_ptr()).is_null());
            let state = host_query(ptr.cast());
            assert_eq!(state.State & MEM_RESERVE, MEM_RESERVE);
            assert_eq!(state.State & MEM_COMMIT, 0);
        }
        assert_eq!(XMemMapPhysicalPages(ptr, 2, pages.as_ptr()), ptr);
        assert_eq!(crate::memory::lazy_commit_range_count(), 0);
        let state = host_query(ptr.cast());
        assert_eq!(state.State & MEM_COMMIT, MEM_COMMIT);
        // SAFETY: the eager map committed both pages read-write.
        unsafe { ptr.cast::<u8>().add(PAGE).write_volatile(0x7c) };
        // SAFETY: same live committed range.
        assert_eq!(unsafe { ptr.cast::<u8>().add(PAGE).read_volatile() }, 0x7c);
        XMemFree(ptr, 0);
        assert!(!is_tracked(ptr));
    }

    #[test]
    fn map_physical_pages_scatter_large_run_does_not_fall_back_to_eager() {
        let _guard = crate::hle::test_support::lock_globals();
        let _threshold = set_lazy_commit_threshold_for_test(2 * PAGE);
        let len = 2 * PAGE;
        let ptr = XMemVirtualAlloc(null_mut(), len, MEM_RESERVE, 0, 0);
        assert!(!ptr.is_null());
        assert!(is_tracked(ptr));
        // SAFETY: `ptr` is a live two-page reservation owned by this test.
        let second = unsafe { ptr.cast::<u8>().add(PAGE).cast::<c_void>() };
        let addrs = [ptr, second];
        let pages = [FRAMES_PER_PAGE, 2 * FRAMES_PER_PAGE];
        // Reservation admission is denied while per-page allocations would
        // have headroom; a large lazy run must not decompose into eager pages.
        let _allow = crate::memory::override_global_watchdog_for_test(0, 1024 * 1024, 0);
        assert_eq!(
            XMemMapPhysicalPagesScatter(addrs.as_ptr(), addrs.len(), pages.as_ptr()),
            0
        );
        assert_eq!(crate::memory::lazy_commit_range_count(), 0);
        for addr in addrs {
            let state = host_query(addr);
            assert_eq!(state.State & MEM_RESERVE, MEM_RESERVE);
            assert_eq!(state.State & MEM_COMMIT, 0);
        }
        XMemFree(ptr, 0);
        assert!(!is_tracked(ptr));
    }

    #[test]
    fn map_physical_pages_rejects_tail_beyond_existing_reservation() {
        let _guard = crate::hle::test_support::lock_globals();
        let _threshold = set_lazy_commit_threshold_for_test(0);
        let len = 2 * PAGE;
        let ptr = XMemVirtualAlloc(null_mut(), len, MEM_RESERVE, 0, 0);
        assert!(!ptr.is_null());
        assert!(is_tracked(ptr));
        // SAFETY: `ptr` is a live two-page reservation owned by this test.
        let interior = unsafe { ptr.cast::<u8>().add(PAGE).cast::<c_void>() };
        let pages = [FRAMES_PER_PAGE, 2 * FRAMES_PER_PAGE];
        // Only one page remains after `interior`, so a two-page request must
        // not reuse the containing reservation as if it had `RegionSize` bytes
        // available at `interior`.
        assert!(XMemMapPhysicalPages(interior, 2, pages.as_ptr()).is_null());
        assert_eq!(crate::memory::lazy_commit_range_count(), 0);
        let state = host_query(ptr);
        assert_eq!(state.State & MEM_RESERVE, MEM_RESERVE);
        assert_eq!(state.State & MEM_COMMIT, 0);
        XMemFree(ptr, 0);
        assert!(!is_tracked(ptr));
    }

    #[test]
    fn physical_page_destination_writes_reach_views_and_backing() {
        let _guard = crate::hle::test_support::lock_globals();
        let mut count = 3usize;
        let mut pages = [0usize; 3];
        assert_eq!(
            XMemAllocatePhysicalPages(0, &mut count, pages.as_mut_ptr()),
            1
        );
        let len = 3 * PAGE;
        let view = XMemVirtualAlloc(null_mut(), len, MEM_RESERVE, 0, 0);
        assert!(!view.is_null());
        assert_eq!(
            XMemMapPhysicalPages(view, 3, pages.as_ptr()),
            view
        );

        // A write at the end of page 0 and start of page 1 reaches the view.
        let mut data = vec![0u8; 64];
        for (i, byte) in data.iter_mut().enumerate() {
            *byte = (i as u8).wrapping_mul(3).wrapping_add(7);
        }
        assert_eq!(
            write_physical_pages(&pages[..2], PAGE - 32, &data),
            Ok(())
        );
        // SAFETY: `view` is a live mapped 3-page range.
        let mapped = unsafe {
            std::slice::from_raw_parts(view.cast::<u8>(), len)
        };
        assert_eq!(&mapped[PAGE - 32..PAGE], &data[..32]);
        assert_eq!(&mapped[PAGE..PAGE + 32], &data[32..]);
        assert_eq!(mapped[0], 0);

        // A write to the unmapped third page is kept in its backing and
        // appears when it is mapped at a second address.
        assert_eq!(
            write_physical_pages(&pages[2..3], 100, b"page-backing"),
            Ok(())
        );
        let alias = XMemVirtualAlloc(null_mut(), PAGE, MEM_RESERVE, 0, 0);
        assert!(!alias.is_null());
        assert_eq!(
            XMemMapPhysicalPages(alias, 1, pages[2..].as_ptr()),
            alias
        );
        // SAFETY: `alias` is a live mapped single-page range.
        let alias_bytes = unsafe { std::slice::from_raw_parts(alias.cast::<u8>(), PAGE) };
        assert_eq!(&alias_bytes[100..112], b"page-backing");

        // A write through one live view reaches the other live view too.
        assert_eq!(
            write_physical_pages(&pages[2..3], 100, b"sync-views"),
            Ok(())
        );
        // SAFETY: both ranges are live mapped pages.
        assert_eq!(
            &unsafe { std::slice::from_raw_parts(view.cast::<u8>(), len) }
                [2 * PAGE + 100..2 * PAGE + 110],
            b"sync-views"
        );
        // SAFETY: same live alias page.
        assert_eq!(
            &unsafe { std::slice::from_raw_parts(alias.cast::<u8>(), PAGE) }[100..110],
            b"sync-views"
        );

        XMemFree(view, 0);
        XMemFree(alias, 0);
        assert_eq!(XMemFreePhysicalPages(3, pages.as_ptr()), 1);
        // Freed pages are unknown to DStorage page destinations.
        assert_eq!(
            write_physical_pages(&pages[..1], 0, b"x"),
            Err(PhysicalWriteError::UnknownPage(pages[0]))
        );
    }

    #[test]
    fn physical_page_write_rejects_bad_ranges() {
        let _guard = crate::hle::test_support::lock_globals();
        let mut count = 1usize;
        let mut page = [0usize; 1];
        assert_eq!(
            XMemAllocatePhysicalPages(0, &mut count, page.as_mut_ptr()),
            1
        );
        assert_eq!(
            write_physical_pages(&page, PAGE - 4, &[0u8; 8]),
            Err(PhysicalWriteError::RangeTooSmall)
        );
        assert_eq!(
            write_physical_pages(&page, 0, &[0u8; PAGE + 1]),
            Err(PhysicalWriteError::RangeTooSmall)
        );
        assert_eq!(
            write_physical_pages(&[0], 0, &[1u8]),
            Err(PhysicalWriteError::UnknownPage(0))
        );
        assert_eq!(write_physical_pages(&page, 0, &[]), Ok(()));
        // SAFETY: `page` is a live mapped single-page range.
        assert_eq!(XMemMapPhysicalPages(null_mut(), 1, page.as_ptr()), null_mut());
        XMemFreePhysicalPages(1, page.as_ptr());
    }
}
