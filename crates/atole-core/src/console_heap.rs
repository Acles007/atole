//! Console descriptor-heap COM object wrapping a real PC `ID3D12DescriptorHeap`.
//!
//! The console `ID3D12DescriptorHeap` ABI returns `D3D12_CPU_DESCRIPTOR_HANDLE`
//! and `D3D12_GPU_DESCRIPTOR_HANDLE` by value in `rax`, while the PC runtime
//! returns those structs through a hidden out-pointer in `rdx`. This wrapper
//! adapts those two methods (and `GetDesc`/`GetDevice`/lifecycle) while keeping
//! the real PC heap for descriptor storage.

use core::ffi::c_void;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};

use mh_d3d12_raw::guids::{
    guid_eq, IID_ID3D12_DESCRIPTOR_HEAP, IID_ID3D12_DEVICE_CHILD, IID_ID3D12_OBJECT,
    IID_ID3D12_PAGEABLE, IID_IUNKNOWN,
};
use mh_d3d12_raw::types::{
    D3D12CpuDescriptorHandle, D3D12DescriptorHeapDesc, D3D12GpuDescriptorHandle,
};
use windows_sys::core::{GUID, HRESULT};
use windows_sys::Win32::Foundation::{E_FAIL, E_NOINTERFACE, E_NOTIMPL, S_OK};

use crate::logging;

const VTABLE_LEN: usize = 24;
const SLOT_QUERY: usize = 0;
const SLOT_ADD_REF: usize = 1;
const SLOT_RELEASE: usize = 2;
const SLOT_GET_DEVICE: usize = 7;
const SLOT_GET_DESC: usize = 8;
const SLOT_CPU_START: usize = 9;
const SLOT_GPU_START: usize = 10;
const PC_SLOT_RELEASE: usize = 2;
const PC_SLOT_GET_DEVICE: usize = 7;
const PC_SLOT_CPU_START: usize = 9;
const PC_SLOT_GPU_START: usize = 10;

#[repr(C)]
struct HeapState {
    pc_heap: *mut c_void,
    desc: D3D12DescriptorHeapDesc,
    stored_iid: GUID,
    /// First CPU handle exposed to the title (its placement address when it
    /// supplied one, otherwise the PC heap's own CPU start).
    title_start: u64,
    title_end: u64,
    pc_cpu_start: u64,
    pc_gpu_start: u64,
    step: u64,
}

#[repr(C)]
struct ConsoleHeap {
    functions: *const *const (),
    bits: u32,
    refs: AtomicU32,
    state: *mut HeapState,
}

const _: () = assert!(core::mem::offset_of!(ConsoleHeap, functions) == 0);
const _: () = assert!(core::mem::offset_of!(ConsoleHeap, bits) == 8);
const _: () = assert!(core::mem::offset_of!(ConsoleHeap, refs) == 12);

#[derive(Clone, Copy)]
pub(crate) struct HeapRecord {
    pc_heap: usize,
    title_start: u64,
    title_end: u64,
    pc_cpu_start: u64,
    pc_gpu_start: u64,
    step: u64,
    count: u32,
    kind: u32,
}

/// Result of translating a title GPU (or misused CPU/placement) descriptor
/// handle into the real PC heap's shader-visible GPU handle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GpuHandleTranslation {
    /// PC GPU descriptor handle of the translated slot (`pc_gpu_start +
    /// base_slot * step`).
    pub host_gpu: u64,
    /// Descriptor slot index inside the heap.
    pub base_slot: u32,
    /// Heap type: 0 = CBV/SRV/UAV views (32-byte slots), 1 = samplers
    /// (16-byte slots).
    pub kind: u32,
    pub step: u64,
    pub heap_count: u32,
    pub pc_cpu_start: u64,
    pub pc_gpu_start: u64,
    /// First CPU handle the title sees (its placement address when supplied).
    pub title_start: u64,
}

