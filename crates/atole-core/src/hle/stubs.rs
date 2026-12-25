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
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use windows_sys::core::HRESULT;
use windows_sys::Win32::Foundation::{
    E_FAIL, E_INVALIDARG, E_NOINTERFACE, E_NOTIMPL, E_OUTOFMEMORY, INVALID_HANDLE_VALUE, S_OK,
};

use super::xgameruntime::Guid;
use super::{HleExport, HleModule};
use crate::logging;
use crate::memory::admit_global_allocation;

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

// --- acphal.dll ------------------------------------------------------------
//
// The title builds a `SHAPE_CONTEXTS` record and later hands its pointers to
// ACP. Host memory with synthetic 32-bit APU addresses is enough for audio
// context allocation; device-side APU/DSP execution stays stubbed.

const APU_ADDRESS_BASE: u32 = 0x4000_0000;
const APU_MAX_KIND_BYTES: usize = 64 * 1024 * 1024;

/// `SHAPE_CONTEXTS` field offsets: count, host pointer, APU address and the
/// size of one context for SRC, EQ/Comp, Filt/Vol, DMA, XMA and PCM.
const SHAPE_CONTEXT_KINDS: [(usize, usize, usize, usize); 6] = [
    (0x00, 0x18, 0x48, 32),
    (0x04, 0x20, 0x4c, 160),
    (0x08, 0x28, 0x50, 32),
    (0x0c, 0x30, 0x54, 16),
    (0x10, 0x38, 0x58, 64),
    (0x14, 0x40, 0x5c, 32),
];

#[derive(Clone, Copy)]
struct ApuBlock {
    host: usize,
    size: usize,
    apu: u32,
    align: usize,
    from_contexts: bool,
}

struct ApuState {
    heap: Option<(u32, u32)>,
    next_apu: u32,
    blocks: Vec<ApuBlock>,
}

impl ApuState {
    const fn new() -> Self {
        Self {
            heap: None,
            next_apu: APU_ADDRESS_BASE,
            blocks: Vec::new(),
        }
    }

    fn allocate(&mut self, size: usize, align: usize, from_contexts: bool) -> Option<(usize, u32)> {
        let size = size.max(1);
        let layout_align = align.max(64).next_power_of_two();
        let layout = std::alloc::Layout::from_size_align(size, layout_align).ok()?;
        // SAFETY: `layout` is a valid non-zero-size layout.
        let host = unsafe { std::alloc::alloc_zeroed(layout) } as usize;
        if host == 0 {
            return None;
        }
        let apu_align = layout_align.min(0x10000) as u32;
        let apu = (self.next_apu.checked_add(apu_align - 1)?) & !(apu_align - 1);
        let next = apu.checked_add(size as u32)?;
        if next > 0xf000_0000 {
            // SAFETY: `host` came from `alloc_zeroed` with `layout`.
            unsafe { std::alloc::dealloc(host as *mut u8, layout) };
            return None;
        }
        self.next_apu = next;
        self.blocks.push(ApuBlock {
            host,
            size,
            apu,
            align: layout_align,
            from_contexts,
        });
        Some((host, apu))
    }

    fn find_virtual(&self, ptr: usize) -> Option<&ApuBlock> {
        self.blocks
            .iter()
            .find(|b| ptr >= b.host && ptr - b.host < b.size)
    }

    fn find_apu(&self, apu: u32) -> Option<&ApuBlock> {
        self.blocks
            .iter()
            .find(|b| apu >= b.apu && ((apu - b.apu) as usize) < b.size)
    }

    fn free_host(&mut self, host: usize) {
        if let Some(index) = self.blocks.iter().position(|b| b.host == host) {
            let block = self.blocks.swap_remove(index);
            dealloc_apu_block(&block);
        }
    }

    fn free_contexts(&mut self) -> usize {
        let mut count = 0;
        self.blocks.retain(|b| {
            if b.from_contexts {
                dealloc_apu_block(b);
                count += 1;
                false
            } else {
                true
            }
        });
        count
    }
}

