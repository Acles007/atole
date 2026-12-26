//! Console fence COM object backed by a real PC `ID3D12Fence`.
//!
//! The title's console fence layout is 24 vtable slots wide, while a PC
//! `ID3D12Fence` exposes 11 slots (0..=10) and has no `GetCreationFlags` or
//! `GetGpuVirtualAddress`. Wrapping the real PC fence keeps the title's calls
//! from reading past the PC vtable.
//!
//! Reference ABI: `refs/vodka/crates/larp-gpu/src/fence.rs`.

use std::collections::HashMap;
use std::ffi::c_void;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use mh_d3d12_raw::guids as raw_guids;
use windows_sys::core::{GUID, HRESULT};
use windows_sys::Win32::Foundation::{
    E_FAIL, E_INVALIDARG, E_NOINTERFACE, E_NOTIMPL, E_POINTER, S_OK,
};

use crate::logging;

/// Console fence vtable length (VODKA's `FUNCTIONS: Table<24>`).
const VTABLE_LEN: usize = 24;

const SLOT_QUERY_INTERFACE: usize = 0;
const SLOT_ADD_REF: usize = 1;
const SLOT_RELEASE: usize = 2;
const SLOT_GET_PRIVATE_DATA: usize = 3;
const SLOT_SET_PRIVATE_DATA: usize = 4;
const SLOT_SET_PRIVATE_DATA_INTERFACE: usize = 5;
const SLOT_SET_NAME: usize = 6;
const SLOT_GET_DEVICE: usize = 7;
const SLOT_GET_COMPLETED_VALUE: usize = 8;
const SLOT_SET_EVENT_ON_COMPLETION: usize = 9;
const SLOT_SIGNAL: usize = 10;
const SLOT_GET_CREATION_FLAGS: usize = 11;
const SLOT_GET_GPU_VIRTUAL_ADDRESS: usize = 12;

const PC_SLOT_ADD_REF: usize = 1;
const PC_SLOT_RELEASE: usize = 2;
const PC_SLOT_GET_DEVICE: usize = 7;
const PC_SLOT_GET_COMPLETED_VALUE: usize = 8;
const PC_SLOT_SET_EVENT_ON_COMPLETION: usize = 9;
const PC_SLOT_SIGNAL: usize = 10;

const E_NOT_FOUND: HRESULT = 0x887A_0002_u32 as i32;

static MISSING_LOGGED: [AtomicBool; VTABLE_LEN] = [const { AtomicBool::new(false) }; VTABLE_LEN];

unsafe extern "system" fn missing_slot<const SLOT: usize>(
    _this: *mut c_void,
    _a: usize,
    _b: usize,
    _c: usize,
    _d: usize,
) -> isize {
    if !MISSING_LOGGED[SLOT].swap(true, Ordering::Relaxed) {
        logging::warn(format_args!(
            "stage=console_fence_missing_method slot={SLOT} offset=0x{:x}",
            SLOT * 8
        ));
    }
    E_NOTIMPL as isize
}

macro_rules! missing_table {
    ($($slot:literal),* $(,)?) => {
        [$(missing_slot::<$slot> as *const ()),*]
    };
}

/// Console fence COM object header + state.
///
/// Header layout matches VODKA's `Object` (`functions` at 0, `bits` at 8,
/// `refs` at 12) so code looking at the shared header fields keeps working.
#[repr(C)]
struct ConsoleFence {
    functions: *const *const (),
    bits: u32,
    refs: AtomicU32,
    pc_fence: *mut c_void,
    flags: u32,
    value_mirror: AtomicU64,
}

// SAFETY: the function table is static and immutable; atomics cover mutable
// fields; raw COM pointers are opaque identity values only.
unsafe impl Sync for ConsoleFence {}

const _: () = {
    assert!(std::mem::offset_of!(ConsoleFence, functions) == 0);
    assert!(std::mem::offset_of!(ConsoleFence, bits) == 8);
    assert!(std::mem::offset_of!(ConsoleFence, refs) == 12);
};