fn translate_gpu_in(record: &HeapRecord, handle: u64) -> Option<GpuHandleTranslation> {
    if handle == 0 || record.step == 0 || record.pc_gpu_start == 0 || record.count == 0 {
        return None;
    }
    let span = record.step.checked_mul(u64::from(record.count))?;
    let make = |index: u32, host_gpu: u64| {
        (index < record.count).then_some(GpuHandleTranslation {
            host_gpu,
            base_slot: index,
            kind: record.kind,
            step: record.step,
            heap_count: record.count,
            pc_cpu_start: record.pc_cpu_start,
            pc_gpu_start: record.pc_gpu_start,
            title_start: record.title_start,
        })
    };
    // 1. Handles already in the real PC heap's GPU descriptor range.
    if handle >= record.pc_gpu_start && handle < record.pc_gpu_start.saturating_add(span) {
        let offset = handle - record.pc_gpu_start;
        if !offset.is_multiple_of(record.step) {
            return None;
        }
        let index = u32::try_from(offset / record.step).ok()?;
        return make(index, handle);
    }
    // 2. Handles in the title's placement address range (the title can use
    // its own placement address as a GPU handle for the same slots).
    if handle >= record.title_start && handle < record.title_end {
        let offset = handle.checked_sub(record.title_start)?;
        if !offset.is_multiple_of(record.step) {
            return None;
        }
        let index = u32::try_from(offset / record.step).ok()?;
        let host_gpu = record.pc_gpu_start.checked_add(offset)?;
        return make(index, host_gpu);
    }
    // 3. Handles in the PC heap's CPU range (some paths hand back the CPU
    // base where a GPU handle is expected).
    if handle >= record.pc_cpu_start && handle < record.pc_cpu_start.saturating_add(span) {
        let offset = handle.checked_sub(record.pc_cpu_start)?;
        if !offset.is_multiple_of(record.step) {
            return None;
        }
        let index = u32::try_from(offset / record.step).ok()?;
        let host_gpu = record.pc_gpu_start.checked_add(offset)?;
        return make(index, host_gpu);
    }
    None
}

/// Translates a title GPU descriptor handle into the real PC heap's
/// shader-visible GPU handle and slot information, covering the PC GPU range,
/// the title placement range and the PC CPU range.
pub fn translate_gpu_handle(handle: u64) -> Option<GpuHandleTranslation> {
    if handle == 0 {
        return None;
    }
    let guard = registry().lock().unwrap_or_else(|e| e.into_inner());
    let map = guard.as_ref()?;
    map.values()
        .find_map(|record| translate_gpu_in(record, handle))
}

/// Like [`translate_cpu_handle`], but returns `None` when `handle` does not
/// belong to any registered heap (so callers can fail closed instead of
/// writing to an arbitrary title address).
pub fn translate_cpu_handle_checked(handle: u64) -> Option<u64> {
    if handle == 0 {
        return None;
    }
    let guard = registry().lock().unwrap_or_else(|e| e.into_inner());
    let map = guard.as_ref()?;
    for record in map.values() {
        if record.step == 0 {
            continue;
        }
        let span = record.step.saturating_mul(u64::from(record.count.max(1)));
        if record.title_start != record.pc_cpu_start
            && handle >= record.title_start
            && handle < record.title_end
        {
            return Some(
                record
                    .pc_cpu_start
                    .wrapping_add(handle - record.title_start),
            );
        }
        if handle >= record.pc_cpu_start && handle < record.pc_cpu_start.saturating_add(span) {
            return Some(handle);
        }
    }
    None
}

/// True when `handle` lies in a live PC descriptor heap's CPU handle range at
/// a descriptor boundary. Uses the heap's recorded increment, which is
/// runtime- and heap-dependent (32/16/232 on the normal host, 152 under the
/// D3D12 debug layer).
pub fn is_valid_pc_cpu_handle(handle: u64) -> bool {
    if handle == 0 {
        return false;
    }
    let guard = registry().lock().unwrap_or_else(|e| e.into_inner());
    let Some(map) = guard.as_ref() else {
        return false;
    };
    for record in map.values() {
        if record.step == 0 {
            continue;
        }
        let span = record.step.saturating_mul(u64::from(record.count.max(1)));
        if handle >= record.pc_cpu_start && handle < record.pc_cpu_start.saturating_add(span) {
            return (handle - record.pc_cpu_start).is_multiple_of(record.step);
        }
    }
    false
}