fn dealloc_apu_block(block: &ApuBlock) {
    let layout = std::alloc::Layout::from_size_align(block.size, block.align)
        .expect("ApuBlock layout was validated at allocation");
    // SAFETY: `block.host` was allocated with this exact layout.
    unsafe { std::alloc::dealloc(block.host as *mut u8, layout) };
}

fn apu_state() -> std::sync::MutexGuard<'static, ApuState> {
    static STATE: OnceLock<Mutex<ApuState>> = OnceLock::new();
    STATE
        .get_or_init(|| Mutex::new(ApuState::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

pub extern "system" fn AcpHalAllocateShapeContexts(contexts: *mut c_void) -> HRESULT {
    if contexts.is_null() {
        return E_INVALIDARG;
    }
    let mut counts = [0u32; 6];
    for (index, (count_off, ptr_off, apu_off, _)) in SHAPE_CONTEXT_KINDS.iter().enumerate() {
        // SAFETY: `contexts` is the caller's readable and writable SHAPE_CONTEXTS record.
        unsafe {
            counts[index] = (contexts.cast::<u8>().add(*count_off)).cast::<u32>().read_unaligned();
            (contexts.cast::<u8>().add(*ptr_off))
                .cast::<usize>()
                .write_unaligned(0);
            (contexts.cast::<u8>().add(*apu_off))
                .cast::<u32>()
                .write_unaligned(0);
        }
    }
    if counts.iter().any(|&c| c as usize > 0x10000) {
        return E_INVALIDARG;
    }
    let mut total_bytes = 0usize;
    for (index, (_, _, _, elem)) in SHAPE_CONTEXT_KINDS.iter().enumerate() {
        let count = counts[index] as usize;
        if count == 0 {
            continue;
        }
        let Some(bytes) = count.checked_mul(*elem).filter(|&n| n <= APU_MAX_KIND_BYTES) else {
            return E_OUTOFMEMORY;
        };
        let Some(total) = total_bytes.checked_add(bytes) else {
            return E_OUTOFMEMORY;
        };
        total_bytes = total;
    }
    if total_bytes > 0 && !admit_global_allocation(total_bytes, "AcpHalAllocateShapeContexts") {
        return E_OUTOFMEMORY;
    }
    let mut state = apu_state();
    let mut allocated: Vec<(usize, usize, u32)> = Vec::new();
    let mut result = S_OK;
    for (index, (_, ptr_off, _apu_off, elem)) in SHAPE_CONTEXT_KINDS.iter().enumerate() {
        let count = counts[index] as usize;
        if count == 0 {
            continue;
        }
        let Some(bytes) = count.checked_mul(*elem).filter(|&n| n <= APU_MAX_KIND_BYTES) else {
            result = E_OUTOFMEMORY;
            break;
        };
        let Some((host, apu)) = state.allocate(bytes, 0x100, true) else {
            result = E_OUTOFMEMORY;
            break;
        };
        allocated.push((*ptr_off, host, apu));
    }
    if result < 0 {
        // Roll back any arrays allocated for this record.
        for &(_, host, _) in &allocated {
            state.free_host(host);
        }
        return result;
    }
    for &(ptr_off, host, apu) in &allocated {
        // SAFETY: the offsets are within the 0x60-byte SHAPE_CONTEXTS record.
        unsafe {
            (contexts.cast::<u8>().add(ptr_off))
                .cast::<usize>()
                .write_unaligned(host);
        }
        let (_, _, apu_off, _) = SHAPE_CONTEXT_KINDS
            .iter()
            .find(|(_, ptr, _, _)| *ptr == ptr_off)
            .expect("allocated pointer field belongs to a kind");
        // SAFETY: the offsets are within the 0x60-byte SHAPE_CONTEXTS record.
        unsafe {
            (contexts.cast::<u8>().add(*apu_off))
                .cast::<u32>()
                .write_unaligned(apu);
        }
    }
    if !allocated.is_empty() {
        logging::info(format_args!(
            "stage=acphal_shape_contexts allocated={} counts={:?}",
            allocated.len(),
            counts
        ));
    }
    S_OK
}

#[repr(C)]
struct AcpChannel {
    vtable: *const (),
    refs: AtomicU32,
    disconnect_pending: AtomicBool,
}

extern "system" fn acp_connect(
    this: *mut c_void,
    command_limit: u32,
    message_limit: u32,
) -> HRESULT {
    if let Some(channel) = acp_channel(this) {
        channel
            .disconnect_pending
            .store(false, Ordering::Release);
        logging::info(format_args!(
            "stage=acphal_connect commands={command_limit} messages={message_limit}"
        ));
    }
    S_OK
}

extern "system" fn acp_disconnect(this: *mut c_void) -> HRESULT {
    if let Some(channel) = acp_channel(this) {
        channel
            .disconnect_pending
            .store(true, Ordering::Release);
        logging::info(format_args!("stage=acphal_disconnect"));
    }
    S_OK
}

extern "system" fn acp_submit_command(
    _this: *mut c_void,
    command: u32,
    command_id: u64,
    audio_frame: u32,
    _data: *const c_void,
    notification: u32,
) -> HRESULT {
    static LOGGED: AtomicU32 = AtomicU32::new(0);
    if LOGGED.fetch_add(1, Ordering::Relaxed) < 4 {
        logging::info(format_args!(
            "stage=acphal_submit command=0x{command:x} id=0x{command_id:x} frame={audio_frame:#x} notification=0x{notification:x}"
        ));
    }
    S_OK
}

extern "system" fn acp_pop_message(this: *mut c_void, message: *mut c_void) -> u8 {
    let Some(channel) = acp_channel(this) else {
        return 0;
    };
    if !channel
        .disconnect_pending
        .swap(false, Ordering::AcqRel)
    {
        return 0;
    }
    if !message.is_null() {
        // SAFETY: the caller passes an ACP_MESSAGE buffer of at least 24 bytes.
        unsafe {
            std::ptr::write_bytes(message.cast::<u8>(), 0, 24);
            (message.cast::<u32>()).write_unaligned(0x80);
        }
    }
    1
}

extern "system" fn acp_get_num_messages(_this: *mut c_void) -> u32 {
    0
}

extern "system" fn acp_release(this: *mut c_void) -> u32 {
    let Some(channel) = acp_channel(this) else {
        return 0;
    };
    let old = {
        let mut cur = channel.refs.load(Ordering::Acquire);
        loop {
            if cur == 0 {
                // Stray release: fail closed without freeing twice.
                return 0;
            }
            match channel
                .refs
                .compare_exchange_weak(cur, cur - 1, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => break cur,
                Err(observed) => cur = observed,
            }
        }
    };
    if old == 1 {
        // SAFETY: the last reference was released; the object came from `Box::into_raw`.
        unsafe { drop(Box::from_raw(this as *mut AcpChannel)) };
        0
    } else {
        old - 1
    }
}

extern "system" fn acp_stub_slot(_this: *mut c_void) -> HRESULT {
    S_OK
}

static ACP_VTABLE: Table<8> = Table([
    acp_connect as *const (),
    acp_disconnect as *const (),
    acp_submit_command as *const (),
    acp_pop_message as *const (),
    acp_get_num_messages as *const (),
    acp_release as *const (),
    acp_stub_slot as *const (),
    acp_stub_slot as *const (),
]);

fn acp_channel(this: *mut c_void) -> Option<&'static AcpChannel> {
    if this.is_null() {
        return None;
    }
    // SAFETY: `this` is an AcpChannel created by `AcpHalCreate` and stays
    // allocated while a live reference exists.
    Some(unsafe { &*(this as *const AcpChannel) })
}

pub extern "system" fn AcpHalCreate(out: *mut *mut c_void) -> HRESULT {
    if out.is_null() {
        return E_INVALIDARG;
    }
    let channel = Box::into_raw(Box::new(AcpChannel {
        vtable: &ACP_VTABLE as *const Table<8> as *const (),
        refs: AtomicU32::new(1),
        disconnect_pending: AtomicBool::new(false),
    }));
    // SAFETY: `out` was checked non-null and receives an owned interface pointer.
    unsafe { out.write(channel.cast()) };
    logging::info(format_args!("stage=acphal_create channel=0x{:x}", channel as usize));
    S_OK
}

pub extern "system" fn AcpHalReleaseShapeContexts() -> HRESULT {
    let freed = apu_state().free_contexts();
    logging::info(format_args!("stage=acphal_release_shape_contexts freed={freed}"));
    S_OK
}

pub extern "system" fn ApuAlloc(
    out: *mut *mut c_void,
    apu: *mut u32,
    size: u32,
    align: u32,
    _flags: u32,
) -> HRESULT {
    write_zero_u32(apu);
    if out.is_null() || size == 0 {
        return E_INVALIDARG;
    }
    if !admit_global_allocation(size as usize, "ApuAlloc") {
        write_null(out);
        write_zero_u32(apu);
        return E_OUTOFMEMORY;
    }
    let mut state = apu_state();
    let Some((host, address)) = state.allocate(size as usize, align as usize, false) else {
        write_null(out);
        return E_OUTOFMEMORY;
    };
    // SAFETY: `out` was checked non-null and `apu` was checked by `write_zero_u32`.
    unsafe {
        out.write(host as *mut c_void);
    }
    if !apu.is_null() {
        // SAFETY: caller passed a writable APU address slot.
        unsafe { apu.write(address) };
    }
    S_OK
}

pub extern "system" fn ApuCreateHeap(cached: u32, non_cached: u32) -> HRESULT {
    let mut state = apu_state();
    if state.heap.is_none() {
        state.heap = Some((cached, non_cached));
        logging::info(format_args!(
            "stage=apu_create_heap cached=0x{cached:x} non_cached=0x{non_cached:x}"
        ));
    }
    S_OK
}

pub extern "system" fn ApuFree(ptr: *mut c_void) -> HRESULT {
    if !ptr.is_null() {
        apu_state().free_host(ptr as usize);
    }
    S_OK
}

pub extern "system" fn ApuIsVirtualAddressValid(ptr: *const c_void, _align: u32) -> bool {
    !ptr.is_null() && apu_state().find_virtual(ptr as usize).is_some()
}

pub extern "system" fn ApuMapApuAddress(apu: u32) -> *mut c_void {
    let state = apu_state();
    state
        .find_apu(apu)
        .map_or(null_mut(), |b| (b.host + (apu - b.apu) as usize) as *mut c_void)
}

pub extern "system" fn ApuMapVirtualAddress(ptr: *const c_void) -> u32 {
    let state = apu_state();
    let Some(block) = state.find_virtual(ptr as usize) else {
        return 0;
    };
    block
        .apu
        .wrapping_add((ptr as usize - block.host) as u32)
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

// --- gameinput.dll ---------------------------------------------------------

const READING_NOT_FOUND: HRESULT = 0x838A_0003_u32 as i32;
const DEVICE_NOT_FOUND: HRESULT = 0x838A_0002_u32 as i32;

#[allow(dead_code)]
#[repr(transparent)]
struct Table<const N: usize>([*const (); N]);
// SAFETY: function addresses only.
unsafe impl<const N: usize> Sync for Table<N> {}

#[allow(dead_code)]
#[repr(C)]
struct GameInputObject {
    vtable: &'static Table<22>,
}

extern "system" fn no_interface(
    _this: *const c_void,
    _iid: *const c_void,
    out: *mut *mut c_void,
) -> HRESULT {
    write_null(out);
    E_NOINTERFACE
}

extern "system" fn add_ref(_this: *const c_void) -> u32 {
    1
}

extern "system" fn timestamp(_this: *const c_void) -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_micros() as u64
}

extern "system" fn current_reading(
    _this: *const c_void,
    _kind: u32,
    _device: *const c_void,
    out: *mut *mut c_void,
) -> HRESULT {
    write_null(out);
    READING_NOT_FOUND
}

extern "system" fn next_reading(
    _this: *const c_void,
    _reference: *const c_void,
    _kind: u32,
    _device: *const c_void,
    out: *mut *mut c_void,
) -> HRESULT {
    write_null(out);
    READING_NOT_FOUND
}

extern "system" fn previous_reading(
    _this: *const c_void,
    _reference: *const c_void,
    _kind: u32,
    _device: *const c_void,
    out: *mut *mut c_void,
) -> HRESULT {
    write_null(out);
    READING_NOT_FOUND
}

extern "system" fn temporal_reading(
    _this: *const c_void,
    _time: u64,
    _device: *const c_void,
    out: *mut *mut c_void,
) -> HRESULT {
    write_null(out);
    READING_NOT_FOUND
}

static NEXT_TOKEN: AtomicU64 = AtomicU64::new(1);

fn write_token(out: *mut u64) -> HRESULT {
    if !out.is_null() {
        // SAFETY: out is checked non-null and callers pass a pointer-sized u64 token slot.
        unsafe { out.write(NEXT_TOKEN.fetch_add(1, Ordering::Relaxed)) };
    }
    S_OK
}

extern "system" fn register_reading(
    _this: *const c_void,
    _device: *const c_void,
    _kind: u32,
    _threshold: f32,
    _context: *mut c_void,
    _callback: *const c_void,
    out: *mut u64,
) -> HRESULT {
    write_token(out)
}

#[allow(clippy::too_many_arguments)]
extern "system" fn register_device(
    _this: *const c_void,
    _device: *const c_void,
    _kind: u32,
    _status: u32,
    _enumeration: u32,
    _context: *mut c_void,
    callback: *const c_void,
    out: *mut u64,
) -> HRESULT {
    if callback.is_null() {
        return E_INVALIDARG;
    }
    write_token(out)
}

extern "system" fn register_other(
    _this: *const c_void,
    _device: *const c_void,
    _context: *mut c_void,
    _callback: *const c_void,
    out: *mut u64,
) -> HRESULT {
    write_token(out)
}

extern "system" fn stop_callback(_this: *const c_void, _token: u64) {}

extern "system" fn unregister_callback(_this: *const c_void, _token: u64, _timeout: u64) -> bool {
    true
}

extern "system" fn create_dispatcher(_this: *const c_void, out: *mut *mut c_void) -> HRESULT {
    note_stub("gameinput!create_dispatcher");
    write_null(out);
    E_NOTIMPL
}

extern "system" fn create_aggregate(
    _this: *const c_void,
    _kind: u32,
    out: *mut *mut c_void,
) -> HRESULT {
    note_stub("gameinput!create_aggregate");
    write_null(out);
    E_NOTIMPL
}

extern "system" fn find_by_id(
    _this: *const c_void,
    _id: *const [u8; 32],
    out: *mut *mut c_void,
) -> HRESULT {
    write_null(out);
    DEVICE_NOT_FOUND
}

extern "system" fn find_device(
    _this: *const c_void,
    _value: *const c_void,
    out: *mut *mut c_void,
) -> HRESULT {
    write_null(out);
    DEVICE_NOT_FOUND
}

extern "system" fn enable_oem_device(
    _this: *const c_void,
    _vendor: u16,
    _product: u16,
    _interface: u8,
    _collection: u8,
) -> HRESULT {
    S_OK
}

extern "system" fn set_focus_policy(_this: *const c_void, _policy: u32) {}

static INPUT: Table<22> = Table([
    no_interface as *const (),        // 0x00
    add_ref as *const (),             // 0x08 AddRef
    add_ref as *const (),             // 0x10 Release
    timestamp as *const (),           // 0x18
    current_reading as *const (),     // 0x20
    next_reading as *const (),        // 0x28
    previous_reading as *const (),    // 0x30
    temporal_reading as *const (),    // 0x38
    register_reading as *const (),    // 0x40
    register_device as *const (),     // 0x48
    register_other as *const (),      // 0x50
    register_other as *const (),      // 0x58
    stop_callback as *const (),       // 0x60
    unregister_callback as *const (), // 0x68
    create_dispatcher as *const (),   // 0x70
    create_aggregate as *const (),    // 0x78
    find_by_id as *const (),          // 0x80
    find_device as *const (),         // 0x88
    find_device as *const (),         // 0x90
    find_device as *const (),         // 0x98
    enable_oem_device as *const (),   // 0xa0
    set_focus_policy as *const (),    // 0xa8
]);

static GAMEINPUT_OBJECT: GameInputObject = GameInputObject { vtable: &INPUT };

/// `gameinput.dll` export `#1` (`GameInputCreate`).
pub extern "system" fn GameInputCreate(out: *mut *mut c_void) -> HRESULT {
    if out.is_null() {
        return E_INVALIDARG;
    }
    static LOGGED: OnceLock<()> = OnceLock::new();
    let _ = LOGGED.get_or_init(|| {
        logging::warn(format_args!(
            "stage=stub_export name=gameinput!#1 result=S_OK"
        ));
    });
    // SAFETY: `out` is checked non-null and callers pass a pointer-sized out slot; `GAMEINPUT_OBJECT` is a static repr(C) object that lives for the process.
    unsafe {
        out.write((&raw const GAMEINPUT_OBJECT).cast::<c_void>().cast_mut());
    }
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
        dlls: &[
            "xg_xs.dll",
            "xapu.dll",
            "chad.dll",
            "acphal.dll",
            "xcrdapi.dll",
            "gameinput.dll",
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
            export!(AcpHalAllocateShapeContexts),
            export!(AcpHalCreate),
            export!(AcpHalReleaseShapeContexts),
            export!(ApuAlloc),
            export!(ApuCreateHeap),
            export!(ApuFree),
            export!(ApuIsVirtualAddressValid),
            export!(ApuMapApuAddress),
            export!(ApuMapVirtualAddress),
            export!(DStorageGetFactory),
            HleExport {
                name: "#1",
                address: GameInputCreate as *const () as usize,
            },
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

        let mut object: *mut c_void = std::ptr::dangling_mut();
        let mut apu = 4u32;
        assert_eq!(ApuAlloc(&mut object, &mut apu, 64, 16, 0), S_OK);
        assert!(!object.is_null());
        assert_ne!(apu, 0);
        assert!(ApuIsVirtualAddressValid(object, 0));
        assert_eq!(ApuMapVirtualAddress(object), apu);
        assert_eq!(ApuMapApuAddress(apu), object);
        assert_eq!(ApuFree(object), S_OK);
        assert!(!ApuIsVirtualAddressValid(object, 0));
        assert!(ApuMapApuAddress(apu).is_null());
        assert_eq!(ApuMapVirtualAddress(object), 0);

        assert_eq!(AcpHalCreate(&mut object), S_OK);
        assert!(!object.is_null());
        assert_eq!(AcpHalAllocateShapeContexts(null_mut()), E_INVALIDARG);
        assert_eq!(AcpHalReleaseShapeContexts(), S_OK);
        assert_eq!(ApuCreateHeap(1, 1), S_OK);
        ApuFree(null_mut());

        let initial = std::ptr::dangling_mut::<c_void>();
        let mut out = initial;
        assert_eq!(
            DStorageGetFactory(std::ptr::null(), &mut out),
            E_NOINTERFACE
        );
        assert_eq!(out, initial);
        out = std::ptr::dangling_mut::<c_void>();
        assert_eq!(GameInputCreate(&mut out), S_OK);
        assert!(!out.is_null());
        assert_eq!(GameInputCreate(null_mut()), E_INVALIDARG);
    }

    #[test]
    fn acphal_channel_vtable_connect_submit_disconnect() {
        let mut object = null_mut();
        assert_eq!(AcpHalCreate(&mut object), S_OK);
        assert!(!object.is_null());
        // SAFETY: AcpHalCreate returned a live AcpChannel whose first word is its vtable pointer.
        let vtable = unsafe { *(object as *const usize) };
        // SAFETY: the vtable has eight slots and the slot functions have the signatures used here.
        let slot = |index: usize| -> usize {
            unsafe { *(vtable as *const usize).add(index) }
        };
        let connect: extern "system" fn(*mut c_void, u32, u32) -> HRESULT =
            unsafe { std::mem::transmute(slot(0)) };
        let disconnect: extern "system" fn(*mut c_void) -> HRESULT =
            unsafe { std::mem::transmute(slot(1)) };
        let submit: extern "system" fn(*mut c_void, u32, u64, u32, *const c_void, u32) -> HRESULT =
            unsafe { std::mem::transmute(slot(2)) };
        let pop: extern "system" fn(*mut c_void, *mut c_void) -> u8 =
            unsafe { std::mem::transmute(slot(3)) };
        let release: extern "system" fn(*mut c_void) -> u32 =
            unsafe { std::mem::transmute(slot(5)) };
        assert_eq!(connect(object, 0x1000, 0x1000), S_OK);
        assert_eq!(submit(object, 2, 0xf0f0_f0f0, 0xffff_ffff, std::ptr::null(), 0), S_OK);
        let mut message = [0u8; 24];
        assert_eq!(pop(object, message.as_mut_ptr().cast()), 0);
        assert_eq!(disconnect(object), S_OK);
        assert_eq!(pop(object, message.as_mut_ptr().cast()), 1);
        assert_eq!(message[0], 0x80);
        assert_eq!(release(object), 0);
    }

    #[test]
    fn acphal_shape_contexts_allocate_and_map() {
        let _guard = crate::hle::test_support::lock_globals();
        let mut record = [0u8; 0x60];
        // SAFETY: the record is 0x60 bytes and the count field for XMA is at 0x10.
        unsafe { (record.as_mut_ptr().add(0x10) as *mut u32).write_unaligned(2) };
        assert_eq!(
            AcpHalAllocateShapeContexts(record.as_mut_ptr().cast()),
            S_OK
        );
        // SAFETY: the pointer field for XMA is at 0x38 and the APU field at 0x58.
        let (ptr, apu) = unsafe {
            (
                (record.as_ptr().add(0x38) as *const usize).read_unaligned() as *mut c_void,
                (record.as_ptr().add(0x58) as *const u32).read_unaligned(),
            )
        };
        assert!(!ptr.is_null());
        assert_ne!(apu, 0);
        assert!(ApuIsVirtualAddressValid(ptr, 0));
        assert_eq!(ApuMapApuAddress(apu), ptr);
        assert_eq!(ApuMapVirtualAddress(ptr), apu);
        assert_eq!(AcpHalReleaseShapeContexts(), S_OK);
        assert!(!ApuIsVirtualAddressValid(ptr, 0));
    }

    #[test]
    fn gameinput_object_exposes_minimal_vtable() {
        let mut object = null_mut();
        assert_eq!(GameInputCreate(&mut object), S_OK);
        assert!(!object.is_null());
        // SAFETY: GameInputCreate returned a non-null pointer to the static repr(C) GameInputObject whose first word is the vtable pointer.
        let first_word = unsafe { *object.cast::<usize>() };
        assert_eq!(first_word, INPUT.0.as_ptr() as usize);

        let release_addr = INPUT.0[2];
        // SAFETY: slot 2 of the table is `add_ref` with signature extern "system" fn(*const c_void) -> u32, and the table stores valid function addresses.
        let release: extern "system" fn(*const c_void) -> u32 = unsafe {
            std::mem::transmute::<*const (), extern "system" fn(*const c_void) -> u32>(release_addr)
        };
        assert_eq!(release(object), 1);

        let mut token = 0u64;
        let callback = c"device-callback".as_ptr().cast::<c_void>();
        assert_eq!(
            register_device(
                std::ptr::null(),
                std::ptr::null(),
                0,
                0,
                0,
                null_mut(),
                std::ptr::null(),
                &mut token
            ),
            E_INVALIDARG
        );
        assert_eq!(token, 0);
        assert_eq!(
            register_device(
                std::ptr::null(),
                std::ptr::null(),
                0,
                0,
                0,
                null_mut(),
                callback,
                &mut token
            ),
            S_OK
        );
        assert_ne!(token, 0);

        let mut reading = std::ptr::dangling_mut::<c_void>();
        assert_eq!(
            current_reading(std::ptr::null(), 0, std::ptr::null(), &mut reading),
            READING_NOT_FOUND
        );
        assert!(reading.is_null());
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

    #[test]
    fn watchdog_limits_reject_apu_alloc_and_shape_contexts_cleanly() {
        let _guard = crate::hle::test_support::lock_globals();
        let _ = AcpHalReleaseShapeContexts();
        let baseline_blocks = apu_state().blocks.len();

        let mut out = std::ptr::dangling_mut::<c_void>();
        let mut apu = 0xdead_beefu32;
        {
            let _deny = crate::memory::deny_global_watchdog_for_test();
            assert_eq!(ApuAlloc(&mut out, &mut apu, 4096, 64, 0), E_OUTOFMEMORY);
            assert!(out.is_null());
            assert_eq!(apu, 0);
            assert_eq!(apu_state().blocks.len(), baseline_blocks);

            let mut record = [0u8; 0x60];
            let counts = [1u32, 2, 1, 1, 1, 1];
            for (index, (count_off, ptr_off, apu_off, _)) in
                SHAPE_CONTEXT_KINDS.iter().enumerate()
            {
                // SAFETY: the offsets lie inside the 0x60-byte SHAPE_CONTEXTS record.
                unsafe {
                    (record.as_mut_ptr().add(*count_off) as *mut u32)
                        .write_unaligned(counts[index]);
                    (record.as_mut_ptr().add(*ptr_off) as *mut usize)
                        .write_unaligned(0x1111_1111);
                    (record.as_mut_ptr().add(*apu_off) as *mut u32)
                        .write_unaligned(0x2222_2222);
                }
            }
            assert_eq!(
                AcpHalAllocateShapeContexts(record.as_mut_ptr().cast()),
                E_OUTOFMEMORY
            );
            for (_, ptr_off, apu_off, _) in SHAPE_CONTEXT_KINDS.iter() {
                // SAFETY: the offsets lie inside the 0x60-byte SHAPE_CONTEXTS record.
                let (ptr, apu_value) = unsafe {
                    (
                        (record.as_ptr().add(*ptr_off) as *const usize).read_unaligned(),
                        (record.as_ptr().add(*apu_off) as *const u32).read_unaligned(),
                    )
                };
                assert_eq!(ptr, 0);
                assert_eq!(apu_value, 0);
            }
            assert_eq!(apu_state().blocks.len(), baseline_blocks);
        }

        // Normal paths still succeed once the denial override is gone.
        assert_eq!(ApuAlloc(&mut out, &mut apu, 64, 16, 0), S_OK);
        assert!(!out.is_null());
        assert_ne!(apu, 0);
        assert_eq!(apu_state().blocks.len(), baseline_blocks + 1);
        assert_eq!(ApuFree(out), S_OK);
        assert_eq!(apu_state().blocks.len(), baseline_blocks);

        let mut record = [0u8; 0x60];
        // SAFETY: the XMA count field is at offset 0x10 of the 0x60-byte record.
        unsafe { (record.as_mut_ptr().add(0x10) as *mut u32).write_unaligned(2) };
        assert_eq!(AcpHalAllocateShapeContexts(record.as_mut_ptr().cast()), S_OK);
        assert_eq!(apu_state().blocks.len(), baseline_blocks + 1);
        assert_eq!(AcpHalReleaseShapeContexts(), S_OK);
        assert_eq!(apu_state().blocks.len(), baseline_blocks);
    }
}