#[repr(transparent)]
struct FenceTable([*const (); VTABLE_LEN]);

// SAFETY: function addresses only.
unsafe impl Sync for FenceTable {}

fn registry() -> &'static Mutex<HashMap<usize, usize>> {
    static REGISTRY: OnceLock<Mutex<HashMap<usize, usize>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

fn with_registry<T>(f: impl FnOnce(&mut HashMap<usize, usize>) -> T) -> T {
    let mut guard = registry().lock().unwrap_or_else(|e| e.into_inner());
    f(&mut guard)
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

fn is_fence_iid(iid: &GUID) -> bool {
    guid_eq(iid, &raw_guids::IID_ID3D12_FENCE)
        || guid_eq(iid, &raw_guids::IID_ID3D12_PAGEABLE)
        || guid_eq(iid, &raw_guids::IID_ID3D12_DEVICE_CHILD)
        || guid_eq(iid, &raw_guids::IID_ID3D12_OBJECT)
        || guid_eq(iid, &raw_guids::IID_IUNKNOWN)
}

unsafe fn pc_slot(pc_fence: *mut c_void, slot: usize) -> Option<*const ()> {
    if pc_fence.is_null() {
        return None;
    }
    // SAFETY: `pc_fence` is a live COM object; its first word is the vtable.
    let vtable = unsafe { *(pc_fence as *const *const *const ()) };
    if vtable.is_null() {
        return None;
    }
    // SAFETY: caller asks for a slot present in the PC fence interface.
    let entry = unsafe { *vtable.add(slot) };
    (!entry.is_null()).then_some(entry)
}

unsafe fn refresh_mirror(this: *mut c_void) {
    if this.is_null() {
        return;
    }
    // SAFETY: `this` is our live boxed ConsoleFence.
    let object = unsafe { &*(this as *const ConsoleFence) };
    if let Some(entry) = unsafe { pc_slot(object.pc_fence, PC_SLOT_GET_COMPLETED_VALUE) } {
        // SAFETY: PC slot 8 is ID3D12Fence::GetCompletedValue -> u64.
        let get_completed: unsafe extern "system" fn(*mut c_void) -> u64 =
            unsafe { std::mem::transmute(entry) };
        let completed = unsafe { get_completed(object.pc_fence) };
        object.value_mirror.store(completed, Ordering::Release);
    }
}

fn mirror_wake_event() -> usize {
    static EVENT: OnceLock<usize> = OnceLock::new();
    *EVENT.get_or_init(|| {
        // SAFETY: creates a process-lifetime unnamed auto-reset Win32 event.
        let handle = unsafe {
            windows_sys::Win32::System::Threading::CreateEventW(
                ptr::null(),
                0,
                0,
                ptr::null(),
            )
        };
        handle as usize
    })
}

fn refresh_all_mirrors() {
    with_registry(|map| {
        for &console_addr in map.keys() {
            // SAFETY: `release()` removes the entry under this same mutex
            // before dropping `Box<ConsoleFence>`, so every key is live.
            unsafe { refresh_mirror(console_addr as *mut c_void) };
        }
    });
}

fn ensure_mirror_thread() {
    static STARTED: OnceLock<()> = OnceLock::new();
    let event = mirror_wake_event();
    if event == 0 {
        return;
    }
    STARTED.get_or_init(|| {
        let _ = std::thread::Builder::new()
            .name("atole-fence-mirror".to_string())
            .spawn(move || {
                let handle = event as *mut c_void;
                loop {
                    refresh_all_mirrors();
                    // SAFETY: `event` is a live process-lifetime auto-reset Win32 event.
                    unsafe {
                        windows_sys::Win32::System::Threading::WaitForSingleObject(handle, 4);
                    }
                }
            });
    });
}

/// Registers a GPU queue signal so `ConsoleFence::value_mirror` updates as
/// soon as the GPU completes `value` (required for title `mwaitx` loops on
/// `GetGpuVirtualAddress()`).
///
/// # Safety
/// `fence` may be null or any COM pointer; only registered live
/// `ConsoleFence` wrappers are accessed.
pub(crate) unsafe fn track_gpu_signal(fence: *mut c_void, value: u64) {
    if fence.is_null() {
        return;
    }
    let pc_fence = with_registry(|map| {
        let pc = map.get(&(fence as usize)).copied()?;
        let pc_ptr = pc as *mut c_void;
        // SAFETY: `pc_ptr` is alive while `registry()` holds its entry; AddRef
        // keeps it valid after the lock is dropped.
        if let Some(add_ref_entry) = unsafe { pc_slot(pc_ptr, PC_SLOT_ADD_REF) } {
            let add_ref_fn: unsafe extern "system" fn(*mut c_void) -> u32 =
                unsafe { std::mem::transmute(add_ref_entry) };
            unsafe { add_ref_fn(pc_ptr) };
        }
        Some(pc_ptr)
    });
    let Some(pc_fence) = pc_fence else {
        return;
    };
    ensure_mirror_thread();
    let event = mirror_wake_event();
    if event != 0 {
        if let Some(entry) = unsafe { pc_slot(pc_fence, PC_SLOT_SET_EVENT_ON_COMPLETION) } {
            // SAFETY: PC slot 9 is ID3D12Fence::SetEventOnCompletion; the
            // `registry()` lock is NOT held across this call.
            let pc_set: unsafe extern "system" fn(*mut c_void, u64, *mut c_void) -> HRESULT =
                unsafe { std::mem::transmute(entry) };
            let _ = unsafe { pc_set(pc_fence, value, event as *mut c_void) };
        }
        // SAFETY: wake the mirror thread to refresh completed values promptly.
        unsafe {
            windows_sys::Win32::System::Threading::SetEvent(event as *mut c_void);
        }
    }
    // SAFETY: balances the AddRef taken under `with_registry`.
    if let Some(release_entry) = unsafe { pc_slot(pc_fence, PC_SLOT_RELEASE) } {
        let release_fn: unsafe extern "system" fn(*mut c_void) -> u32 =
            unsafe { std::mem::transmute(release_entry) };
        unsafe { release_fn(pc_fence) };
    }
    // Fast path if the fence already completed before SetEventOnCompletion.
    with_registry(|map| {
        if map.contains_key(&(fence as usize)) {
            // SAFETY: still registered under this lock.
            unsafe { refresh_mirror(fence) };
        }
    });
}

unsafe extern "system" fn query_interface(
    this: *mut c_void,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked non-null writable out pointer.
    unsafe { *out = ptr::null_mut() };
    if this.is_null() || iid.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: non-null COM GUID pointer.
    let requested = unsafe { *iid };
    if is_fence_iid(&requested) {
        // SAFETY: `this` is our live boxed ConsoleFence.
        let object = unsafe { &*(this as *const ConsoleFence) };
        object.refs.fetch_add(1, Ordering::Relaxed);
        // SAFETY: checked non-null writable out pointer.
        unsafe { *out = this };
        S_OK
    } else {
        logging::warn(format_args!(
            "stage=console_fence_qi_unknown iid={}",
            guid_text(&requested)
        ));
        E_NOINTERFACE
    }
}

unsafe extern "system" fn add_ref(this: *mut c_void) -> u32 {
    if this.is_null() {
        return 0;
    }
    // SAFETY: `this` is our live boxed ConsoleFence.
    let object = unsafe { &*(this as *const ConsoleFence) };
    object.refs.fetch_add(1, Ordering::Relaxed) + 1
}

unsafe extern "system" fn release(this: *mut c_void) -> u32 {
    if this.is_null() {
        return 0;
    }
    // SAFETY: `this` is our live boxed ConsoleFence.
    let object = unsafe { &*(this as *const ConsoleFence) };
    let previous = object.refs.fetch_sub(1, Ordering::AcqRel);
    if previous == 0 {
        object.refs.fetch_add(1, Ordering::Relaxed);
        return 0;
    }
    if previous > 1 {
        return previous - 1;
    }
    let pc_fence = object.pc_fence;
    with_registry(|map| {
        map.remove(&(this as usize));
    });
    if let Some(entry) = unsafe { pc_slot(pc_fence, PC_SLOT_RELEASE) } {
        // SAFETY: PC slot 2 is IUnknown::Release -> u32.
        let release_pc: unsafe extern "system" fn(*mut c_void) -> u32 =
            unsafe { std::mem::transmute(entry) };
        unsafe { release_pc(pc_fence) };
    }
    // SAFETY: last reference; `this` came from `Box::into_raw`.
    drop(unsafe { Box::from_raw(this as *mut ConsoleFence) });
    0
}

unsafe extern "system" fn get_private_data(
    _this: *mut c_void,
    _guid: *const GUID,
    size: *mut u32,
    _data: *mut c_void,
) -> HRESULT {
    if !size.is_null() {
        // SAFETY: checked non-null; caller passes a writable size.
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

unsafe extern "system" fn get_device(
    this: *mut c_void,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    if this.is_null() || iid.is_null() || out.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: `this` is our live boxed ConsoleFence.
    let object = unsafe { &*(this as *const ConsoleFence) };
    let Some(entry) = (unsafe { pc_slot(object.pc_fence, PC_SLOT_GET_DEVICE) }) else {
        return E_FAIL;
    };
    // SAFETY: PC slot 7 is ID3D12DeviceChild::GetDevice.
    let pc_get_device: unsafe extern "system" fn(
        *mut c_void,
        *const GUID,
        *mut *mut c_void,
    ) -> HRESULT = unsafe { std::mem::transmute(entry) };
    // SAFETY: forwarding to the wrapped PC fence.
    unsafe { pc_get_device(object.pc_fence, iid, out) }
}

unsafe extern "system" fn get_completed_value(this: *mut c_void) -> u64 {
    if this.is_null() {
        return 0;
    }
    // SAFETY: `this` is our live boxed ConsoleFence.
    let object = unsafe { &*(this as *const ConsoleFence) };
    if let Some(entry) = unsafe { pc_slot(object.pc_fence, PC_SLOT_GET_COMPLETED_VALUE) } {
        // SAFETY: PC slot 8 is ID3D12Fence::GetCompletedValue -> u64.
        let pc_get: unsafe extern "system" fn(*mut c_void) -> u64 =
            unsafe { std::mem::transmute(entry) };
        let completed = unsafe { pc_get(object.pc_fence) };
        object.value_mirror.store(completed, Ordering::Release);
        completed
    } else {
        object.value_mirror.load(Ordering::Acquire)
    }
}

unsafe extern "system" fn set_event_on_completion(
    this: *mut c_void,
    value: u64,
    event: *mut c_void,
) -> HRESULT {
    if this.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: `this` is our live boxed ConsoleFence.
    let object = unsafe { &*(this as *const ConsoleFence) };
    let Some(entry) = (unsafe { pc_slot(object.pc_fence, PC_SLOT_SET_EVENT_ON_COMPLETION) }) else {
        return E_NOTIMPL;
    };
    // SAFETY: PC slot 9 is ID3D12Fence::SetEventOnCompletion.
    let pc_set: unsafe extern "system" fn(*mut c_void, u64, *mut c_void) -> HRESULT =
        unsafe { std::mem::transmute(entry) };
    let hr = unsafe { pc_set(object.pc_fence, value, event) };
    unsafe { refresh_mirror(this) };
    hr
}

unsafe extern "system" fn signal(this: *mut c_void, value: u64) -> HRESULT {
    if this.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: `this` is our live boxed ConsoleFence.
    let object = unsafe { &*(this as *const ConsoleFence) };
    let Some(entry) = (unsafe { pc_slot(object.pc_fence, PC_SLOT_SIGNAL) }) else {
        return E_NOTIMPL;
    };
    // SAFETY: PC slot 10 is ID3D12Fence::Signal.
    let pc_signal: unsafe extern "system" fn(*mut c_void, u64) -> HRESULT =
        unsafe { std::mem::transmute(entry) };
    let hr = unsafe { pc_signal(object.pc_fence, value) };
    if hr >= 0 {
        object.value_mirror.store(value, Ordering::Release);
    }
    hr
}

unsafe extern "system" fn get_creation_flags(this: *mut c_void) -> u32 {
    if this.is_null() {
        return 0;
    }
    // SAFETY: `this` is our live boxed ConsoleFence.
    let object = unsafe { &*(this as *const ConsoleFence) };
    object.flags
}

unsafe extern "system" fn get_gpu_virtual_address(this: *mut c_void) -> u64 {
    if this.is_null() {
        return 0;
    }
    ensure_mirror_thread();
    // SAFETY: `this` is our live boxed ConsoleFence.
    let object = unsafe { &*(this as *const ConsoleFence) };
    unsafe { refresh_mirror(this) };
    (&raw const object.value_mirror) as u64
}

const METHODS: [(usize, *const ()); 12] = [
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
    (SLOT_GET_DEVICE, get_device as *const ()),
    (SLOT_GET_COMPLETED_VALUE, get_completed_value as *const ()),
    (
        SLOT_SET_EVENT_ON_COMPLETION,
        set_event_on_completion as *const (),
    ),
    (SLOT_SIGNAL, signal as *const ()),
    (SLOT_GET_CREATION_FLAGS, get_creation_flags as *const ()),
];

const FUNCTIONS: FenceTable = {
    let mut table = missing_table!(
        0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23
    );
    let mut i = 0;
    while i < METHODS.len() {
        table[i] = METHODS[i].1;
        i += 1;
    }
    table[SLOT_GET_GPU_VIRTUAL_ADDRESS] = get_gpu_virtual_address as *const ();
    FenceTable(table)
};

/// Wraps `CreateFence`: forwards the real PC creation and returns a console
/// 24-slot wrapper.
///
/// # Safety
/// Arguments must match the device `CreateFence` contract.
pub unsafe fn create_fence(
    device: *mut c_void,
    initial_value: u64,
    flags: u32,
    iid: *const GUID,
    out: *mut *mut c_void,
    orig_create_fence: unsafe extern "system" fn(
        *mut c_void,
        u64,
        u32,
        *const GUID,
        *mut *mut c_void,
    ) -> HRESULT,
) -> HRESULT {
    if out.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: checked non-null writable out pointer.
    unsafe { *out = ptr::null_mut() };
    if device.is_null() || iid.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: non-null COM GUID pointer.
    let requested_iid = unsafe { *iid };
    if !is_fence_iid(&requested_iid) {
        logging::warn(format_args!(
            "stage=console_fence_create_failed reason=iid_unsupported iid={}",
            guid_text(&requested_iid)
        ));
        return E_NOINTERFACE;
    }
    let mut pc_fence: *mut c_void = ptr::null_mut();
    // SAFETY: forwarding to the real PC CreateFence with the plain PC IID.
    let hr = unsafe {
        orig_create_fence(
            device,
            initial_value,
            flags,
            &raw_guids::IID_ID3D12_FENCE,
            &mut pc_fence,
        )
    };
    if hr < 0 || pc_fence.is_null() {
        let final_hr = if hr < 0 { hr } else { E_FAIL };
        logging::warn(format_args!(
            "stage=console_fence_create_failed hr=0x{:08x} flags=0x{flags:x}",
            final_hr as u32
        ));
        return final_hr;
    }
    let object = Box::new(ConsoleFence {
        functions: FUNCTIONS.0.as_ptr(),
        bits: 0,
        refs: AtomicU32::new(1),
        pc_fence,
        flags,
        value_mirror: AtomicU64::new(initial_value),
    });
    let raw = Box::into_raw(object);
    let console = raw as *mut c_void;
    with_registry(|map| {
        map.insert(console as usize, pc_fence as usize);
    });
    // SAFETY: checked non-null writable out pointer.
    unsafe { *out = console };
    logging::info(format_args!(
        "stage=console_fence_created initial={initial_value} flags=0x{flags:x} device=0x{:x} pc=0x{:x} out=0x{:x}",
        device as usize,
        pc_fence as usize,
        console as usize,
    ));
    S_OK
}

/// If `ptr` is a live console fence wrapper, returns the underlying PC fence;
/// otherwise returns `ptr` unchanged.
///
/// # Safety
/// `ptr` may be any COM identity value; it is only looked up in the registry.
pub unsafe fn resolve_pc_fence(ptr: *mut c_void) -> *mut c_void {
    if ptr.is_null() {
        return ptr;
    }
    let found = with_registry(|map| map.get(&(ptr as usize)).copied());
    match found {
        Some(pc) => pc as *mut c_void,
        None => ptr,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_slots_non_null() {
        for (slot, &entry) in FUNCTIONS.0.iter().enumerate() {
            assert!(!entry.is_null(), "fence slot {slot} must not be null");
        }
    }

    #[test]
    fn required_slot_mappings() {
        assert_eq!(
            FUNCTIONS.0[SLOT_GET_COMPLETED_VALUE] as usize,
            get_completed_value as *const () as usize
        );
        assert_eq!(
            FUNCTIONS.0[SLOT_SIGNAL] as usize,
            signal as *const () as usize
        );
        assert_eq!(
            FUNCTIONS.0[SLOT_GET_CREATION_FLAGS] as usize,
            get_creation_flags as *const () as usize
        );
        assert_eq!(
            FUNCTIONS.0[SLOT_GET_GPU_VIRTUAL_ADDRESS] as usize,
            get_gpu_virtual_address as *const () as usize
        );
    }

    #[test]
    fn refresh_all_mirrors_updates_gpu_va_mirror_value() {
        static MOCK_COMPLETED: AtomicU64 = AtomicU64::new(0);
        unsafe extern "system" fn mock_add_ref(_this: *mut c_void) -> u32 {
            1
        }
        unsafe extern "system" fn mock_release(_this: *mut c_void) -> u32 {
            0
        }
        unsafe extern "system" fn mock_get_completed(_this: *mut c_void) -> u64 {
            MOCK_COMPLETED.load(Ordering::Acquire)
        }
        unsafe extern "system" fn mock_set_event(
            _this: *mut c_void,
            _val: u64,
            _ev: *mut c_void,
        ) -> HRESULT {
            S_OK
        }
        let mut mock_vtbl = [ptr::null::<()>(); 11];
        mock_vtbl[PC_SLOT_ADD_REF] = mock_add_ref as *const ();
        mock_vtbl[PC_SLOT_RELEASE] = mock_release as *const ();
        mock_vtbl[PC_SLOT_GET_COMPLETED_VALUE] = mock_get_completed as *const ();
        mock_vtbl[PC_SLOT_SET_EVENT_ON_COMPLETION] = mock_set_event as *const ();

        #[repr(C)]
        struct MockPcFence {
            vtbl: *const *const (),
        }
        let mut pc_fence = MockPcFence {
            vtbl: mock_vtbl.as_ptr(),
        };
        let pc_ptr = (&mut pc_fence as *mut MockPcFence).cast::<c_void>();

        let console = Box::into_raw(Box::new(ConsoleFence {
            functions: FUNCTIONS.0.as_ptr(),
            bits: 0,
            refs: AtomicU32::new(1),
            pc_fence: pc_ptr,
            flags: 0,
            value_mirror: AtomicU64::new(0),
        })) as *mut c_void;

        with_registry(|map| {
            map.insert(console as usize, pc_ptr as usize);
        });

        MOCK_COMPLETED.store(0, Ordering::Release);
        let mirror_ptr = unsafe { get_gpu_virtual_address(console) } as *const AtomicU64;
        assert!(!mirror_ptr.is_null());
        assert_eq!(unsafe { (*mirror_ptr).load(Ordering::Acquire) }, 0);

        MOCK_COMPLETED.store(42, Ordering::Release);
        refresh_all_mirrors();
        assert_eq!(unsafe { (*mirror_ptr).load(Ordering::Acquire) }, 42);

        // SAFETY: cleans up registry and releases our synthetic ConsoleFence.
        assert_eq!(unsafe { release(console) }, 0);
    }
}