fn registry() -> &'static Mutex<Option<std::collections::HashMap<usize, HeapRecord>>> {
    static R: OnceLock<Mutex<Option<std::collections::HashMap<usize, HeapRecord>>>> =
        OnceLock::new();
    R.get_or_init(|| Mutex::new(None))
}

fn register(console: usize, record: HeapRecord) {
    let mut guard = registry().lock().unwrap_or_else(|e| e.into_inner());
    guard
        .get_or_insert_with(std::collections::HashMap::new)
        .insert(console, record);
}

fn unregister(console: usize) {
    let mut guard = registry().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(map) = guard.as_mut() {
        map.remove(&console);
    }
}

/// If `ptr` is a live console heap wrapper, returns its real PC heap pointer.
pub fn resolve_pc_heap(ptr: *mut c_void) -> *mut c_void {
    if ptr.is_null() {
        return ptr;
    }
    let guard = registry().lock().unwrap_or_else(|e| e.into_inner());
    match guard.as_ref().and_then(|m| m.get(&(ptr as usize))) {
        Some(record) => record.pc_heap as *mut c_void,
        None => ptr,
    }
}

/// Translates a title-space CPU descriptor handle (based at the placement
/// address the title passed to `CreateDescriptorHeap`) to the corresponding
/// handle in the real PC descriptor heap. Handles outside any placement-backed
/// heap (including ordinary PC handles) are returned unchanged.
pub fn translate_cpu_handle(handle: u64) -> u64 {
    if handle == 0 {
        return 0;
    }
    let guard = registry().lock().unwrap_or_else(|e| e.into_inner());
    let Some(map) = guard.as_ref() else {
        return handle;
    };
    for record in map.values() {
        if record.title_start != record.pc_cpu_start
            && handle >= record.title_start
            && handle < record.title_end
        {
            if record.step == 0 {
                return handle;
            }
            let offset = handle - record.title_start;
            return record.pc_cpu_start.wrapping_add(offset);
        }
    }
    handle
}

pub fn is_console_heap(ptr: *mut c_void) -> bool {
    if ptr.is_null() {
        return false;
    }
    let guard = registry().lock().unwrap_or_else(|e| e.into_inner());
    guard
        .as_ref()
        .is_some_and(|m| m.contains_key(&(ptr as usize)))
}

unsafe fn state_of<'a>(this: *mut ConsoleHeap) -> Option<&'a HeapState> {
    if this.is_null() {
        return None;
    }
    // SAFETY: `this` is a live wrapper pointer supplied by the caller.
    let state = unsafe { (*this).state };
    if state.is_null() {
        None
    } else {
        // SAFETY: state lives as long as the wrapper.
        Some(unsafe { &*state })
    }
}

macro_rules! pc_call {
    ($pc:expr, $slot:expr, $sig:ty $(, $arg:expr)*) => {{
        let vtbl = *($pc as *const *const usize);
        if vtbl.is_null() {
            None
        } else {
            let entry = *vtbl.add($slot);
            if entry == 0 {
                None
            } else {
                let f: $sig = unsafe { std::mem::transmute(entry) };
                Some(unsafe { f($pc $(, $arg)*) })
            }
        }
    }};
}

