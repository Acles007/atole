//! DirectStorage HLE: factory, files, status arrays and queue scheduler.
//!
//! Ported and adapted from VODKA v0.9.2 (`refs/vodka/crates/larp-hle/src/modules/dstorage.rs`,
//! GPL-3.0-or-later). The title's streaming pager uses `PAGE_DESTINATION`
//! requests, which VODKA v0.9.2 rejects with `E_NOTIMPL`; ATOLE implements the
//! real page destination on top of the XMem physical-page tracker
//! (`hle/xmem.rs`), plus real ZLIB (`atole-zlib`) and BCPack (`bcpack.rs`)
//! decode paths.
//!
//! Queue layout follows the 2020 `IDStorageQueue` vtable the title calls:
//! `EnqueueRequest` (0x18), `EnqueueStatus` (0x20), `EnqueueSetEvent` (0x28),
//! `Submit` (0x30), `CancelRequestsWithTag` (0x38), `Close` (0x40).

#![allow(non_snake_case)]
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::ffi::{c_char, c_void};
use std::fs::File;
use std::mem::size_of;
use std::os::windows::fs::FileExt;
use std::os::windows::io::FromRawHandle;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread;

use windows_sys::core::HRESULT;
use windows_sys::Win32::Foundation::{
    E_FAIL, E_INVALIDARG, E_NOINTERFACE, E_NOTIMPL, HANDLE, INVALID_HANDLE_VALUE, S_OK,
};
use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows_sys::Win32::System::Threading::SetEvent;

use super::xgameruntime::Guid;
use super::{HleExport, HleModule};
use crate::memory::ensure_committed_writable;
use crate::{bcpack, logging};

const FACTORY: Guid = Guid::new(
    0x6295_9d11,
    0xd45f,
    0x4884,
    [0xa0, 0xa3, 0xf7, 0x86, 0x2e, 0xa2, 0x43, 0xae],
);

const E_PENDING: HRESULT = 0x8000_000A_u32 as i32;
const E_ABORT: HRESULT = 0x8000_4004_u32 as i32;
const END_OF_FILE: HRESULT = 0x8007_0026_u32 as i32;
const INVALID_DATA: HRESULT = 0x8007_000D_u32 as i32;

// Request options (refs/vodka v0.9.2 `dstorage.rs`): bit 0 ZLIB, bits 1-4
// BCPack format number, bit 21 PAGE_DESTINATION, bit 22 MEMORY_SOURCE.
const ZLIB: u64 = 1;
const BCPACK: u64 = 0xf << 1;
const PAGE_DESTINATION: u64 = 1 << 21;
const MEMORY_SOURCE: u64 = 1 << 22;
const SUPPORTED_OPTIONS: u64 = ZLIB | BCPACK | PAGE_DESTINATION | MEMORY_SOURCE;
const PAGE: usize = 64 * 1024;
const MAX_REQUEST_BYTES: usize = 256 << 20;
const STAGING_DEFAULT: u32 = 32 << 20;

fn e_pending() -> HRESULT {
    E_PENDING
}

// --- COM helpers ------------------------------------------------------------

#[repr(transparent)]
struct Table<const N: usize>([*const (); N]);
// SAFETY: function addresses only.
unsafe impl<const N: usize> Sync for Table<N> {}

#[repr(C)]
struct ComObject<T> {
    vtable: *const (),
    refs: std::sync::atomic::AtomicU32,
    state: T,
}

fn new_com<T>(vtable: *const (), state: T) -> *mut c_void {
    Box::into_raw(Box::new(ComObject {
        vtable,
        refs: std::sync::atomic::AtomicU32::new(1),
        state,
    }))
    .cast()
}

fn write_null(slot: *mut *mut c_void) {
    if !slot.is_null() {
        // SAFETY: slot is checked non-null and callers pass a pointer-sized out slot.
        unsafe { slot.write(null_mut()) };
    }
}

unsafe extern "system" fn com_add_ref<T>(this: *mut ComObject<T>) -> u32 {
    if this.is_null() {
        return 0;
    }
    // SAFETY: `this` is a live ComObject<T> allocated by `new_com`; only its atomic count is touched.
    let previous = unsafe { (*this).refs.fetch_add(1, Ordering::Relaxed) };
    previous.saturating_add(1)
}

unsafe extern "system" fn com_release<T>(this: *mut ComObject<T>) -> u32 {
    if this.is_null() {
        return 0;
    }
    // SAFETY: `this` is a live ComObject<T> allocated by `new_com`; only its atomic count is touched.
    let previous = unsafe { (*this).refs.fetch_sub(1, Ordering::AcqRel) };
    if previous == 1 {
        // SAFETY: the last reference was just released and this pointer came from Box::into_raw.
        drop(unsafe { Box::from_raw(this) });
        0
    } else {
        previous.saturating_sub(1)
    }
}

extern "system" fn add_ref_static(_this: *const c_void) -> u32 {
    1
}

extern "system" fn no_interface(_this: *const c_void, _iid: *const Guid, out: *mut *mut c_void) -> HRESULT {
    write_null(out);
    E_NOINTERFACE
}

extern "system" fn missing_method(_this: *const c_void) -> HRESULT {
    E_NOTIMPL
}

fn log_capped(counter: &AtomicU64, limit: u64) -> bool {
    counter.fetch_add(1, Ordering::Relaxed) < limit
}

// --- File objects -----------------------------------------------------------

struct DStorageFile {
    file: File,
    len: Option<u64>,
}

struct FileComState {
    file: Arc<DStorageFile>,
}

static DSTORAGE_OPEN_LOGS: AtomicU64 = AtomicU64::new(0);

static FILE_VTABLE: Table<8> = Table([
    no_interface as *const (),
    com_add_ref::<FileComState> as *const (),
    com_release::<FileComState> as *const (),
    missing_method as *const (),
    missing_method as *const (),
    missing_method as *const (),
    missing_method as *const (),
    missing_method as *const (),
]);

extern "system" fn open_file(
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
    // SAFETY: CreateFileW returned a valid owned file handle; FromRawHandle takes ownership.
    let file = unsafe { File::from_raw_handle(handle) };
    let len = file.metadata().ok().map(|m| m.len());
    let object = new_com(
        FILE_VTABLE.0.as_ptr() as *const (),
        FileComState {
            file: Arc::new(DStorageFile { file, len }),
        },
    );
    // SAFETY: `out` is checked non-null and callers pass a pointer-sized out slot.
    unsafe { out.write(object) };
    if log_capped(&DSTORAGE_OPEN_LOGS, 8) {
        logging::debug(format_args!("stage=dstorage_open_file"));
    }
    S_OK
}

fn file_from_source(source: *const c_void) -> Option<Arc<DStorageFile>> {
    if source.is_null() {
        return None;
    }
    // SAFETY: the title passes a live file COM object returned by `open_file`.
    let object = unsafe { &*(source as *const ComObject<FileComState>) };
    Some(Arc::clone(&object.state.file))
}

// --- Status arrays ----------------------------------------------------------

struct StatusArray {
    entries: Box<[AtomicI32]>,
}

impl StatusArray {
    fn new(capacity: usize) -> Self {
        let capacity = capacity.clamp(1, 1 << 20);
        Self {
            entries: (0..capacity)
                .map(|_| AtomicI32::new(S_OK))
                .collect::<Vec<_>>()
                .into_boxed_slice(),
        }
    }

    fn begin(&self, index: usize) -> bool {
        let Some(entry) = self.entries.get(index) else {
            return false;
        };
        entry.store(e_pending(), Ordering::Release);
        true
    }

    fn result(&self, index: usize) -> HRESULT {
        self.entries
            .get(index)
            .map_or(E_INVALIDARG, |entry| entry.load(Ordering::Acquire))
    }
}

struct StatusComState {
    array: Arc<StatusArray>,
}

extern "system" fn status_is_complete(
    this: *mut ComObject<StatusComState>,
    index: u32,
) -> bool {
    status_result(this, index) != e_pending()
}

extern "system" fn status_result(
    this: *mut ComObject<StatusComState>,
    index: u32,
) -> HRESULT {
    if this.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: `this` is a live status-array COM object created by `create_status_array`.
    let object = unsafe { &*this };
    object.state.array.result(index as usize)
}