unsafe extern "system" fn heap_query(
    this: *mut ConsoleHeap,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    if out.is_null() {
        return E_NOINTERFACE;
    }
    // SAFETY: `out` is checked non-null and writable.
    unsafe { *out = ptr::null_mut() };
    if this.is_null() || iid.is_null() {
        return E_NOINTERFACE;
    }
    // SAFETY: `iid` is readable per COM contract.
    let iid_ref = unsafe { &*iid };
    let stored = state_of(this).map(|s| s.stored_iid);
    let ok = guid_eq(iid_ref, &IID_ID3D12_DESCRIPTOR_HEAP)
        || guid_eq(iid_ref, &IID_IUNKNOWN)
        || guid_eq(iid_ref, &IID_ID3D12_OBJECT)
        || guid_eq(iid_ref, &IID_ID3D12_DEVICE_CHILD)
        || guid_eq(iid_ref, &IID_ID3D12_PAGEABLE)
        || stored.is_some_and(|id| guid_eq(iid_ref, &id));
    if ok {
        // SAFETY: `this` is a live wrapper object.
        let refs = unsafe { &(*this).refs };
        refs.fetch_add(1, Ordering::Relaxed);
        // SAFETY: `out` writable.
        unsafe { *out = this.cast::<c_void>() };
        S_OK
    } else {
        E_NOINTERFACE
    }
}

unsafe extern "system" fn heap_add_ref(this: *mut ConsoleHeap) -> u32 {
    if this.is_null() {
        return 0;
    }
    // SAFETY: live wrapper.
    unsafe { &(*this).refs }.fetch_add(1, Ordering::Relaxed) + 1
}

unsafe extern "system" fn heap_release(this: *mut ConsoleHeap) -> u32 {
    if this.is_null() {
        return 0;
    }
    // SAFETY: live wrapper.
    let refs = unsafe { &(*this).refs };
    let old = {
        let mut cur = refs.load(Ordering::Relaxed);
        loop {
            if cur == 0 {
                // Stray/duplicate release: fail closed like console_list and
                // never run the destructor twice.
                return 0;
            }
            match refs.compare_exchange_weak(cur, cur - 1, Ordering::Relaxed, Ordering::Relaxed) {
                Ok(_) => break cur,
                Err(observed) => cur = observed,
            }
        }
    };
    if old == 1 {
        let key = this as usize;
        unregister(key);
        // SAFETY: last reference; release the PC heap and free state.
        let boxed = unsafe { Box::from_raw(this) };
        let state = unsafe { Box::from_raw(boxed.state) };
        if !state.pc_heap.is_null() {
            let _ = pc_call!(
                state.pc_heap,
                PC_SLOT_RELEASE,
                unsafe extern "system" fn(*mut c_void) -> u32
            );
        }
        0
    } else {
        old - 1
    }
}

unsafe extern "system" fn heap_get_device(
    this: *mut ConsoleHeap,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    let Some(state) = (unsafe { state_of(this) }) else {
        return E_FAIL;
    };
    let _ = pc_call!(
        state.pc_heap,
        PC_SLOT_GET_DEVICE,
        unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
        iid,
        out
    );
    S_OK
}

unsafe extern "system" fn heap_get_desc(
    this: *mut ConsoleHeap,
    out: *mut D3D12DescriptorHeapDesc,
) {
    let Some(state) = (unsafe { state_of(this) }) else {
        return;
    };
    if !out.is_null() {
        // SAFETY: `out` is the caller's writable description buffer.
        unsafe { *out = state.desc };
    }
}

unsafe extern "system" fn heap_cpu_start(this: *mut ConsoleHeap) -> u64 {
    let Some(state) = (unsafe { state_of(this) }) else {
        return 0;
    };
    state.title_start
}

unsafe extern "system" fn heap_gpu_start(this: *mut ConsoleHeap) -> u64 {
    let Some(state) = (unsafe { state_of(this) }) else {
        return 0;
    };
    state.pc_gpu_start
}

unsafe extern "system" fn missing_slot(this: *mut ConsoleHeap, a1: usize, a2: usize, a3: usize) -> isize {
    let _ = (this, a1, a2, a3);
    static LOGGED: AtomicBool = AtomicBool::new(false);
    if !LOGGED.swap(true, Ordering::Relaxed) {
        logging::warn(format_args!("stage=console_heap_missing_slot_called"));
    }
    E_NOTIMPL as isize
}

#[repr(transparent)]
struct FuncTable([*const (); VTABLE_LEN]);
// SAFETY: immutable table of code pointers.
unsafe impl Sync for FuncTable {}