static STATUS_VTABLE: Table<5> = Table([
    no_interface as *const (),
    com_add_ref::<StatusComState> as *const (),
    com_release::<StatusComState> as *const (),
    status_is_complete as *const (),
    status_result as *const (),
]);

extern "system" fn create_status_array(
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
    let array = Arc::new(StatusArray::new(capacity as usize));
    let object = new_com(
        STATUS_VTABLE.0.as_ptr() as *const (),
        StatusComState { array },
    );
    // SAFETY: `out` is checked non-null.
    unsafe { out.write(object) };
    S_OK
}

// --- Requests ---------------------------------------------------------------

/// `DSTORAGE_REQUEST` (0x48 bytes) as the title builds it.
#[repr(C)]
#[derive(Clone, Copy)]
struct Request {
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
const _: () = assert!(size_of::<Request>() == 0x48);

#[derive(Clone)]
enum Source {
    File(Arc<DStorageFile>),
    Memory(usize),
    None,
}

struct OwnedRequest {
    options: u64,
    destination: usize,
    page_offset: u64,
    destination_size: u32,
    offset: u64,
    source_size: u32,
    intermediate_size: u32,
    tag: u64,
    source: Source,
    /// Physical page numbers snapshotted at `Submit` for `PAGE_DESTINATION`.
    pages: Vec<usize>,
    page_snapshot_error: Option<HRESULT>,
}

impl OwnedRequest {
    fn from_request(request: &Request) -> Self {
        let options = request.options;
        let source = if options & MEMORY_SOURCE != 0 {
            Source::Memory(request.source as usize)
        } else if options & !(ZLIB | BCPACK | PAGE_DESTINATION) == 0 && !request.source.is_null() {
            match file_from_source(request.source) {
                Some(file) => Source::File(file),
                None => Source::None,
            }
        } else {
            Source::None
        };
        Self {
            options,
            destination: request.destination as usize,
            page_offset: request.page_offset,
            destination_size: request.destination_size,
            offset: request.offset,
            source_size: request.source_size,
            intermediate_size: request.intermediate_size,
            tag: request.tag,
            source,
            pages: Vec::new(),
            page_snapshot_error: None,
        }
    }
}

fn snapshot_page_numbers(request: &mut OwnedRequest) {
    request.pages.clear();
    request.page_snapshot_error = None;
    if request.options & PAGE_DESTINATION == 0 {
        return;
    }
    let size = request.destination_size as usize;
    if size == 0 {
        return;
    }
    let offset = (request.page_offset & (PAGE as u64 - 1)) as usize;
    let Some(span) = offset.checked_add(size) else {
        request.page_snapshot_error = Some(E_INVALIDARG);
        return;
    };
    let count = span.div_ceil(PAGE);
    if request.destination == 0 {
        request.page_snapshot_error = Some(E_INVALIDARG);
        return;
    }
    let Some(bytes) = count.checked_mul(core::mem::size_of::<u64>()) else {
        request.page_snapshot_error = Some(E_INVALIDARG);
        return;
    };
    if !readable_title_range(request.destination, bytes) {
        if log_capped(&DSTORAGE_PAGE_SNAPSHOT_LOGS, 8) {
            logging::warn(format_args!(
                "stage=dstorage_page_array_unreadable destination=0x{:x} pages={count}",
                request.destination
            ));
        }
        request.page_snapshot_error = Some(E_FAIL);
        return;
    }
    // The title keeps page numbers in its own table. Detect the element
    // width/layout from the values the XMem allocator handed out: 64-bit
    // frame numbers, 32-bit frame numbers, or 21-bit page indices (number>>4,
    // as the title stores them on the console).
    // SAFETY: `readable_title_range` verified at least `count * 8` readable bytes at the destination.
    let raw = unsafe { std::slice::from_raw_parts(request.destination as *const u8, bytes) };
    let read_u32 = |index: usize| -> u32 {
        let at = index * 4;
        u32::from_ne_bytes([raw[at], raw[at + 1], raw[at + 2], raw[at + 3]])
    };
    let read_u64 = |index: usize| -> u64 {
        let at = index * 8;
        u64::from_ne_bytes([
            raw[at],
            raw[at + 1],
            raw[at + 2],
            raw[at + 3],
            raw[at + 4],
            raw[at + 5],
            raw[at + 6],
            raw[at + 7],
        ])
    };
    let samples = count.min(16);
    let score = |decode: &dyn Fn(usize) -> u64| -> usize {
        (0..samples)
            .filter(|&i| {
                let value = decode(i);
                value != 0 && super::xmem::is_known_physical_page(value as usize)
            })
            .count()
    };
    let u32_frames = score(&|i| u64::from(read_u32(i)));
    let u64_frames = score(&|i| read_u64(i));
    let u32_indices = score(&|i| u64::from(read_u32(i)) << 4);
    let u64_indices = score(&|i| read_u64(i) << 4);

    enum Layout {
        Sparse32,
        Wide64,
        Sparse32Index,
        Wide64Index,
    }
    let layout = if u64_frames >= samples && u64_frames > u32_frames {
        Layout::Wide64
    } else if u32_frames > 0 && u32_frames >= u64_frames {
        Layout::Sparse32
    } else if u64_indices >= samples && u64_indices > u32_indices {
        Layout::Wide64Index
    } else if u32_indices > 0 {
        Layout::Sparse32Index
    } else if u64_frames > 0 {
        Layout::Wide64
    } else if u64_indices > 0 {
        Layout::Wide64Index
    } else {
        Layout::Sparse32
    };
    let mut pages = Vec::with_capacity(count);
    for i in 0..count {
        let page = match layout {
            Layout::Sparse32 => u64::from(read_u32(i)),
            Layout::Wide64 => read_u64(i),
            Layout::Sparse32Index => u64::from(read_u32(i)) << 4,
            Layout::Wide64Index => read_u64(i) << 4,
        };
        if page > usize::MAX as u64 {
            request.page_snapshot_error = Some(E_INVALIDARG);
            return;
        }
        pages.push(page as usize);
    }
    static LAYOUT_LOGGED: AtomicBool = AtomicBool::new(false);
    if !LAYOUT_LOGGED.swap(true, Ordering::Relaxed) {
        let kind = match layout {
            Layout::Sparse32 => "u32_frames",
            Layout::Wide64 => "u64_frames",
            Layout::Sparse32Index => "u32_page_index",
            Layout::Wide64Index => "u64_page_index",
        };
        logging::info(format_args!(
            "stage=dstorage_page_array layout={kind} pages={count} u32_score={u32_frames} u64_score={u64_frames} u32_index_score={u32_indices} u64_index_score={u64_indices} first=0x{:x}",
            pages.first().copied().unwrap_or(0)
        ));
    }
    request.pages = pages;
}

static DSTORAGE_PAGE_SNAPSHOT_LOGS: AtomicU64 = AtomicU64::new(0);

fn readable_title_range(address: usize, len: usize) -> bool {
    if address == 0 || len == 0 {
        return false;
    }
    let Some(end) = address.checked_add(len) else {
        return false;
    };
    let mut cur = address;
    while cur < end {
        let mut info = windows_sys::Win32::System::Memory::MEMORY_BASIC_INFORMATION::default();
        // SAFETY: queries the current process address space; `cur` is only a lookup key.
        let queried = unsafe {
            windows_sys::Win32::System::Memory::VirtualQuery(
                cur as *const c_void,
                &mut info,
                size_of::<windows_sys::Win32::System::Memory::MEMORY_BASIC_INFORMATION>(),
            )
        };
        if queried == 0
            || (info.State & windows_sys::Win32::System::Memory::MEM_COMMIT) == 0
            || (info.Protect & 0xff)
                == windows_sys::Win32::System::Memory::PAGE_NOACCESS
            || (info.Protect & 0x100) != 0
        {
            return false;
        }
        let base = info.BaseAddress as usize;
        let Some(region_end) = base.checked_add(info.RegionSize) else {
            return false;
        };
        if region_end <= cur {
            return false;
        }
        cur = region_end.min(end);
    }
    true
}

// --- Scheduler --------------------------------------------------------------

enum MarkerKind {
    Status {
        array: Arc<StatusArray>,
        index: u32,
    },
    Event(usize),
}

struct Marker {
    seq: u64,
    kind: MarkerKind,
}

enum Entry {
    Read(OwnedRequest),
    Status {
        array: Arc<StatusArray>,
        index: u32,
    },
    Event(usize),
}

struct ReadJob {
    queue_id: u64,
    seq: u64,
    request: OwnedRequest,
}

struct QueueState {
    priority: usize,
    _capacity: usize,
    pending: VecDeque<Entry>,
    ready_reads: VecDeque<Arc<ReadJob>>,
    unstarted: HashMap<u64, Arc<ReadJob>>,
    markers: VecDeque<Marker>,
    next_seq: u64,
    pending_read_seqs: std::collections::BTreeSet<u64>,
    failures: BTreeMap<u64, HRESULT>,
    running: usize,
    closed: bool,
}

impl QueueState {
    fn new(priority: i8, capacity: u16) -> Self {
        Self {
            priority: priority.clamp(-1, 2).wrapping_add(1) as usize,
            _capacity: usize::from(capacity.max(2)) - 1,
            pending: VecDeque::new(),
            ready_reads: VecDeque::new(),
            unstarted: HashMap::new(),
            markers: VecDeque::new(),
            next_seq: 1,
            pending_read_seqs: std::collections::BTreeSet::new(),
            failures: BTreeMap::new(),
            running: 0,
            closed: false,
        }
    }
}

struct SchedulerState {
    queues: HashMap<u64, QueueState>,
    queue_order: Vec<u64>,
    rotation: usize,
    next_queue_id: u64,
    _staged_bytes: u64,
    staging_limit: u64,
}

struct Scheduler {
    state: Mutex<SchedulerState>,
    work: Condvar,
    idle: Condvar,
}

impl Scheduler {
    fn new() -> Self {
        Self {
            state: Mutex::new(SchedulerState {
                queues: HashMap::new(),
                queue_order: Vec::new(),
                rotation: 0,
                next_queue_id: 1,
                _staged_bytes: 0,
                staging_limit: u64::from(STAGING_DEFAULT),
            }),
            work: Condvar::new(),
            idle: Condvar::new(),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, SchedulerState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

static WORKERS_STARTED: AtomicBool = AtomicBool::new(false);

fn scheduler() -> &'static Scheduler {
    static SCHEDULER: OnceLock<Scheduler> = OnceLock::new();
    let scheduler = SCHEDULER.get_or_init(Scheduler::new);
    if !WORKERS_STARTED.swap(true, Ordering::AcqRel) {
        let workers = worker_count();
        for index in 0..workers {
            let _ = thread::Builder::new()
                .name(format!("atole-dstorage-{index}"))
                .spawn(move || worker_loop(scheduler));
        }
    }
    scheduler
}

fn worker_count() -> usize {
    let from_env = std::env::var("ATOLE_DSTORAGE_WORKERS")
        .or_else(|_| std::env::var("LARP_DSTORAGE_WORKERS"))
        .ok()
        .and_then(|raw| raw.trim().parse::<usize>().ok());
    if let Some(count) = from_env {
        return count.clamp(1, 32);
    }
    let parallelism = thread::available_parallelism().map_or(4, |n| n.get());
    parallelism.clamp(2, 8)
}

fn total_ram_gib() -> Option<u64> {
    let mut status = MEMORYSTATUSEX {
        dwLength: size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    // SAFETY: `status` is a live correctly sized MEMORYSTATUSEX.
    let ok = unsafe { GlobalMemoryStatusEx(&mut status) };
    (ok != 0).then_some(status.ullTotalPhys >> 30)
}

fn staging_floor() -> u64 {
    match total_ram_gib() {
        Some(20..) => 96 << 20,
        Some(14..) => 64 << 20,
        _ => u64::from(STAGING_DEFAULT),
    }
}

/// Logs DStorage request progress when it changed since the last call
/// (throttled to the caller's frame cadence).
pub(crate) fn log_progress(frame: u64) {
    static LAST_REQUESTS: AtomicU64 = AtomicU64::new(u64::MAX);
    static LAST_DONE: AtomicU64 = AtomicU64::new(u64::MAX);
    let requests = REQUESTS.load(Ordering::Relaxed);
    let done = DONE_REQUESTS.load(Ordering::Relaxed);
    if requests == LAST_REQUESTS.load(Ordering::Relaxed)
        && done == LAST_DONE.load(Ordering::Relaxed)
    {
        return;
    }
    LAST_REQUESTS.store(requests, Ordering::Relaxed);
    LAST_DONE.store(done, Ordering::Relaxed);
    let failed = FAILED_REQUESTS.load(Ordering::Relaxed);
    logging::info(format_args!(
        "stage=dstorage_progress frame={frame} requests={requests} done={done} pending={} failed={failed} page_destination={} bcpack={}",
        requests.saturating_sub(done.saturating_add(failed)),
        PAGE_REQUESTS.load(Ordering::Relaxed),
        BCPACK_REQUESTS.load(Ordering::Relaxed)
    ));
}

fn record_summary(kind: &str, total: u64) {
    if total == 1 || total.is_multiple_of(1024) {
        logging::info(format_args!(
            "stage=dstorage_summary op={kind} requests={} page_destination=0x{:x} zlib=0x{:x} bcpack=0x{:x} done=0x{:x} failed=0x{:x} zlib_exact=0x{:x} zlib_short=0x{:x}",
            REQUESTS.load(Ordering::Relaxed),
            PAGE_REQUESTS.load(Ordering::Relaxed),
            ZLIB_REQUESTS.load(Ordering::Relaxed),
            BCPACK_REQUESTS.load(Ordering::Relaxed),
            DONE_REQUESTS.load(Ordering::Relaxed),
            FAILED_REQUESTS.load(Ordering::Relaxed),
            ZLIB_EXACT.load(Ordering::Relaxed),
            ZLIB_SHORT.load(Ordering::Relaxed),
        ));
    }
}

static REQUESTS: AtomicU64 = AtomicU64::new(0);
static PAGE_REQUESTS: AtomicU64 = AtomicU64::new(0);
static ZLIB_REQUESTS: AtomicU64 = AtomicU64::new(0);
static BCPACK_REQUESTS: AtomicU64 = AtomicU64::new(0);
static DONE_REQUESTS: AtomicU64 = AtomicU64::new(0);
static FAILED_REQUESTS: AtomicU64 = AtomicU64::new(0);
static ZLIB_EXACT: AtomicU64 = AtomicU64::new(0);
static ZLIB_SHORT: AtomicU64 = AtomicU64::new(0);
static DSTORAGE_REQUEST_LOGS: AtomicU64 = AtomicU64::new(0);
static DSTORAGE_PAGE_REQUEST_LOGS: AtomicU64 = AtomicU64::new(0);
static DSTORAGE_FAILURE_LOGS: AtomicU64 = AtomicU64::new(0);
static DSTORAGE_UNSUPPORTED_LOGS: AtomicU64 = AtomicU64::new(0);

fn enqueue_read(queue_id: u64, request: OwnedRequest) {
    let total = REQUESTS.fetch_add(1, Ordering::Relaxed) + 1;
    if request.options & PAGE_DESTINATION != 0 {
        PAGE_REQUESTS.fetch_add(1, Ordering::Relaxed);
        if log_capped(&DSTORAGE_PAGE_REQUEST_LOGS, 4) {
            logging::info(format_args!(
                "stage=dstorage_page_request options=0x{:x} dst=0x{:x} page_offset=0x{:x} dst_size={} source_size={}",
                request.options,
                request.destination,
                request.page_offset,
                request.destination_size,
                request.source_size
            ));
        }
    } else if log_capped(&DSTORAGE_REQUEST_LOGS, 16) {
        logging::debug(format_args!(
            "stage=dstorage_request options=0x{:x} offset={} dst=0x{:x} dst_size={} source_size={}",
            request.options,
            request.offset,
            request.destination,
            request.destination_size,
            request.source_size
        ));
    }
    if request.options & ZLIB != 0 {
        ZLIB_REQUESTS.fetch_add(1, Ordering::Relaxed);
    }
    if request.options & BCPACK != 0 {
        BCPACK_REQUESTS.fetch_add(1, Ordering::Relaxed);
    }
    record_summary("enqueue", total);
    enqueue(queue_id, Entry::Read(request));
}

fn enqueue_status(queue_id: u64, array: Arc<StatusArray>, index: u32) {
    if !array.begin(index as usize) {
        logging::warn(format_args!("stage=dstorage_status_out_of_range index={index}"));
        return;
    }
    enqueue(queue_id, Entry::Status { array, index });
}

fn enqueue_event(queue_id: u64, event: usize) {
    if event != 0 {
        enqueue(queue_id, Entry::Event(event));
    }
}

fn enqueue(queue_id: u64, entry: Entry) {
    let scheduler = scheduler();
    let mut state = scheduler.lock();
    let Some(queue) = state.queues.get_mut(&queue_id) else {
        return;
    };
    if queue.closed {
        return;
    }
    queue.pending.push_back(entry);
}

struct MarkerAction {
    kind: MarkerKind,
    result: HRESULT,
}

fn flush_markers_locked(queue: &mut QueueState, actions: &mut Vec<MarkerAction>) {
    while let Some(front) = queue.markers.front() {
        let blocked = queue
            .pending_read_seqs
            .first()
            .is_some_and(|&min_seq| min_seq < front.seq);
        if blocked {
            break;
        }
        let Some(marker) = queue.markers.pop_front() else {
            break;
        };
        let result = match queue.failures.range(..marker.seq).next() {
            Some((_, &hr)) => hr,
            None => S_OK,
        };
        queue.failures.retain(|&seq, _| seq >= marker.seq);
        actions.push(MarkerAction {
            kind: marker.kind,
            result,
        });
    }
}

fn apply_marker_actions(actions: Vec<MarkerAction>) {
    for action in actions {
        match action.kind {
            MarkerKind::Status { array, index } => {
                if let Some(entry) = array.entries.get(index as usize) {
                    entry.store(action.result, Ordering::Release);
                }
            }
            MarkerKind::Event(event) => {
                static EVENT_LOGS: AtomicU64 = AtomicU64::new(0);
                if EVENT_LOGS.fetch_add(1, Ordering::Relaxed) < 16 {
                    logging::info(format_args!(
                        "stage=dstorage_set_event event=0x{event:x}"
                    ));
                }
                // SAFETY: the title passed a live Win32 event handle with EnqueueSetEvent.
                unsafe { SetEvent(event as HANDLE) };
            }
        }
    }
}

extern "system" fn queue_enqueue_request(
    this: *mut ComObject<QueueComState>,
    request: *const Request,
) {
    if this.is_null() || request.is_null() {
        return;
    }
    // SAFETY: `this` is a live queue COM object and `request` is the title's readable request value.
    let object = unsafe { &*this };
    let request = unsafe { std::ptr::read(request) };
    enqueue_read(object.state.id, OwnedRequest::from_request(&request));
}

extern "system" fn queue_enqueue_status(
    this: *mut ComObject<QueueComState>,
    array: *mut ComObject<StatusComState>,
    index: u32,
) {
    if this.is_null() || array.is_null() {
        return;
    }
    // SAFETY: `this` is a live queue COM object and `array` is a live status array object.
    let queue = unsafe { &*this };
    let array = unsafe { &*array };
    enqueue_status(queue.state.id, Arc::clone(&array.state.array), index);
}

extern "system" fn queue_enqueue_set_event(
    this: *mut ComObject<QueueComState>,
    event: HANDLE,
) {
    if this.is_null() {
        return;
    }
    static LOGS: AtomicU64 = AtomicU64::new(0);
    if LOGS.fetch_add(1, Ordering::Relaxed) < 16 {
        logging::info(format_args!(
            "stage=dstorage_enqueue_event event=0x{:x}",
            event as usize
        ));
    }
    // SAFETY: `this` is a live queue COM object.
    let queue = unsafe { &*this };
    enqueue_event(queue.state.id, event as usize);
}

extern "system" fn queue_submit(this: *mut ComObject<QueueComState>) {
    if this.is_null() {
        return;
    }
    // SAFETY: `this` is a live queue COM object.
    let queue = unsafe { &*this };
    submit_queue(queue.state.id);
}

fn submit_queue(queue_id: u64) {
    let scheduler = scheduler();
    let mut actions = Vec::new();
    {
        let mut state = scheduler.lock();
        let Some(queue) = state.queues.get_mut(&queue_id) else {
            return;
        };
        if queue.closed {
            return;
        }
        let pending: Vec<Entry> = queue.pending.drain(..).collect();
        let mut added_read = false;
        for entry in pending {
            let seq = queue.next_seq;
            queue.next_seq += 1;
            match entry {
                Entry::Read(mut request) => {
                    if request.options & PAGE_DESTINATION != 0 {
                        snapshot_page_numbers(&mut request);
                    }
                    if let Some(hr) = request.page_snapshot_error {
                        queue.failures.insert(seq, hr);
                        continue;
                    }
                    let job = Arc::new(ReadJob {
                        queue_id,
                        seq,
                        request,
                    });
                    queue.pending_read_seqs.insert(seq);
                    queue.unstarted.insert(seq, Arc::clone(&job));
                    queue.ready_reads.push_back(job);
                    added_read = true;
                }
                Entry::Status { array, index } => queue.markers.push_back(Marker {
                    seq,
                    kind: MarkerKind::Status { array, index },
                }),
                Entry::Event(event) => queue.markers.push_back(Marker {
                    seq,
                    kind: MarkerKind::Event(event),
                }),
            }
        }
        flush_markers_locked(queue, &mut actions);
        if added_read {
            scheduler.work.notify_all();
        }
    }
    apply_marker_actions(actions);
}

extern "system" fn queue_cancel_requests_with_tag(
    this: *mut ComObject<QueueComState>,
    mask: u64,
    value: u64,
) {
    if this.is_null() {
        return;
    }
    // SAFETY: `this` is a live queue COM object.
    let queue = unsafe { &*this };
    let id = queue.state.id;
    let scheduler = scheduler();
    let mut state = scheduler.lock();
    let Some(queue) = state.queues.get_mut(&id) else {
        return;
    };
    let matches = |tag: u64| tag & mask == value & mask;
    let mut aborted = Vec::new();
    let mut keep_pending = VecDeque::new();
    while let Some(entry) = queue.pending.pop_front() {
        match entry {
            Entry::Read(request) if matches(request.tag) => {
                aborted.push(queue.next_seq);
                queue.next_seq += 1;
            }
            other => keep_pending.push_back(other),
        }
    }
    queue.pending = keep_pending;
    let seqs: Vec<u64> = queue
        .unstarted
        .iter()
        .filter_map(|(&seq, job)| matches(job.request.tag).then_some(seq))
        .collect();
    for seq in seqs {
        queue.unstarted.remove(&seq);
        queue.ready_reads.retain(|job| job.seq != seq);
        queue.pending_read_seqs.remove(&seq);
        aborted.push(seq);
    }
    for seq in aborted {
        queue.failures.insert(seq, E_ABORT);
    }
    let mut actions = Vec::new();
    flush_markers_locked(queue, &mut actions);
    drop(state);
    apply_marker_actions(actions);
}

extern "system" fn queue_close(this: *mut ComObject<QueueComState>) {
    if this.is_null() {
        return;
    }
    // SAFETY: `this` is a live queue COM object.
    let queue = unsafe { &*this };
    close_queue(queue.state.id);
}

fn close_queue(queue_id: u64) {
    let scheduler = scheduler();
    let mut state = scheduler.lock();
    let Some(queue) = state.queues.get_mut(&queue_id) else {
        return;
    };
    queue.closed = true;
    queue.pending.clear();
    queue.ready_reads.clear();
    queue.unstarted.clear();
    queue.markers.clear();
    loop {
        let running = state.queues.get(&queue_id).map_or(0, |queue| queue.running);
        if running == 0 {
            break;
        }
        state = scheduler
            .idle
            .wait(state)
            .unwrap_or_else(|e| e.into_inner());
    }
    state.queues.remove(&queue_id);
    state.queue_order.retain(|&id| id != queue_id);
    if state.queue_order.is_empty() {
        state.rotation = 0;
    } else {
        state.rotation %= state.queue_order.len();
    }
}

extern "system" fn queue_release(this: *mut ComObject<QueueComState>) -> u32 {
    if this.is_null() {
        return 0;
    }
    // SAFETY: `this` is a live queue COM object; only its atomic reference count is touched.
    let previous = unsafe { (*this).refs.fetch_sub(1, Ordering::AcqRel) };
    if previous == 1 {
        // SAFETY: this is the last reference; the state box is read before dropping it.
        let id = unsafe { (*this).state.id };
        close_queue(id);
        // SAFETY: the last reference was just released and this pointer came from Box::into_raw.
        drop(unsafe { Box::from_raw(this) });
        0
    } else {
        previous.saturating_sub(1)
    }
}

struct QueueComState {
    id: u64,
}

static QUEUE_VTABLE: Table<12> = Table([
    no_interface as *const (),
    com_add_ref::<QueueComState> as *const (),
    queue_release as *const (),
    queue_enqueue_request as *const (),         // 0x18
    queue_enqueue_status as *const (),          // 0x20
    queue_enqueue_set_event as *const (),       // 0x28
    queue_submit as *const (),                  // 0x30
    queue_cancel_requests_with_tag as *const (), // 0x38
    queue_close as *const (),                   // 0x40
    missing_method as *const (),                // 0x48 GetErrorEvent
    missing_method as *const (),                // 0x50 RetrieveErrorRecord
    missing_method as *const (),                // 0x58 QueryInterface/queue info
]);

/// Queue description as in the 2020 order: `(source_type, capacity, priority,
/// name)`, plus a field the title sets to 1.
#[repr(C)]
struct QueueDesc {
    source_type: u64,
    capacity: u16,
    priority: i8,
    _pad: [u8; 5],
    name: *const c_char,
    unknown: u64,
}

extern "system" fn create_queue(
    _this: *const c_void,
    desc: *const QueueDesc,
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
    // SAFETY: `desc` is checked non-null and title-provided.
    let desc = unsafe { &*desc };
    let scheduler = scheduler();
    let id = {
        let mut state = scheduler.lock();
        let id = state.next_queue_id;
        state.next_queue_id += 1;
        state
            .queues
            .insert(id, QueueState::new(desc.priority, desc.capacity));
        state.queue_order.push(id);
        id
    };
    let object = new_com(
        QUEUE_VTABLE.0.as_ptr() as *const (),
        QueueComState { id },
    );
    // SAFETY: `out` is checked non-null.
    unsafe { out.write(object) };
    if log_capped(&DSTORAGE_QUEUE_LOGS, 8) {
        logging::debug(format_args!(
            "stage=dstorage_create_queue id={id} capacity={} priority={} source={} unknown={}",
            desc.capacity, desc.priority, desc.source_type, desc.unknown
        ));
    }
    S_OK
}

static DSTORAGE_QUEUE_LOGS: AtomicU64 = AtomicU64::new(0);

extern "system" fn set_staging_buffer_size(_this: *const c_void, size: u32) -> HRESULT {
    let effective = u64::from(size).max(staging_floor());
    logging::info(format_args!(
        "stage=dstorage_staging size={size} effective={effective}"
    ));
    let scheduler = scheduler();
    scheduler.lock().staging_limit = effective;
    S_OK
}

// --- Worker loop ------------------------------------------------------------

fn pop_task_locked(state: &mut SchedulerState) -> Option<ReadJob> {
    let order_len = state.queue_order.len();
    if order_len == 0 {
        return None;
    }
    for priority in (0..=3usize).rev() {
        for offset in 0..order_len {
            let index = (state.rotation + offset) % order_len;
            let id = state.queue_order[index];
            let Some(queue) = state.queues.get_mut(&id) else {
                continue;
            };
            if queue.priority != priority || queue.ready_reads.is_empty() {
                continue;
            }
            let Some(job) = queue.ready_reads.pop_front() else {
                continue;
            };
            queue.unstarted.remove(&job.seq);
            queue.running += 1;
            state.rotation = (index + 1) % order_len;
            let job = Arc::try_unwrap(job).unwrap_or_else(|arc| ReadJob {
                queue_id: arc.queue_id,
                seq: arc.seq,
                request: OwnedRequest {
                    options: arc.request.options,
                    destination: arc.request.destination,
                    page_offset: arc.request.page_offset,
                    destination_size: arc.request.destination_size,
                    offset: arc.request.offset,
                    source_size: arc.request.source_size,
                    intermediate_size: arc.request.intermediate_size,
                    tag: arc.request.tag,
                    source: arc.request.source.clone(),
                    pages: arc.request.pages.clone(),
                    page_snapshot_error: arc.request.page_snapshot_error,
                },
            });
            return Some(job);
        }
    }
    None
}

fn worker_loop(scheduler: &'static Scheduler) {
    loop {
        let job = {
            let mut state = scheduler.lock();
            loop {
                if let Some(job) = pop_task_locked(&mut state) {
                    break job;
                }
                state = scheduler
                    .work
                    .wait(state)
                    .unwrap_or_else(|e| e.into_inner());
            }
        };
        let result = execute_read(&job.request);
        finish_job(scheduler, job, result);
    }
}

fn finish_job(scheduler: &'static Scheduler, job: ReadJob, result: Result<(), HRESULT>) {
    let mut actions = Vec::new();
    {
        let mut state = scheduler.lock();
        if let Some(queue) = state.queues.get_mut(&job.queue_id) {
            queue.running = queue.running.saturating_sub(1);
            queue.pending_read_seqs.remove(&job.seq);
            match result {
                Ok(()) => {
                    DONE_REQUESTS.fetch_add(1, Ordering::Relaxed);
                }
                Err(hr) => {
                    FAILED_REQUESTS.fetch_add(1, Ordering::Relaxed);
                    queue.failures.insert(job.seq, hr);
                }
            }
            flush_markers_locked(queue, &mut actions);
        }
        scheduler.idle.notify_all();
        if state
            .queues
            .values()
            .any(|queue| !queue.ready_reads.is_empty())
        {
            scheduler.work.notify_all();
        }
    }
    apply_marker_actions(actions);
}

// --- Request execution ------------------------------------------------------

fn execute_read(request: &OwnedRequest) -> Result<(), HRESULT> {
    let options = request.options;
    if options & !SUPPORTED_OPTIONS != 0 {
        if log_capped(&DSTORAGE_UNSUPPORTED_LOGS, 8) {
            logging::warn(format_args!(
                "stage=dstorage_unsupported options=0x{:x} offset={} source_size={} destination_size={}",
                options, request.offset, request.source_size, request.destination_size
            ));
        }
        return Err(E_NOTIMPL);
    }
    if request.destination == 0 {
        return Err(fail_request(request, E_INVALIDARG, "destination null"));
    }
    let size = request.destination_size as usize;
    if size > MAX_REQUEST_BYTES {
        return Err(fail_request(request, E_INVALIDARG, "destination too large"));
    }
    let zlib = options & ZLIB != 0;
    let bc = ((options & BCPACK) >> 1) as u8;
    if options & (ZLIB | BCPACK) == 0 {
        let copy_size = request.source_size as usize;
        if copy_size > size || copy_size > MAX_REQUEST_BYTES {
            return Err(fail_request(request, E_INVALIDARG, "source larger than destination"));
        }
        if copy_size == 0 {
            return Ok(());
        }
        let bytes = read_source(request, copy_size)?;
        write_destination(request, &bytes)
    } else {
        if request.source_size == 0 || request.source_size as usize > MAX_REQUEST_BYTES {
            return Err(fail_request(request, E_INVALIDARG, "bad compressed source size"));
        }
        let source = read_source(request, request.source_size as usize)?;
        if bc != 0 {
            let packed: Vec<u8> = if zlib {
                let intermediate = request.intermediate_size as usize;
                if intermediate == 0 || intermediate > MAX_REQUEST_BYTES {
                    return Err(fail_request(
                        request,
                        E_INVALIDARG,
                        "bad zlib intermediate size",
                    ));
                }
                let mut out = vec![0u8; intermediate];
                let produced = inflate_zlib(&source, &mut out)
                    .map_err(|hr| fail_request(request, hr, "zlib before bcpack"))?;
                out.truncate(produced);
                out
            } else {
                source
            };
            let tables = match bcpack_tables() {
                Some(tables) => tables,
                None => {
                    return Err(fail_request(
                        request,
                        E_NOTIMPL,
                        "bcpack tables unavailable",
                    ));
                }
            };
            let mut out = vec![0u8; size];
            let result = if size == 0 {
                Ok(())
            } else {
                bcpack::decode(bc, &packed, &mut out, tables)
            };
            if let Err(error) = result {
                return Err(fail_request(
                    request,
                    INVALID_DATA,
                    &format!("bcpack decode: {error}"),
                ));
            }
            write_destination(request, &out)
        } else {
            let mut out = vec![0u8; size];
            let produced = inflate_zlib(&source, &mut out)
                .map_err(|hr| fail_request(request, hr, "zlib inflate"))?;
            if produced == size {
                ZLIB_EXACT.fetch_add(1, Ordering::Relaxed);
            } else {
                let short = ZLIB_SHORT.fetch_add(1, Ordering::Relaxed);
                if short < 8 {
                    logging::info(format_args!(
                        "stage=dstorage_zlib_short options=0x{:x} offset={} source_size={} dst_size={} produced={produced}",
                        request.options, request.offset, request.source_size, request.destination_size
                    ));
                }
            }
            write_destination(request, &out[..produced])
        }
    }
}

fn fail_request(request: &OwnedRequest, hr: HRESULT, why: &str) -> HRESULT {
    if log_capped(&DSTORAGE_FAILURE_LOGS, 16) {
        logging::warn(format_args!(
            "stage=dstorage_failed options=0x{:x} offset={} source_size={} destination_size={} intermediate={} hr=0x{:08x} reason=\"{why}\"",
            request.options,
            request.offset,
            request.source_size,
            request.destination_size,
            request.intermediate_size,
            hr as u32
        ));
    }
    hr
}

fn bcpack_tables() -> Option<&'static bcpack::Tables> {
    static TABLES: OnceLock<Result<bcpack::Tables, String>> = OnceLock::new();
    TABLES
        .get_or_init(|| {
            bcpack::Tables::builtin().map_err(|error| {
                logging::warn(format_args!(
                    "stage=dstorage_bcpack_tables_failed reason=\"{error}\""
                ));
                error.to_string()
            })
        })
        .as_ref()
        .ok()
}

fn read_source(request: &OwnedRequest, size: usize) -> Result<Vec<u8>, HRESULT> {
    match &request.source {
        Source::File(file) => {
            let Some(end) = request.offset.checked_add(size as u64) else {
                return Err(fail_request(request, END_OF_FILE, "file range overflow"));
            };
            if let Some(len) = file.len {
                if end > len {
                    return Err(fail_request(request, END_OF_FILE, "read past end of file"));
                }
            }
            let mut buf = vec![0u8; size];
            let mut done = 0usize;
            while done < size {
                let Some(position) = request.offset.checked_add(done as u64) else {
                    return Err(fail_request(request, END_OF_FILE, "file offset overflow"));
                };
                match file.file.seek_read(&mut buf[done..], position) {
                    Ok(0) => {
                        return Err(fail_request(
                            request,
                            END_OF_FILE,
                            "short file read",
                        ));
                    }
                    Ok(read) => done += read,
                    Err(error) => {
                        let code = error
                            .raw_os_error()
                            .map_or(E_FAIL, |code| (0x8007_0000u32 | (code as u32 & 0xffff)) as i32);
                        return Err(fail_request(request, code, "file read error"));
                    }
                }
            }
            Ok(buf)
        }
        Source::Memory(address) => {
            if *address == 0 || !readable_title_range(*address, size) {
                return Err(fail_request(
                    request,
                    E_INVALIDARG,
                    "memory source unreadable",
                ));
            }
            // SAFETY: `readable_title_range` verified `size` readable bytes at `address`.
            let bytes = unsafe { std::slice::from_raw_parts(*address as *const u8, size) };
            Ok(bytes.to_vec())
        }
        Source::None => Err(fail_request(
            request,
            E_INVALIDARG,
            "source unavailable",
        )),
    }
}

fn inflate_zlib(source: &[u8], out: &mut [u8]) -> Result<usize, HRESULT> {
    let mut inflater = zlib_rs::Inflate::new(true, 15);
    let mut fed = false;
    loop {
        let input: &[u8] = if fed { &[] } else { source };
        let before_out = inflater.total_out() as usize;
        let before_in = inflater.total_in() as usize;
        let status = if before_out < out.len() {
            inflater.decompress(input, &mut out[before_out..], zlib_rs::InflateFlush::NoFlush)
        } else {
            let mut extra = [0u8; 1];
            inflater.decompress(input, &mut extra, zlib_rs::InflateFlush::NoFlush)
        };
        fed = true;
        let after_out = inflater.total_out() as usize;
        let after_in = inflater.total_in() as usize;
        if after_out > out.len() {
            return Err(INVALID_DATA);
        }
        match status {
            Ok(zlib_rs::Status::StreamEnd) => return Ok(after_out),
            Ok(zlib_rs::Status::Ok) => {
                if after_out == before_out && after_in == before_in {
                    return Err(INVALID_DATA);
                }
            }
            Ok(zlib_rs::Status::BufError) | Err(_) => return Err(INVALID_DATA),
        }
    }
}

fn write_destination(request: &OwnedRequest, data: &[u8]) -> Result<(), HRESULT> {
    if data.is_empty() {
        return Ok(());
    }
    if request.options & PAGE_DESTINATION != 0 {
        if let Some(hr) = request.page_snapshot_error {
            return Err(fail_request(request, hr, "page snapshot failed"));
        }
        let page_offset = (request.page_offset & (PAGE as u64 - 1)) as usize;
        if let Err(error) = super::xmem::write_physical_pages(&request.pages, page_offset, data) {
            return Err(fail_request(
                request,
                E_FAIL,
                &format!("page destination write: {error}"),
            ));
        }
        return Ok(());
    }
    if !ensure_committed_writable(request.destination, data.len()) {
        return Err(fail_request(
            request,
            E_FAIL,
            "destination not writable",
        ));
    }
    // SAFETY: `ensure_committed_writable` verified and committed `data.len()` writable bytes at the destination.
    unsafe {
        std::ptr::copy_nonoverlapping(
            data.as_ptr(),
            request.destination as *mut u8,
            data.len(),
        );
    }
    Ok(())
}

// --- Factory ----------------------------------------------------------------

#[repr(C)]
struct FactoryObject {
    vtable: &'static Table<16>,
}

static FACTORY_VTABLE: Table<16> = Table([
    no_interface as *const (),        // 0x00 QueryInterface
    add_ref_static as *const (),      // 0x08 AddRef
    add_ref_static as *const (),      // 0x10 Release
    missing_method as *const (),      // 0x18
    open_file as *const (),           // 0x20
    create_status_array as *const (), // 0x28
    missing_method as *const (),      // 0x30
    missing_method as *const (),      // 0x38
    set_staging_buffer_size as *const (), // 0x40
    missing_method as *const (),      // 0x48
    create_queue as *const (),        // 0x50
    missing_method as *const (),      // 0x58
    missing_method as *const (),      // 0x60
    missing_method as *const (),      // 0x68
    missing_method as *const (),      // 0x70
    missing_method as *const (),      // 0x78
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
    // SAFETY: `out` is checked non-null and `FACTORY_OBJECT` lives for the process.
    unsafe {
        out.write((&raw const FACTORY_OBJECT).cast::<c_void>().cast_mut());
    }
    S_OK
}

fn log_unknown_factory_iid_once(iid: Option<&Guid>) {
    static LOGGED: OnceLock<()> = OnceLock::new();
    let _ = LOGGED.get_or_init(|| match iid {
        Some(iid) => logging::warn(format_args!("stage=dstorage_unknown_iid iid={iid}")),
        None => logging::warn(format_args!("stage=dstorage_unknown_iid iid=null")),
    });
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
        name: "dstorage",
        dlls: &["xcrdapi.dll"],
        exports: vec![export!(DStorageGetFactory)],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::windows::ffi::OsStrExt;

    fn wide(path: &std::path::Path) -> Vec<u16> {
        path.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    fn factory() -> *mut c_void {
        let mut factory = null_mut();
        assert_eq!(DStorageGetFactory(&FACTORY, &mut factory), S_OK);
        assert!(!factory.is_null());
        factory
    }

    fn diamond_factory_slot(
        factory: *mut c_void,
        index: usize,
    ) -> *const () {
        // SAFETY: factory is a live COM object whose first word is the vtable pointer.
        let vtable = unsafe { *(factory as *const *const *const ()) };
        // SAFETY: the factory vtable has 16 slots.
        unsafe { *vtable.add(index) }
    }

    fn call_factory<T: Copy>(factory: *mut c_void, index: usize) -> T {
        let address = diamond_factory_slot(factory, index);
        assert_eq!(size_of::<T>(), size_of::<*const ()>());
        // SAFETY: caller uses the ABI-compatible slot type.
        unsafe { std::mem::transmute_copy::<*const (), T>(&address) }
    }

    fn object_slot<T: Copy>(object: *mut c_void, index: usize) -> T {
        // SAFETY: `object` is a live COM object whose first word is the vtable pointer.
        let vtable = unsafe { *(object as *const *const *const ()) };
        // SAFETY: `index` is a documented slot of this object's vtable.
        let address = unsafe { *vtable.add(index) };
        assert_eq!(size_of::<T>(), size_of::<*const ()>());
        // SAFETY: caller uses the ABI-compatible slot type.
        unsafe { std::mem::transmute_copy::<*const (), T>(&address) }
    }

    fn queue_slot<T: Copy>(queue: *mut c_void, index: usize) -> T {
        // SAFETY: queue is a live COM object whose first word is the vtable pointer.
        let vtable = unsafe { *(queue as *const *const *const ()) };
        // SAFETY: the queue vtable has 12 slots.
        let address = unsafe { *vtable.add(index) };
        assert_eq!(size_of::<T>(), size_of::<*const ()>());
        // SAFETY: caller uses the ABI-compatible slot type.
        unsafe { std::mem::transmute_copy::<*const (), T>(&address) }
    }

    fn status_slot<T: Copy>(status: *mut c_void, index: usize) -> T {
        // SAFETY: status is a live COM object whose first word is the vtable pointer.
        let vtable = unsafe { *(status as *const *const *const ()) };
        // SAFETY: the status vtable has 5 slots.
        let address = unsafe { *vtable.add(index) };
        assert_eq!(size_of::<T>(), size_of::<*const ()>());
        // SAFETY: caller uses the ABI-compatible slot type.
        unsafe { std::mem::transmute_copy::<*const (), T>(&address) }
    }

    struct Harness {
        path: std::path::PathBuf,
        file: *mut c_void,
        queue: *mut c_void,
        status: *mut c_void,
    }

    impl Harness {
        fn new(name: &str, bytes: &[u8]) -> Self {
            let path = std::env::temp_dir().join(format!(
                "atole-dstorage-{}-{name}.bin",
                std::process::id()
            ));
            std::fs::write(&path, bytes).expect("write temp file");
            let factory = factory();
            let open_file: extern "system" fn(
                *mut c_void,
                *const u16,
                *const Guid,
                *mut *mut c_void,
            ) -> HRESULT = call_factory(factory, 4);
            let wide = wide(&path);
            let mut file = null_mut();
            assert_eq!(
                open_file(factory, wide.as_ptr(), std::ptr::null(), &mut file),
                S_OK
            );
            let create_status: extern "system" fn(
                *mut c_void,
                u32,
                *const c_char,
                *const Guid,
                *mut *mut c_void,
            ) -> HRESULT = call_factory(factory, 5);
            let mut status = null_mut();
            assert_eq!(
                create_status(factory, 8, std::ptr::null(), std::ptr::null(), &mut status),
                S_OK
            );
            let create_queue: extern "system" fn(
                *mut c_void,
                *const c_void,
                *const Guid,
                *mut *mut c_void,
            ) -> HRESULT = call_factory(factory, 10);
            let desc = QueueDesc {
                source_type: 0,
                capacity: 64,
                priority: 0,
                _pad: [0; 5],
                name: std::ptr::null(),
                unknown: 1,
            };
            let mut queue = null_mut();
            assert_eq!(
                create_queue(
                    factory,
                    (&desc as *const QueueDesc).cast(),
                    std::ptr::null(),
                    &mut queue
                ),
                S_OK
            );
            Self {
                path,
                file,
                queue,
                status,
            }
        }

        fn enqueue(&self, request: &Request) {
            let enqueue_request: extern "system" fn(*mut c_void, *const Request) =
                queue_slot(self.queue, 3);
            enqueue_request(self.queue, request);
        }

        fn enqueue_status(&self, index: u32) {
            let enqueue_status: extern "system" fn(*mut c_void, *mut c_void, u32) =
                queue_slot(self.queue, 4);
            enqueue_status(self.queue, self.status, index);
        }

        fn submit(&self) {
            let submit: extern "system" fn(*mut c_void) = queue_slot(self.queue, 6);
            submit(self.queue);
        }

        fn wait_status(&self, index: u32) -> HRESULT {
            let is_complete: extern "system" fn(*mut c_void, u32) -> bool =
                status_slot(self.status, 3);
            let result: extern "system" fn(*mut c_void, u32) -> HRESULT =
                status_slot(self.status, 4);
            for _ in 0..2000 {
                if is_complete(self.status, index) {
                    return result(self.status, index);
                }
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            panic!("status {index} did not complete");
        }
    }

    impl Drop for Harness {
        fn drop(&mut self) {
            let close: extern "system" fn(*mut c_void) = object_slot(self.queue, 8);
            close(self.queue);
            let release_queue: extern "system" fn(*mut c_void) -> u32 = object_slot(self.queue, 2);
            let _ = release_queue(self.queue);
            let release_status: extern "system" fn(*mut c_void) -> u32 = object_slot(self.status, 2);
            let _ = release_status(self.status);
            let release_file: extern "system" fn(*mut c_void) -> u32 = object_slot(self.file, 2);
            let _ = release_file(self.file);
            let _ = std::fs::remove_file(&self.path);
        }
    }

    fn zlib_stream(data: &[u8]) -> Vec<u8> {
        // Minimal stored-block zlib stream so the test needs no compressor.
        let mut out = vec![0x78, 0x01];
        let mut offset = 0usize;
        while offset < data.len() || offset == 0 {
            let chunk = (data.len() - offset).min(0xffff);
            let final_block = offset + chunk >= data.len();
            out.push(u8::from(final_block));
            let len = chunk as u16;
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(&(!len).to_le_bytes());
            out.extend_from_slice(&data[offset..offset + chunk]);
            offset += chunk;
            if data.is_empty() {
                break;
            }
            if final_block {
                break;
            }
        }
        let mut s1 = 1u32;
        let mut s2 = 0u32;
        for &byte in data {
            s1 = (s1 + u32::from(byte)) % 65521;
            s2 = (s2 + s1) % 65521;
        }
        out.extend_from_slice(&((s2 << 16) | s1).to_be_bytes());
        out
    }

    #[test]
    fn plain_copy_request_writes_exact_bytes_and_status_completes_after_submit() {
        let harness = Harness::new("plain", b"0123456789");
        let mut destination = [0u8; 5];
        let request = Request {
            options: 0,
            destination: destination.as_mut_ptr().cast(),
            page_offset: 0,
            destination_size: 5,
            _pad: 0,
            source: harness.file.cast_const(),
            offset: 2,
            source_size: 5,
            intermediate_size: 0,
            tag: 0,
            name: std::ptr::null(),
        };
        harness.enqueue(&request);
        harness.enqueue_status(0);
        let is_complete: extern "system" fn(*mut c_void, u32) -> bool =
            status_slot(harness.status, 3);
        assert!(!is_complete(harness.status, 0));
        harness.submit();
        assert_eq!(harness.wait_status(0), S_OK);
        assert_eq!(&destination, b"23456");
    }

    #[test]
    fn zlib_page_destination_request_writes_exact_bytes_into_physical_pages() {
        let _guard = crate::hle::test_support::lock_globals();
        let mapped = b"page destination zlib payload \x00\xff\x10\x20";
        let compressed = zlib_stream(mapped);
        let mut count = 2usize;
        let mut pages = [0usize; 2];
        assert_eq!(
            super::super::xmem::XMemAllocatePhysicalPages(0, &mut count, pages.as_mut_ptr()),
            1
        );
        // One mapped view of both pages, released at test end.
        let view = super::super::xmem::XMemVirtualAlloc(
            null_mut(),
            2 * PAGE,
            0x2000,
            0,
            0,
        );
        assert!(!view.is_null());
        assert_eq!(
            super::super::xmem::XMemMapPhysicalPages(view, 2, pages.as_ptr()),
            view
        );
        let harness = Harness::new("zlib-page", &compressed);
        // A request whose destination is the page number array and whose
        // payload starts 48 bytes into the first page.
        let destination = [0u8; 2];
        let request = Request {
            options: PAGE_DESTINATION | ZLIB,
            destination: pages.as_mut_ptr().cast(),
            page_offset: 48,
            destination_size: mapped.len() as u32,
            _pad: 0,
            source: harness.file.cast_const(),
            offset: 0,
            source_size: compressed.len() as u32,
            intermediate_size: 0,
            tag: 0,
            name: std::ptr::null(),
        };
        // Keep the page array out of the request's own destination slot: the
        // title points `destination` at its page-number table.
        let _ = destination;
        let request = Request {
            destination: pages.as_mut_ptr().cast(),
            ..request
        };
        harness.enqueue(&request);
        harness.enqueue_status(0);
        harness.submit();
        assert_eq!(harness.wait_status(0), S_OK);
        // SAFETY: `view` is a live mapped two-page range.
        let bytes = unsafe { std::slice::from_raw_parts(view.cast::<u8>(), 2 * PAGE) };
        assert_eq!(&bytes[48..48 + mapped.len()], mapped);
        assert_eq!(bytes[0], 0);
        assert_eq!(bytes[48 + mapped.len()], 0);
        super::super::xmem::XMemFree(view, 0);
        super::super::xmem::XMemFreePhysicalPages(2, pages.as_ptr());
    }

    #[test]
    fn bcpack_page_destination_request_decodes_gdk_vector() {
        let _guard = crate::hle::test_support::lock_globals();
        // GDK BC1 vector from VODKA's synthetic test suite (see bcpack.rs).
        const BC1: [u8; 72] = [
            0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x03, 0x03, 0x03, 0x03, 0x03, 0x03, 0x03,
            0x03, 0x01, 0x01, 0x20, 0x40, 0x20, 0x20, 0x40, 0x20, 0x01, 0x01, 0x04, 0x10, 0x04, 0x04,
            0x10, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x02, 0x05, 0x11, 0x05,
            0x05, 0x11, 0x05, 0x10, 0x10, 0x10, 0x10, 0x03, 0x03, 0x03, 0x03, 0x01, 0x01, 0x01, 0x01,
            0x01, 0x01, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x02, 0x02, 0x02, 0x02,
        ];
        let mut count = 1usize;
        let mut pages = [0usize; 1];
        assert_eq!(
            super::super::xmem::XMemAllocatePhysicalPages(0, &mut count, pages.as_mut_ptr()),
            1
        );
        let view = super::super::xmem::XMemVirtualAlloc(null_mut(), PAGE, 0x2000, 0, 0);
        assert!(!view.is_null());
        assert_eq!(
            super::super::xmem::XMemMapPhysicalPages(view, 1, pages.as_ptr()),
            view
        );
        let harness = Harness::new("bc1-page", &BC1);
        let request = Request {
            options: PAGE_DESTINATION | (1 << 1), // BCPack format 1 (BC1)
            destination: pages.as_mut_ptr().cast(),
            page_offset: 0,
            destination_size: 8,
            _pad: 0,
            source: harness.file.cast_const(),
            offset: 0,
            source_size: BC1.len() as u32,
            intermediate_size: 0,
            tag: 0,
            name: std::ptr::null(),
        };
        harness.enqueue(&request);
        harness.enqueue_status(0);
        harness.submit();
        assert_eq!(harness.wait_status(0), S_OK);
        // SAFETY: `view` is a live mapped page.
        let bytes = unsafe { std::slice::from_raw_parts(view.cast::<u8>(), PAGE) };
        assert_eq!(&bytes[..8], &[0, 0, 0, 0, 0xaa, 0xaa, 0xaa, 0xaa]);
        super::super::xmem::XMemFree(view, 0);
        super::super::xmem::XMemFreePhysicalPages(1, pages.as_ptr());
    }

    #[test]
    fn failed_request_result_reaches_the_next_status() {
        let harness = Harness::new("fail", b"short");
        let mut destination = [0u8; 64];
        let request = Request {
            options: 0,
            destination: destination.as_mut_ptr().cast(),
            page_offset: 0,
            destination_size: destination.len() as u32,
            _pad: 0,
            source: harness.file.cast_const(),
            offset: 0,
            source_size: 64, // past end of the 5-byte file
            intermediate_size: 0,
            tag: 0,
            name: std::ptr::null(),
        };
        harness.enqueue(&request);
        harness.enqueue_status(0);
        harness.submit();
        assert_eq!(harness.wait_status(0), END_OF_FILE);

        let mut destination = [0u8; 5];
        let request = Request {
            destination: destination.as_mut_ptr().cast(),
            destination_size: 5,
            source_size: 5,
            ..request
        };
        harness.enqueue(&request);
        harness.enqueue_status(1);
        harness.submit();
        assert_eq!(harness.wait_status(1), S_OK);
        assert_eq!(&destination, b"short");
    }

    #[test]
    fn queue_close_drains_running_reads_and_enqueue_set_event_signals() {
        use windows_sys::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

        let harness = Harness::new("event", b"hello");
        // SAFETY: creates an auto-reset unnamed event owned by the test.
        let event = unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) };
        assert!(!event.is_null());
        let mut destination = [0u8; 5];
        let request = Request {
            options: 0,
            destination: destination.as_mut_ptr().cast(),
            page_offset: 0,
            destination_size: 5,
            _pad: 0,
            source: harness.file.cast_const(),
            offset: 0,
            source_size: 5,
            intermediate_size: 0,
            tag: 0,
            name: std::ptr::null(),
        };
        harness.enqueue(&request);
        let enqueue_event: extern "system" fn(*mut c_void, HANDLE) = queue_slot(harness.queue, 5);
        enqueue_event(harness.queue, event);
        harness.submit();
        // SAFETY: `event` is a live handle; 2000 ms bound.
        assert_eq!(unsafe { WaitForSingleObject(event, 2000) }, 0);
        assert_eq!(&destination, b"hello");
        // SAFETY: owned event handle no longer used after this point.
        unsafe { windows_sys::Win32::Foundation::CloseHandle(event) };
    }

    #[test]
    fn unsupported_options_and_cancel_propagate_errors() {
        let harness = Harness::new("options", b"0123456789");
        let mut destination = [0u8; 5];
        let request = Request {
            options: 1 << 5, // unsupported transform bit
            destination: destination.as_mut_ptr().cast(),
            page_offset: 0,
            destination_size: 5,
            _pad: 0,
            source: harness.file.cast_const(),
            offset: 2,
            source_size: 5,
            intermediate_size: 0,
            tag: 0,
            name: std::ptr::null(),
        };
        harness.enqueue(&request);
        harness.enqueue_status(0);
        harness.submit();
        assert_eq!(harness.wait_status(0), E_NOTIMPL);

        // CancelRequestsWithTag cancels a queued request whose tag matches.
        let mut destination = [0u8; 5];
        let tagged = Request {
            options: 0,
            destination: destination.as_mut_ptr().cast(),
            page_offset: 0,
            destination_size: 5,
            _pad: 0,
            source: harness.file.cast_const(),
            offset: 2,
            source_size: 5,
            intermediate_size: 0,
            tag: 0x42,
            name: std::ptr::null(),
        };
        harness.enqueue(&tagged);
        let cancel: extern "system" fn(*mut c_void, u64, u64) = queue_slot(harness.queue, 7);
        cancel(harness.queue, 0xff, 0x42);
        harness.enqueue_status(1);
        harness.submit();
        assert_eq!(harness.wait_status(1), E_ABORT);
        assert_eq!(&destination, &[0u8; 5]);
    }

    #[test]
    fn write_memory_source_copies_and_bad_pointer_fails() {
        let harness = Harness::new("memsrc", b"unused");
        let source = b"memory-source";
        let mut destination = [0u8; 13];
        let request = Request {
            options: MEMORY_SOURCE,
            destination: destination.as_mut_ptr().cast(),
            page_offset: 0,
            destination_size: destination.len() as u32,
            _pad: 0,
            source: source.as_ptr().cast(),
            offset: 0,
            source_size: source.len() as u32,
            intermediate_size: 0,
            tag: 0,
            name: std::ptr::null(),
        };
        harness.enqueue(&request);
        harness.enqueue_status(0);
        harness.submit();
        assert_eq!(harness.wait_status(0), S_OK);
        assert_eq!(&destination, source);

        let mut destination = [0u8; 4];
        let bad = Request {
            destination: destination.as_mut_ptr().cast(),
            destination_size: 4,
            source_size: 4,
            source: 0x10usize as *const c_void,
            ..request
        };
        harness.enqueue(&bad);
        harness.enqueue_status(1);
        harness.submit();
        assert_eq!(harness.wait_status(1), E_INVALIDARG);
    }
}