static FUNCTIONS: FuncTable = {
    let mut f = [missing_slot as *const (); VTABLE_LEN];
    f[SLOT_QUERY] = heap_query as *const ();
    f[SLOT_ADD_REF] = heap_add_ref as *const ();
    f[SLOT_RELEASE] = heap_release as *const ();
    f[SLOT_GET_DEVICE] = heap_get_device as *const ();
    f[SLOT_GET_DESC] = heap_get_desc as *const ();
    f[SLOT_CPU_START] = heap_cpu_start as *const ();
    f[SLOT_GPU_START] = heap_gpu_start as *const ();
    FuncTable(f)
};

/// Creates the console wrapper around a freshly created PC heap.
///
/// # Safety
/// `device` is a live PC `ID3D12Device`, `desc` points at a readable
/// `D3D12_DESCRIPTOR_HEAP_DESC` (console layout matches PC), `iid`/`out`
/// follow the device `CreateDescriptorHeap` contract, and `orig_create` is the
/// unhooked original method.
#[allow(clippy::too_many_arguments)]
pub unsafe fn create_descriptor_heap(
    device: *mut c_void,
    desc: *const c_void,
    iid: *const GUID,
    out: *mut *mut c_void,
    placement_address: u64,
    increment: u32,
    orig_create: unsafe extern "system" fn(
        *mut c_void,
        *const c_void,
        *const GUID,
        *mut *mut c_void,
    ) -> HRESULT,
) -> HRESULT {
    if out.is_null() {
        return E_FAIL;
    }
    // SAFETY: caller-provided out pointer.
    unsafe { *out = ptr::null_mut() };
    if device.is_null() || desc.is_null() || iid.is_null() {
        return E_FAIL;
    }
    // SAFETY: desc readable per contract; console desc matches PC 16-byte layout.
    let d = unsafe { *(desc as *const D3D12DescriptorHeapDesc) };
    let stored_iid = if iid.is_null() {
        IID_ID3D12_DESCRIPTOR_HEAP
    } else {
        // SAFETY: iid readable per contract.
        unsafe { *iid }
    };
    let mut pc_heap = ptr::null_mut();
    // SAFETY: forward to the real CreateDescriptorHeap using the PC IID.
    let hr = unsafe {
        orig_create(
            device,
            desc,
            &IID_ID3D12_DESCRIPTOR_HEAP,
            &mut pc_heap,
        )
    };
    if hr < 0 || pc_heap.is_null() {
        return hr;
    }
    let mut pc_cpu = D3D12CpuDescriptorHandle { ptr: 0 };
    let _ = pc_call!(
        pc_heap,
        PC_SLOT_CPU_START,
        unsafe extern "system" fn(*mut c_void, *mut D3D12CpuDescriptorHandle) -> *mut D3D12CpuDescriptorHandle,
        &mut pc_cpu
    );
    let mut pc_gpu = D3D12GpuDescriptorHandle { ptr: 0 };
    // PC validation rejects GetGPUDescriptorHandleForHeapStart on a heap
    // without DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE (console titles query it for
    // offset math even on non-shader-visible heaps).
    if d.flags & 0x1 != 0 {
        let _ = pc_call!(
            pc_heap,
            PC_SLOT_GPU_START,
            unsafe extern "system" fn(*mut c_void, *mut D3D12GpuDescriptorHandle) -> *mut D3D12GpuDescriptorHandle,
            &mut pc_gpu
        );
    }
    let step = u64::from(increment.max(1));
    let range = u64::from(d.num_descriptors.max(1)).saturating_mul(step);
    let pc_cpu_start = pc_cpu.ptr as u64;
    let title_start = if placement_address != 0 {
        placement_address
    } else {
        pc_cpu_start
    };
    let title_end = title_start.saturating_add(range);
    let state = Box::new(HeapState {
        pc_heap,
        desc: d,
        stored_iid,
        title_start,
        title_end,
        pc_cpu_start,
        pc_gpu_start: pc_gpu.ptr,
        step,
    });
    let wrapper = Box::new(ConsoleHeap {
        functions: FUNCTIONS.0.as_ptr(),
        bits: 0,
        refs: AtomicU32::new(1),
        state: Box::into_raw(state),
    });
    let ptr = Box::into_raw(wrapper);
    register(
        ptr as usize,
        HeapRecord {
            pc_heap: pc_heap as usize,
            title_start,
            title_end,
            pc_cpu_start,
            pc_gpu_start: pc_gpu.ptr,
            step,
            count: d.num_descriptors,
            kind: d.typ,
        },
    );
    // SAFETY: out writable per contract.
    unsafe { *out = ptr.cast::<c_void>() };
    S_OK
}

#[cfg(test)]
pub(crate) fn register_test_heap(key: usize, record: HeapRecord) {
    register(key, record);
}

#[cfg(test)]
pub(crate) fn unregister_test_heap(key: usize) {
    unregister(key);
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn test_heap_record(
    pc_heap: usize,
    title_start: u64,
    title_end: u64,
    pc_cpu_start: u64,
    pc_gpu_start: u64,
    step: u64,
    count: u32,
    kind: u32,
) -> HeapRecord {
    HeapRecord {
        pc_heap,
        title_start,
        title_end,
        pc_cpu_start,
        pc_gpu_start,
        step,
        count,
        kind,
    }
}

/// Compact text of registered heap ranges for first-time diagnostics (never
/// includes local paths or private data).
pub fn describe_heap_ranges() -> String {
    let guard = registry().lock().unwrap_or_else(|e| e.into_inner());
    let Some(map) = guard.as_ref() else {
        return "none".to_owned();
    };
    let mut out = String::new();
    for record in map.values().take(4) {
        if !out.is_empty() {
            out.push(';');
        }
        let _ = std::fmt::Write::write_fmt(
            &mut out,
            format_args!(
                "kind={} count={} step={} title=0x{:x}..0x{:x} pc_cpu=0x{:x} pc_gpu=0x{:x}",
                record.kind,
                record.count,
                record.step,
                record.title_start,
                record.title_end,
                record.pc_cpu_start,
                record.pc_gpu_start
            ),
        );
    }
    if out.is_empty() {
        "none".to_owned()
    } else {
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placement_handle_translates_into_pc_heap_range() {
        let key = 0xdead_0000usize;
        let title_start = 0x1000_0000u64;
        let pc_cpu_start = 0x2000_0000u64;
        register(
            key,
            HeapRecord {
                pc_heap: 0x3000_0000,
                title_start,
                title_end: title_start + 64 * 32,
                pc_cpu_start,
                pc_gpu_start: 0x5000_0000,
                step: 32,
                count: 64,
                kind: 0,
            },
        );
        assert_eq!(translate_cpu_handle(title_start), pc_cpu_start);
        assert_eq!(
            translate_cpu_handle(title_start + 5 * 32),
            pc_cpu_start + 5 * 32
        );
        assert_eq!(
            translate_cpu_handle(title_start + 64 * 32),
            title_start + 64 * 32
        );
        assert_eq!(translate_cpu_handle(0), 0);
        assert_eq!(
            translate_cpu_handle_checked(title_start + 5 * 32),
            Some(pc_cpu_start + 5 * 32)
        );
        assert_eq!(translate_cpu_handle_checked(0x1234), None);
        assert_eq!(resolve_pc_heap(key as *mut c_void) as usize, 0x3000_0000);

        let gpu = translate_gpu_handle(0x5000_0000 + 7 * 32).expect("pc gpu range");
        assert_eq!(gpu.base_slot, 7);
        assert_eq!(gpu.kind, 0);
        assert_eq!(gpu.host_gpu, 0x5000_0000 + 7 * 32);
        let placed = translate_gpu_handle(title_start + 9 * 32).expect("placement range");
        assert_eq!(placed.base_slot, 9);
        assert_eq!(placed.host_gpu, 0x5000_0000 + 9 * 32);
        let cpu = translate_gpu_handle(pc_cpu_start + 11 * 32).expect("pc cpu range");
        assert_eq!(cpu.base_slot, 11);
        assert_eq!(cpu.host_gpu, 0x5000_0000 + 11 * 32);
        assert!(translate_gpu_handle(0x5000_0000 + 64 * 32).is_none());
        assert!(translate_gpu_handle(0x1234).is_none());

        unregister(key);
        assert_eq!(translate_cpu_handle(title_start), title_start);
        assert!(translate_gpu_handle(0x5000_0000).is_none());
    }

    #[test]
    fn gpu_handle_translation_reports_sampler_heap_kind_and_slot() {
        let record = HeapRecord {
            pc_heap: 0x3000_0000,
            title_start: 0x4000_0000,
            title_end: 0x4000_0000 + 128 * 16,
            pc_cpu_start: 0x2200_0000,
            pc_gpu_start: 0x7000_0000,
            step: 16,
            count: 128,
            kind: 1,
        };
        let gpu = translate_gpu_in(&record, 0x7000_0000 + 3 * 16).expect("sampler gpu");
        assert_eq!((gpu.kind, gpu.base_slot, gpu.step), (1, 3, 16));
        assert_eq!(gpu.host_gpu, 0x7000_0000 + 3 * 16);
        let placed = translate_gpu_in(&record, 0x4000_0000 + 5 * 16).expect("sampler placed");
        assert_eq!(
            (placed.kind, placed.base_slot, placed.host_gpu),
            (1, 5, 0x7000_0000 + 5 * 16)
        );
        let cpu = translate_gpu_in(&record, 0x2200_0000 + 6 * 16).expect("sampler cpu");
        assert_eq!((cpu.kind, cpu.base_slot), (1, 6));
        assert!(translate_gpu_in(&record, 0x7000_0000 + 128 * 16).is_none());
        assert!(translate_gpu_in(&record, 0x7000_0000 + 3).is_none());
    }

    #[test]
    fn pc_cpu_handle_validity_uses_recorded_increment() {
        let key = 0xdead_0001usize;
        let pc_cpu_start = 0x2_4000_0000u64;
        register(
            key,
            HeapRecord {
                pc_heap: 0x3_3000_0000,
                title_start: 0x1_4000_0000,
                title_end: 0x1_4000_0000 + 100 * 152,
                pc_cpu_start,
                pc_gpu_start: 0x7_1000_0000,
                step: 152,
                count: 100,
                kind: 0,
            },
        );
        assert!(is_valid_pc_cpu_handle(pc_cpu_start));
        assert!(is_valid_pc_cpu_handle(pc_cpu_start + 50 * 152));
        assert!(!is_valid_pc_cpu_handle(pc_cpu_start + 50 * 152 + 32));
        assert!(!is_valid_pc_cpu_handle(pc_cpu_start + 100 * 152));
        assert!(!is_valid_pc_cpu_handle(0));
        unregister(key);
        assert!(!is_valid_pc_cpu_handle(pc_cpu_start));
    }

    #[test]
    fn vtable_slots_are_populated_and_layout_matches_object() {
        assert_eq!(
            size_of_val(&FUNCTIONS.0),
            VTABLE_LEN * std::mem::size_of::<usize>()
        );
        assert!(std::ptr::eq(
            FUNCTIONS.0[SLOT_QUERY],
            heap_query as *const ()
        ));
        assert!(std::ptr::eq(
            FUNCTIONS.0[SLOT_CPU_START],
            heap_cpu_start as *const ()
        ));
        assert!(std::ptr::eq(
            FUNCTIONS.0[SLOT_GPU_START],
            heap_gpu_start as *const ()
        ));
        assert!(!resolve_pc_heap(0x1234usize as *mut c_void).is_null());
        assert_eq!(resolve_pc_heap(0x1234usize as *mut c_void) as usize, 0x1234);
        assert!(!is_console_heap(0x1234usize as *mut c_void));
    }
}
