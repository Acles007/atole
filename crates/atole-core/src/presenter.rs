//! Real DXGI swap-chain presenter for the console queue `Present` slot.
//!
//! Lazily creates an `IDXGISwapChain` (preferring `IDXGISwapChain3`) for the
//! title's HWND (or a fallback top-level window of this process), copies the
//! presented console plane (`*plane.resources` -> PC `ID3D12Resource*`) into
//! the current back buffer on a dedicated PC command list, and calls
//! `IDXGISwapChain::Present`. Also implements the optional
//! `ATOLE_DUMP_FRAME_ON_PRESENT` diagnostic: comma-separated, 1-based present
//! frames are read back into a READBACK buffer and written under `captures/`
//! as 24-bit BMP (RGBA8/BGRA8) or raw bytes (other swap-chain formats) only
//! when `ATOLE_CAPTURE=1`.
//!
//! DXGI and D3D12 are only reached through the dynamically loaded
//! `System32\dxgi.dll` (`RealDxgi`) and the host device/queue COM objects; no
//! static DXGI/D3D12 imports are added.
//!
//! Reference ABI: `refs/vodka/crates/larp-gpu/src/queue.rs` (`Plane`, console
//! `present`) and `refs/vodka/crates/larp-gpu/src/host.rs` (`swap_format`,
//! `present_params`, `presenter`) (read-only reference; no proxy/DLL code is
//! copied).

use std::ffi::c_void;
use std::mem::size_of;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::Path;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use mh_d3d12_raw::guids as raw_guids;
use mh_d3d12_raw::types::{
    D3D12HeapProperties, D3D12Range, D3D12ResourceBarrier, D3D12ResourceBarrierUnion,
    D3D12ResourceDesc, D3D12ResourceTransitionBarrier, DxgiSampleDesc, DxgiSwapChainDesc1,
    D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
    D3D12_RESOURCE_BARRIER_TYPE_TRANSITION, D3D12_RESOURCE_DIMENSION_BUFFER,
    D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE,
    D3D12_TEXTURE_LAYOUT_ROW_MAJOR, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SWAP_EFFECT_FLIP_DISCARD,
    DXGI_USAGE_RENDER_TARGET_OUTPUT,
};
use windows_sys::core::{BOOL, GUID, HRESULT};
use windows_sys::Win32::Foundation::{E_FAIL, HWND, LPARAM, LRESULT, RECT, S_OK, TRUE, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::GetCurrentProcessId;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, EnumWindows, GetClientRect, GetMessageW,
    GetWindowLongPtrW, GetWindowThreadProcessId, IsWindow, IsWindowVisible, RegisterClassExW,
    TranslateMessage, GWL_EXSTYLE, MSG, WNDCLASSEXW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TRANSPARENT, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
};

/// Environment variable carrying the frame-dump list set by
/// `--dump-frame-on-present`.
pub const DUMP_FRAME_ENV: &str = "ATOLE_DUMP_FRAME_ON_PRESENT";

// ---------------------------------------------------------------------------
// Local ABI constants/types not already exposed by `mh-d3d12-raw`
// ---------------------------------------------------------------------------

const DXGI_FORMAT_UNKNOWN: u32 = 0;
const DXGI_FORMAT_R16G16B16A16_FLOAT: u32 = 10;
const DXGI_FORMAT_R10G10B10A2_UNORM: u32 = 24;
const DXGI_FORMAT_B8G8R8A8_UNORM: u32 = 87;

const DXGI_SCALING_STRETCH: u32 = 0;
const DXGI_ALPHA_MODE_UNSPECIFIED: u32 = 0;
const DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING: u32 = 0x800;
const DXGI_PRESENT_ALLOW_TEARING: u32 = 0x200;
const DXGI_MWA_NO_ALT_ENTER: u32 = 0x1;

const IID_IDXGISWAPCHAIN3: GUID = GUID::from_u128(0x94d99bdb_f1f8_4ab0_b236_7da0170edab1);

const D3D12_RESOURCE_DIMENSION_TEXTURE2D: u32 = 3;
const D3D12_RESOURCE_STATE_COMMON: u32 = 0;
const D3D12_RESOURCE_STATE_PRESENT: u32 = 0;

const D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX: u32 = 0;
const D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT: u32 = 1;

const MIN_WINDOW_W: i32 = 320;
const MIN_WINDOW_H: i32 = 200;
const MAX_PLANES: usize = 8;
const SWAPCHAIN_BUFFERS: u32 = 3;
const MAX_DIMENSION: u64 = 16_384;
/// Cap for one diagnostic readback allocation (8K RGBA8 is ~128 MiB).
const MAX_DUMP_BYTES: usize = 256 * 1024 * 1024;
const WAIT_TIMEOUT: Duration = Duration::from_secs(2);

// Raw PC vtable slots (Windows SDK 10.0.26100.0).
const SLOT_QUERY_INTERFACE: usize = 0;
const SLOT_ADD_REF: usize = 1;
const SLOT_RELEASE: usize = 2;

const SLOT_FACTORY_MAKE_WINDOW_ASSOCIATION: usize = 8;
const SLOT_FACTORY2_CREATE_SWAP_CHAIN_FOR_HWND: usize = 15;

const SLOT_SWAPCHAIN_PRESENT: usize = 8;
const SLOT_SWAPCHAIN_GET_BUFFER: usize = 9;
const SLOT_SWAPCHAIN_RESIZE_BUFFERS: usize = 13;
const SLOT_SWAPCHAIN3_GET_CURRENT_BACK_BUFFER_INDEX: usize = 36;

const SLOT_RESOURCE_MAP: usize = 8;
const SLOT_RESOURCE_UNMAP: usize = 9;
const SLOT_RESOURCE_GET_DESC: usize = 10;

const SLOT_ALLOCATOR_RESET: usize = 8;
const SLOT_COMMAND_LIST_CLOSE: usize = 9;
const SLOT_COMMAND_LIST_RESET: usize = 10;
const SLOT_COMMAND_LIST_COPY_TEXTURE_REGION: usize = 16;
const SLOT_COMMAND_LIST_COPY_RESOURCE: usize = 17;
const SLOT_COMMAND_LIST_RESOURCE_BARRIER: usize = 26;

const SLOT_DEVICE_CREATE_COMMAND_ALLOCATOR: usize = 9;
const SLOT_DEVICE_CREATE_COMMAND_LIST: usize = 12;
const SLOT_DEVICE_CREATE_COMMITTED_RESOURCE: usize = 27;
const SLOT_DEVICE_CREATE_FENCE: usize = 36;

const SLOT_QUEUE_EXECUTE_COMMAND_LISTS: usize = 10;
const SLOT_QUEUE_SIGNAL: usize = 14;

const SLOT_FENCE_GET_COMPLETED_VALUE: usize = 8;

type FnQueryInterface =
    unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT;
type FnAddRef = unsafe extern "system" fn(*mut c_void) -> u32;
type FnRelease = unsafe extern "system" fn(*mut c_void) -> u32;
type FnResourceGetDesc =
    unsafe extern "system" fn(*mut c_void, *mut D3D12ResourceDesc) -> *mut D3D12ResourceDesc;
type FnResourceMap =
    unsafe extern "system" fn(*mut c_void, u32, *const D3D12Range, *mut *mut c_void) -> HRESULT;
type FnResourceUnmap = unsafe extern "system" fn(*mut c_void, u32, *const c_void);
type FnAllocatorReset = unsafe extern "system" fn(*mut c_void) -> HRESULT;
type FnCommandListClose = unsafe extern "system" fn(*mut c_void) -> HRESULT;
type FnCommandListReset =
    unsafe extern "system" fn(*mut c_void, *mut c_void, *mut c_void) -> HRESULT;
type FnCopyResource = unsafe extern "system" fn(*mut c_void, *mut c_void, *mut c_void);
type FnCopyTextureRegion = unsafe extern "system" fn(
    *mut c_void,
    *const D3D12TextureCopyLocation,
    u32,
    u32,
    u32,
    *const D3D12TextureCopyLocation,
    *const c_void,
);
type FnResourceBarrier = unsafe extern "system" fn(*mut c_void, u32, *const D3D12ResourceBarrier);
type FnExecuteCommandLists = unsafe extern "system" fn(*mut c_void, u32, *const *mut c_void);
type FnQueueSignal = unsafe extern "system" fn(*mut c_void, *mut c_void, u64) -> HRESULT;
type FnFenceGetCompleted = unsafe extern "system" fn(*mut c_void) -> u64;
type FnDeviceCreateAllocator =
    unsafe extern "system" fn(*mut c_void, u32, *const GUID, *mut *mut c_void) -> HRESULT;
type FnDeviceCreateCommandList = unsafe extern "system" fn(
    *mut c_void,
    u32,
    u32,
    *mut c_void,
    *mut c_void,
    *const GUID,
    *mut *mut c_void,
) -> HRESULT;
type FnDeviceCreateCommittedResource = unsafe extern "system" fn(
    *mut c_void,
    *const D3D12HeapProperties,
    u32,
    *const D3D12ResourceDesc,
    u32,
    *const c_void,
    *const GUID,
    *mut *mut c_void,
) -> HRESULT;
type FnDeviceCreateFence =
    unsafe extern "system" fn(*mut c_void, u64, u32, *const GUID, *mut *mut c_void) -> HRESULT;
type FnFactoryCreateSwapChainForHwnd = unsafe extern "system" fn(
    *mut c_void,
    *mut c_void,
    *mut c_void,
    *const DxgiSwapChainDesc1,
    *const c_void,
    *mut c_void,
    *mut *mut c_void,
) -> HRESULT;
type FnFactoryMakeWindowAssociation =
    unsafe extern "system" fn(*mut c_void, *mut c_void, u32) -> HRESULT;
type FnSwapChainPresent = unsafe extern "system" fn(*mut c_void, u32, u32) -> HRESULT;
type FnSwapChainGetBuffer =
    unsafe extern "system" fn(*mut c_void, u32, *const GUID, *mut *mut c_void) -> HRESULT;
type FnSwapChainResizeBuffers =
    unsafe extern "system" fn(*mut c_void, u32, u32, u32, u32, u32) -> HRESULT;
type FnSwapChain3GetCurrentBackBufferIndex = unsafe extern "system" fn(*mut c_void) -> u32;

/// Console `Plane` as the title passes it (`queue.rs`: 72 bytes each).
#[repr(C)]
#[derive(Clone, Copy)]
struct Plane {
    token: u64,
    count: u32,
    resources: *const *const c_void,
    _source: *const u8,
    _placement: *const u8,
    colour_space: u32,
    _rest: [u32; 7],
}

const _: () = {
    assert!(size_of::<Plane>() == 72);
    assert!(std::mem::offset_of!(Plane, token) == 0);
    assert!(std::mem::offset_of!(Plane, count) == 8);
    assert!(std::mem::offset_of!(Plane, resources) == 16);
    assert!(std::mem::offset_of!(Plane, colour_space) == 40);
};

/// Structured copy of a plane header used for selection and tests.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PlaneHeader {
    token: u64,
    count: u32,
    resources: usize,
    colour_space: u32,
}

/// `D3D12_SUBRESOURCE_FOOTPRINT`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct D3D12SubresourceFootprint {
    format: u32,
    width: u32,
    height: u32,
    depth: u32,
    row_pitch: u32,
}

/// `D3D12_PLACED_SUBRESOURCE_FOOTPRINT`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct D3D12PlacedSubresourceFootprint {
    offset: u64,
    footprint: D3D12SubresourceFootprint,
}

#[repr(C)]
#[derive(Clone, Copy)]
union D3D12TextureCopyLocationData {
    placed_footprint: D3D12PlacedSubresourceFootprint,
    subresource_index: u32,
}

/// `D3D12_TEXTURE_COPY_LOCATION`.
#[repr(C)]
#[derive(Clone, Copy)]
struct D3D12TextureCopyLocation {
    resource: *mut c_void,
    typ: u32,
    data: D3D12TextureCopyLocationData,
}

const _: () = {
    assert!(size_of::<D3D12SubresourceFootprint>() == 20);
    assert!(size_of::<D3D12PlacedSubresourceFootprint>() == 32);
    assert!(size_of::<D3D12TextureCopyLocation>() == 48);
    assert!(std::mem::offset_of!(D3D12TextureCopyLocation, data) == 16);
};

// ---------------------------------------------------------------------------
// Small ownership / logging helpers
// ---------------------------------------------------------------------------

thread_local! {
    /// True while this thread is inside a DXGI swap-chain creation call, where
    /// DXGI invokes real PC device slots that overlap console-only hooks.
    static IN_SWAPCHAIN_DEVICE_CALL: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

pub(crate) fn in_swapchain_device_call() -> bool {
    IN_SWAPCHAIN_DEVICE_CALL.with(|depth| depth.get() != 0)
}

struct SwapchainDeviceCallGuard;

impl SwapchainDeviceCallGuard {
    fn enter() -> Self {
        IN_SWAPCHAIN_DEVICE_CALL.with(|depth| depth.set(depth.get().saturating_add(1)));
        Self
    }
}

impl Drop for SwapchainDeviceCallGuard {
    fn drop(&mut self) {
        IN_SWAPCHAIN_DEVICE_CALL.with(|depth| depth.set(depth.get().saturating_sub(1)));
    }
}

/// Owns one COM reference and releases it on drop.
struct OwnedCom(*mut c_void);

impl OwnedCom {
    fn new(ptr: *mut c_void) -> Option<Self> {
        (!ptr.is_null()).then_some(Self(ptr))
    }

    fn as_ptr(&self) -> *mut c_void {
        self.0
    }

    fn into_raw(self) -> *mut c_void {
        let ptr = self.0;
        std::mem::forget(self);
        ptr
    }
}

impl Drop for OwnedCom {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` is a live COM reference owned by this guard;
            // slot 2 is IUnknown::Release.
            unsafe { com_release(self.0) };
        }
    }
}

fn log_once_info(flag: &AtomicBool, args: std::fmt::Arguments) {
    if !flag.swap(true, Ordering::Relaxed) {
        crate::logging::info(args);
    }
}

fn log_once_warn(flag: &AtomicBool, args: std::fmt::Arguments) {
    if !flag.swap(true, Ordering::Relaxed) {
        crate::logging::warn(args);
    }
}

fn unix_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

/// Checks whether `[ptr, ptr+len)` is committed readable process memory.
fn readable_range(ptr: *const c_void, len: usize) -> bool {
    if ptr.is_null() || len == 0 {
        return false;
    }
    crate::memory::fast_range_readable(ptr as usize, len)
}

// ---------------------------------------------------------------------------
// Raw COM call helpers (every `unsafe` block carries its own SAFETY note)
// ---------------------------------------------------------------------------

// SAFETY: `ptr` must be a live COM object (or null, which is checked) and
// `slot` a valid index for its interface; the vtable pointer and entry are
// validated non-null before transmuting to the matching slot function type.
unsafe fn vtable_fn<T: Copy>(ptr: *mut c_void, slot: usize) -> Option<T> {
    if ptr.is_null() {
        return None;
    }
    // SAFETY: `ptr` is a live COM object whose first word is its vtable.
    let vtbl = unsafe { *(ptr as *const *const *const ()) };
    if vtbl.is_null() {
        return None;
    }
    // SAFETY: callers request a known slot that exists on the object's
    // interface.
    let entry = unsafe { *vtbl.add(slot) };
    if entry.is_null() {
        return None;
    }
    // SAFETY: function pointers are pointer-sized and `T` is the matching
    // `extern "system" fn` type for this COM slot.
    Some(unsafe { std::mem::transmute_copy::<*const (), T>(&entry) })
}

// SAFETY: `ptr` is a live COM object (vtable_fn validates null); slot 1 is
// IUnknown::AddRef.
unsafe fn com_add_ref(ptr: *mut c_void) -> u32 {
    // SAFETY: `ptr` is a live COM object; slot 1 is IUnknown::AddRef.
    let Some(add_ref): Option<FnAddRef> = (unsafe { vtable_fn(ptr, SLOT_ADD_REF) }) else {
        return 0;
    };
    // SAFETY: `ptr` is a live COM object and slot 1 is IUnknown::AddRef.
    unsafe { add_ref(ptr) }
}

// SAFETY: null is rejected; otherwise `ptr` is a live COM object and slot 2
// is IUnknown::Release.
unsafe fn com_release(ptr: *mut c_void) -> u32 {
    if ptr.is_null() {
        return 0;
    }
    // SAFETY: `ptr` is a live COM object; slot 2 is IUnknown::Release.
    let Some(release): Option<FnRelease> = (unsafe { vtable_fn(ptr, SLOT_RELEASE) }) else {
        return 0;
    };
    // SAFETY: `ptr` is a live COM object and slot 2 is IUnknown::Release.
    unsafe { release(ptr) }
}

// SAFETY: `ptr` is a live COM object and `iid` readable; slot 0 is
// IUnknown::QueryInterface and the out pointer is a local variable.
unsafe fn com_query_interface(ptr: *mut c_void, iid: &GUID) -> Option<OwnedCom> {
    // SAFETY: `ptr` is a live COM object; slot 0 is IUnknown::QueryInterface.
    let qi: FnQueryInterface = unsafe { vtable_fn(ptr, SLOT_QUERY_INTERFACE) }?;
    let mut out: *mut c_void = ptr::null_mut();
    // SAFETY: `ptr` is a live COM object, `iid` is readable and `out` is
    // writable.
    let hr = unsafe { qi(ptr, iid, &mut out) };
    if hr < 0 {
        None
    } else {
        OwnedCom::new(out)
    }
}

// SAFETY: no caller preconditions; the `CreateDXGIFactory2` export resolved
// from System32\dxgi.dll is called with its documented ABI and a local out pointer.
unsafe fn create_dxgi_factory() -> Option<OwnedCom> {
    let dxgi = match mh_d3d12_raw::loader::RealDxgi::load() {
        Ok(dxgi) => dxgi,
        Err(_) => {
            crate::logging::warn(format_args!("stage=dxgi_load_failed"));
            return None;
        }
    };
    let Some(create_factory2) = dxgi.create_factory2 else {
        crate::logging::warn(format_args!("stage=dxgi_create_factory_missing"));
        return None;
    };
    let mut factory: *mut c_void = ptr::null_mut();
    // SAFETY: `create_factory2` was resolved from System32\dxgi.dll; flags=0,
    // IID_IDXGIFactory2 and the writable out pointer match its ABI.
    let hr = unsafe { create_factory2(0, &raw_guids::IID_IDXGI_FACTORY2, &mut factory) };
    if hr < 0 {
        crate::logging::warn(format_args!(
            "stage=dxgi_factory_failed hr=0x{:08x}",
            hr as u32
        ));
        return None;
    }
    OwnedCom::new(factory)
}

// SAFETY: `factory` is a live IDXGIFactory and slot 8 is MakeWindowAssociation;
// `hwnd` is passed as an opaque handle value.
unsafe fn factory_make_window_association(
    factory: *mut c_void,
    hwnd: isize,
    flags: u32,
) -> HRESULT {
    // SAFETY: `factory` is a live IDXGIFactory; slot 8 is
    // MakeWindowAssociation.
    let Some(assoc): Option<FnFactoryMakeWindowAssociation> =
        (unsafe { vtable_fn(factory, SLOT_FACTORY_MAKE_WINDOW_ASSOCIATION) })
    else {
        return E_FAIL;
    };
    // SAFETY: `factory` is a live IDXGIFactory; `hwnd` is a window handle.
    unsafe { assoc(factory, hwnd as *mut c_void, flags) }
}

// SAFETY: `factory` is a live IDXGIFactory2, `device_or_queue` a live command
// queue/device, `hwnd` a window handle and `desc` readable; out pointer is local.
unsafe fn create_swapchain_for_hwnd(
    factory: *mut c_void,
    device_or_queue: *mut c_void,
    hwnd: isize,
    desc: &DxgiSwapChainDesc1,
) -> Result<OwnedCom, HRESULT> {
    // SAFETY: `factory` is a live IDXGIFactory2; slot 15 is
    // CreateSwapChainForHwnd.
    let Some(create): Option<FnFactoryCreateSwapChainForHwnd> =
        (unsafe { vtable_fn(factory, SLOT_FACTORY2_CREATE_SWAP_CHAIN_FOR_HWND) })
    else {
        crate::logging::warn(format_args!("stage=swapchain_create_slot_missing"));
        return Err(E_FAIL);
    };
    let mut swap_chain: *mut c_void = ptr::null_mut();
    // SAFETY: `factory` is a live IDXGIFactory2, `device_or_queue` a live
    // command queue/device, `hwnd` a window handle, `desc` readable and the
    // out pointer writable.
    let hr = unsafe {
        create(
            factory,
            device_or_queue,
            hwnd as *mut c_void,
            desc,
            ptr::null(),
            ptr::null_mut(),
            &mut swap_chain,
        )
    };
    if hr < 0 || swap_chain.is_null() {
        return Err(if hr < 0 { hr } else { E_FAIL });
    }
    OwnedCom::new(swap_chain).ok_or(E_FAIL)
}

/// Logs the swap-chain creation outcome without exposing private paths.
fn log_swapchain_create_failed(
    attempt: &str,
    hr: HRESULT,
    hwnd: isize,
    target: *mut c_void,
    desc: &DxgiSwapChainDesc1,
) {
    crate::logging::warn(format_args!(
        "stage=swapchain_create_failed attempt={attempt} hr=0x{:08x} hwnd=0x{:x} target=0x{:x} width={} height={} format={} buffers={} flags=0x{:x}",
        hr as u32,
        hwnd,
        target as usize,
        desc.width,
        desc.height,
        desc.format,
        desc.buffer_count,
        desc.flags
    ));
}

// SAFETY: `swap_chain` is a live swap chain and `index` a valid buffer index;
// the IID is static and the out pointer is local.
unsafe fn swapchain_get_buffer(swap_chain: *mut c_void, index: u32) -> Option<OwnedCom> {
    // SAFETY: `swap_chain` is a live swap chain; slot 9 is GetBuffer.
    let get_buffer: FnSwapChainGetBuffer =
        unsafe { vtable_fn(swap_chain, SLOT_SWAPCHAIN_GET_BUFFER) }?;
    let mut resource: *mut c_void = ptr::null_mut();
    // SAFETY: live swap chain, valid buffer index, IID_ID3D12Resource and
    // writable out pointer.
    let hr = unsafe {
        get_buffer(
            swap_chain,
            index,
            &raw_guids::IID_ID3D12_RESOURCE,
            &mut resource,
        )
    };
    if hr < 0 {
        None
    } else {
        OwnedCom::new(resource)
    }
}

// SAFETY: `swap_chain` is a live swap chain; slot 8 Present receives validated
// numeric arguments.
unsafe fn swapchain_present(swap_chain: *mut c_void, sync_interval: u32, flags: u32) -> HRESULT {
    // SAFETY: `swap_chain` is a live swap chain; slot 8 is Present.
    let Some(present): Option<FnSwapChainPresent> =
        (unsafe { vtable_fn(swap_chain, SLOT_SWAPCHAIN_PRESENT) })
    else {
        return E_FAIL;
    };
    // SAFETY: live swap chain and valid Present arguments.
    unsafe { present(swap_chain, sync_interval, flags) }
}

// SAFETY: `swap_chain` is a live swap chain whose back-buffer references have
// been released.
unsafe fn swapchain_resize(
    swap_chain: *mut c_void,
    buffers: u32,
    width: u32,
    height: u32,
    format: u32,
    flags: u32,
) -> HRESULT {
    // SAFETY: `swap_chain` is a live swap chain; slot 13 is ResizeBuffers.
    let Some(resize): Option<FnSwapChainResizeBuffers> =
        (unsafe { vtable_fn(swap_chain, SLOT_SWAPCHAIN_RESIZE_BUFFERS) })
    else {
        return E_FAIL;
    };
    // SAFETY: live swap chain; all back-buffer references have been released.
    unsafe { resize(swap_chain, buffers, width, height, format, flags) }
}

// SAFETY: `swap_chain` was queried as a live IDXGISwapChain3; slot 36 takes no
// arguments.
unsafe fn swapchain_current_index(swap_chain: *mut c_void) -> Option<u32> {
    // SAFETY: `swap_chain` is a live IDXGISwapChain3; slot 36 is
    // GetCurrentBackBufferIndex.
    let get_index: Option<FnSwapChain3GetCurrentBackBufferIndex> =
        unsafe { vtable_fn(swap_chain, SLOT_SWAPCHAIN3_GET_CURRENT_BACK_BUFFER_INDEX) };
    let get_index = get_index?;
    // SAFETY: `swap_chain` is a live IDXGISwapChain3.
    Some(unsafe { get_index(swap_chain) })
}

// SAFETY: `resource` is a live ID3D12Resource; slot 10 GetDesc writes into a
// local descriptor.
unsafe fn resource_get_desc(resource: *mut c_void) -> Option<D3D12ResourceDesc> {
    // SAFETY: `resource` is a live ID3D12Resource; slot 10 is GetDesc.
    let get_desc: FnResourceGetDesc = unsafe { vtable_fn(resource, SLOT_RESOURCE_GET_DESC) }?;
    let mut desc = D3D12ResourceDesc::default();
    // SAFETY: `resource` is a live ID3D12Resource and `desc` is writable;
    // MSVC x64 returns the struct through this out pointer.
    let _ = unsafe { get_desc(resource, &mut desc) };
    Some(desc)
}

// SAFETY: `resource` is a live ID3D12Resource; Map receives subresource 0, a
// readable local range and a local out pointer.
unsafe fn resource_map(resource: *mut c_void, read_len: usize) -> Option<*mut u8> {
    // SAFETY: `resource` is a live ID3D12Resource; slot 8 is Map.
    let map: FnResourceMap = unsafe { vtable_fn(resource, SLOT_RESOURCE_MAP) }?;
    let mut data: *mut c_void = ptr::null_mut();
    let read_range = D3D12Range {
        begin: 0,
        end: read_len,
    };
    // SAFETY: `resource` is a live readback resource; subresource 0, an
    // explicit read range covering the validated buffer, and a writable data
    // pointer.
    let hr = unsafe { map(resource, 0, &read_range, &mut data) };
    if hr < 0 || data.is_null() {
        None
    } else {
        Some(data as *mut u8)
    }
}

// SAFETY: `resource` is a live ID3D12Resource previously mapped by this module;
// slot 9 Unmap is called once.
unsafe fn resource_unmap(resource: *mut c_void) {
    // SAFETY: `resource` is a live ID3D12Resource; slot 9 is Unmap.
    let Some(unmap): Option<FnResourceUnmap> =
        (unsafe { vtable_fn(resource, SLOT_RESOURCE_UNMAP) })
    else {
        return;
    };
    // SAFETY: `resource` is live and maps were written through `Map`; null
    // written-range means no CPU writes.
    unsafe { unmap(resource, 0, ptr::null()) };
}

// SAFETY: `device` is a live ID3D12Device; CreateCommandAllocator receives the
// DIRECT list type, the static IID and a local out pointer.
unsafe fn device_create_allocator(device: *mut c_void) -> Option<OwnedCom> {
    // SAFETY: `device` is a live ID3D12Device; slot 9 is
    // CreateCommandAllocator.
    let create: FnDeviceCreateAllocator =
        unsafe { vtable_fn(device, SLOT_DEVICE_CREATE_COMMAND_ALLOCATOR) }?;
    let mut allocator: *mut c_void = ptr::null_mut();
    // SAFETY: live device; DIRECT list type, IID_ID3D12CommandAllocator and
    // writable out pointer.
    let hr = unsafe {
        create(
            device,
            0,
            &raw_guids::IID_ID3D12_COMMAND_ALLOCATOR,
            &mut allocator,
        )
    };
    if hr < 0 {
        crate::logging::warn(format_args!(
            "stage=present_allocator_failed hr=0x{:08x}",
            hr as u32
        ));
        None
    } else {
        OwnedCom::new(allocator)
    }
}

// SAFETY: `device` is a live ID3D12Device and `allocator` a live command
// allocator; creation arguments and out pointer match the COM ABI.
unsafe fn device_create_graphics_list(
    device: *mut c_void,
    allocator: *mut c_void,
) -> Option<OwnedCom> {
    // SAFETY: `device` is a live ID3D12Device; slot 12 is CreateCommandList.
    let create: FnDeviceCreateCommandList =
        unsafe { vtable_fn(device, SLOT_DEVICE_CREATE_COMMAND_LIST) }?;
    let mut list: *mut c_void = ptr::null_mut();
    // SAFETY: live device/allocator; node mask 0, DIRECT type, no initial
    // PSO, IID_ID3D12GraphicsCommandList and writable out pointer.
    let hr = unsafe {
        create(
            device,
            0,
            0,
            allocator,
            ptr::null_mut(),
            &raw_guids::IID_ID3D12_GRAPHICS_COMMAND_LIST,
            &mut list,
        )
    };
    if hr < 0 || list.is_null() {
        crate::logging::warn(format_args!(
            "stage=present_list_failed hr=0x{:08x}",
            hr as u32
        ));
        return None;
    }
    let list = OwnedCom::new(list)?;
    // SAFETY: `list` is a live graphics command list in the recording state.
    if !(unsafe { command_list_close(list.as_ptr()) }) {
        crate::logging::warn(format_args!("stage=present_list_close_failed"));
        return None;
    }
    Some(list)
}

// SAFETY: `device` is a live ID3D12Device; CreateFence uses its documented ABI
// and the returned wrapper is released after keeping its PC fence reference.
unsafe fn device_create_pc_fence(device: *mut c_void) -> Option<OwnedCom> {
    // SAFETY: `device` is a live ID3D12Device; slot 36 is CreateFence.
    let create: FnDeviceCreateFence = unsafe { vtable_fn(device, SLOT_DEVICE_CREATE_FENCE) }?;
    let mut wrapper: *mut c_void = ptr::null_mut();
    // SAFETY: live device; initial value 0, flags 0, IID_ID3D12Fence and
    // writable out pointer. The patched device slot returns a console fence
    // wrapper around the real PC fence.
    let hr = unsafe { create(device, 0, 0, &raw_guids::IID_ID3D12_FENCE, &mut wrapper) };
    if hr < 0 || wrapper.is_null() {
        crate::logging::warn(format_args!(
            "stage=present_fence_failed hr=0x{:08x}",
            hr as u32
        ));
        return None;
    }
    let wrapper = OwnedCom::new(wrapper)?;
    // SAFETY: `wrapper` is a live console fence wrapper; resolving returns
    // its underlying PC fence pointer (still owned by the wrapper).
    let pc_fence = unsafe { crate::console_fence::resolve_pc_fence(wrapper.as_ptr()) };
    if pc_fence.is_null() {
        return None;
    }
    // SAFETY: keep our own PC fence reference before the wrapper is released.
    let added = unsafe { com_add_ref(pc_fence) };
    if added == 0 {
        return None;
    }
    drop(wrapper);
    OwnedCom::new(pc_fence)
}

// SAFETY: `device` is a live ID3D12Device; committed-resource descriptors are
// readable stack values and the out pointer is local.
unsafe fn device_create_readback_buffer(device: *mut c_void, size_bytes: u64) -> Option<OwnedCom> {
    // SAFETY: `device` is a live ID3D12Device; slot 27 is
    // CreateCommittedResource.
    let create: FnDeviceCreateCommittedResource =
        unsafe { vtable_fn(device, SLOT_DEVICE_CREATE_COMMITTED_RESOURCE) }?;
    let heap = D3D12HeapProperties {
        typ: D3D12_HEAP_TYPE_READBACK,
        ..Default::default()
    };
    let desc = D3D12ResourceDesc {
        dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        alignment: 0,
        width: size_bytes,
        height: 1,
        depth_or_array_size: 1,
        mip_levels: 1,
        format: DXGI_FORMAT_UNKNOWN,
        sample_desc: DxgiSampleDesc {
            count: 1,
            quality: 0,
        },
        layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        flags: 0,
    };
    let mut resource: *mut c_void = ptr::null_mut();
    // SAFETY: live host device; descriptors are readable stack values and the
    // out pointer is writable.
    let hr = unsafe {
        create(
            device,
            &heap,
            0,
            &desc,
            D3D12_RESOURCE_STATE_COPY_DEST,
            ptr::null(),
            &raw_guids::IID_ID3D12_RESOURCE,
            &mut resource,
        )
    };
    if hr < 0 {
        crate::logging::warn(format_args!(
            "stage=frame_dump_readback_failed hr=0x{:08x} bytes={size_bytes}",
            hr as u32
        ));
        None
    } else {
        OwnedCom::new(resource)
    }
}

// SAFETY: `allocator` is a live ID3D12CommandAllocator whose recorded command
// lists have completed.
unsafe fn command_allocator_reset(allocator: *mut c_void) -> bool {
    // SAFETY: `allocator` is a live ID3D12CommandAllocator; slot 8 is Reset.
    let Some(reset): Option<FnAllocatorReset> =
        (unsafe { vtable_fn(allocator, SLOT_ALLOCATOR_RESET) })
    else {
        return false;
    };
    // SAFETY: live allocator whose previously recorded command lists have
    // completed.
    unsafe { reset(allocator) >= 0 }
}

// SAFETY: `list` is a live graphics command list in the recording state.
unsafe fn command_list_close(list: *mut c_void) -> bool {
    // SAFETY: `list` is a live graphics command list; slot 9 is Close.
    let Some(close): Option<FnCommandListClose> =
        (unsafe { vtable_fn(list, SLOT_COMMAND_LIST_CLOSE) })
    else {
        return false;
    };
    // SAFETY: live graphics command list in the recording state.
    let hr = unsafe { close(list) };
    crate::d3d12_host::check_device_removed("present_list_close", || {
        format!("list=0x{:x} hr=0x{:08x}", list as usize, hr as u32)
    });
    hr >= 0
}

// SAFETY: `list` is a live closed graphics command list and `allocator` a
// live idle command allocator.
unsafe fn command_list_reset(list: *mut c_void, allocator: *mut c_void) -> bool {
    // SAFETY: `list` is a live graphics command list; slot 10 is Reset.
    let Some(reset): Option<FnCommandListReset> =
        (unsafe { vtable_fn(list, SLOT_COMMAND_LIST_RESET) })
    else {
        return false;
    };
    // SAFETY: live closed command list and live reset allocator; no initial
    // pipeline state.
    let hr = unsafe { reset(list, allocator, ptr::null_mut()) };
    crate::d3d12_host::check_device_removed("present_list_reset", || {
        format!("list=0x{:x} hr=0x{:08x}", list as usize, hr as u32)
    });
    hr >= 0
}

// SAFETY: `list` is a live graphics command list and `dst`/`src` are live
// compatible resources.
unsafe fn command_list_copy_resource(
    list: *mut c_void,
    dst: *mut c_void,
    src: *mut c_void,
) -> bool {
    // SAFETY: `list` is a live graphics command list; slot 17 is CopyResource.
    let Some(copy): Option<FnCopyResource> =
        (unsafe { vtable_fn(list, SLOT_COMMAND_LIST_COPY_RESOURCE) })
    else {
        return false;
    };
    // SAFETY: live command list and live resources with matching dimensions.
    unsafe { copy(list, dst, src) };
    crate::d3d12_host::check_device_removed("present_copy_resource", || {
        format!("list=0x{:x}", list as usize)
    });
    true
}

// SAFETY: `list` is a live graphics command list; both copy locations are
// readable references and the source box is null.
unsafe fn command_list_copy_texture_region(
    list: *mut c_void,
    dst: &D3D12TextureCopyLocation,
    src: &D3D12TextureCopyLocation,
) -> bool {
    // SAFETY: `list` is a live graphics command list; slot 16 is
    // CopyTextureRegion.
    let Some(copy): Option<FnCopyTextureRegion> =
        (unsafe { vtable_fn(list, SLOT_COMMAND_LIST_COPY_TEXTURE_REGION) })
    else {
        return false;
    };
    // SAFETY: live command list, readable copy locations, whole-subresource
    // copy (null source box).
    unsafe { copy(list, dst, 0, 0, 0, src, ptr::null()) };
    crate::d3d12_host::check_device_removed("present_copy_texture_region", || {
        format!("list=0x{:x}", list as usize)
    });
    true
}

// SAFETY: `list` is a live graphics command list and `resource` a live
// resource; the transition barrier is a local stack value.
unsafe fn command_list_transition(
    list: *mut c_void,
    resource: *mut c_void,
    before: u32,
    after: u32,
) -> bool {
    // SAFETY: `list` is a live graphics command list; slot 26 is
    // ResourceBarrier.
    let Some(barrier): Option<FnResourceBarrier> =
        (unsafe { vtable_fn(list, SLOT_COMMAND_LIST_RESOURCE_BARRIER) })
    else {
        return false;
    };
    let transition = D3D12ResourceBarrier {
        typ: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
        flags: 0,
        data: D3D12ResourceBarrierUnion {
            transition: D3D12ResourceTransitionBarrier {
                p_resource: resource,
                subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                state_before: before,
                state_after: after,
            },
        },
    };
    // SAFETY: live command list and one readable transition barrier.
    unsafe { barrier(list, 1, &transition) };
    crate::d3d12_host::check_device_removed("present_transition", || {
        format!(
            "list=0x{:x} before=0x{before:x} after=0x{after:x}",
            list as usize
        )
    });
    true
}

// SAFETY: `queue` is a live ID3D12CommandQueue and `list` a live closed
// command list; the pointer array is local.
unsafe fn queue_execute(queue: *mut c_void, list: *mut c_void) -> bool {
    // SAFETY: `queue` is a live ID3D12CommandQueue; slot 10 is
    // ExecuteCommandLists.
    let Some(execute): Option<FnExecuteCommandLists> =
        (unsafe { vtable_fn(queue, SLOT_QUEUE_EXECUTE_COMMAND_LISTS) })
    else {
        static MISSING: AtomicBool = AtomicBool::new(false);
        log_once_warn(
            &MISSING,
            format_args!("stage=present_queue_execute_slot_missing"),
        );
        return false;
    };
    let lists = [list];
    // SAFETY: live queue and one live command list pointer.
    unsafe { execute(queue, 1, lists.as_ptr()) };
    crate::d3d12_host::check_device_removed("present_queue_execute", || {
        format!(
            "queue=0x{:x} list=0x{:x}",
            queue as usize, list as usize
        )
    });
    true
}

// SAFETY: `queue` is a live ID3D12CommandQueue and `fence` a live ID3D12Fence.
unsafe fn queue_signal(queue: *mut c_void, fence: *mut c_void, value: u64) -> Option<HRESULT> {
    // SAFETY: `queue` is a live ID3D12CommandQueue; slot 14 is Signal.
    let signal: FnQueueSignal = unsafe { vtable_fn(queue, SLOT_QUEUE_SIGNAL) }?;
    // SAFETY: live queue and fence.
    let hr = unsafe { signal(queue, fence, value) };
    crate::d3d12_host::check_device_removed("present_queue_signal", || {
        format!(
            "queue=0x{:x} value={value} hr=0x{:08x}",
            queue as usize, hr as u32
        )
    });
    Some(hr)
}

// SAFETY: null/zero values short-circuit; otherwise `fence` is a live
// ID3D12Fence and GetCompletedValue takes no arguments.
unsafe fn fence_wait(fence: *mut c_void, value: u64, timeout: Duration) -> bool {
    if value == 0 || fence.is_null() {
        return true;
    }
    // SAFETY: `fence` is a live ID3D12Fence; slot 8 is GetCompletedValue.
    let Some(get_completed): Option<FnFenceGetCompleted> =
        (unsafe { vtable_fn(fence, SLOT_FENCE_GET_COMPLETED_VALUE) })
    else {
        return false;
    };
    let started = Instant::now();
    loop {
        // SAFETY: `fence` is a live ID3D12Fence.
        let completed = unsafe { get_completed(fence) };
        if completed >= value {
            return true;
        }
        if started.elapsed() >= timeout {
            return false;
        }
        std::thread::sleep(Duration::from_micros(200));
    }
}

/// Accumulates the microseconds spent blocked on a GPU fence/queue wait for
/// the `gpu_wait_ms` frame telemetry field.
fn timed_gpu_wait<T>(acc: &mut u64, wait: impl FnOnce() -> T) -> T {
    let started = Instant::now();
    let result = wait();
    *acc = acc.saturating_add(started.elapsed().as_micros().min(u64::MAX as u128) as u64);
    result
}

// ---------------------------------------------------------------------------
// Window discovery and fallback window
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct WindowInfo {
    hwnd: isize,
    visible: bool,
    width: i32,
    height: i32,
    ex_style: u32,
}

/// Picks the largest plausible visible top-level window of this process.
fn pick_window(candidates: &[WindowInfo]) -> Option<isize> {
    let blocked = WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT;
    let mut best: Option<(isize, i64)> = None;
    for candidate in candidates {
        if !candidate.visible
            || candidate.width < MIN_WINDOW_W
            || candidate.height < MIN_WINDOW_H
            || candidate.ex_style & blocked != 0
        {
            continue;
        }
        let area = i64::from(candidate.width) * i64::from(candidate.height);
        match best {
            Some((_, best_area)) if area <= best_area => {}
            _ => best = Some((candidate.hwnd, area)),
        }
    }
    best.map(|(hwnd, _)| hwnd)
}

// SAFETY: EnumWindows invokes this callback with a live HWND and `lparam`
// pointing to the Vec owned by find_title_hwnd for the duration of the call;
// the pointer is null-checked before being dereferenced.
unsafe extern "system" fn enum_window_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let candidates = lparam as *mut Vec<WindowInfo>;
    if candidates.is_null() {
        return TRUE;
    }
    let mut pid = 0u32;
    // SAFETY: `hwnd` comes from EnumWindows and the output is writable.
    unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
    // SAFETY: GetCurrentProcessId has no preconditions.
    if pid != unsafe { GetCurrentProcessId() } {
        return TRUE;
    }
    // SAFETY: `hwnd` is a window handle supplied by EnumWindows.
    let visible = unsafe { IsWindowVisible(hwnd) } != 0;
    let mut rect = RECT::default();
    // SAFETY: `hwnd` is live during enumeration and `rect` is writable.
    let _ = unsafe { GetClientRect(hwnd, &mut rect) };
    // SAFETY: `hwnd` is live and GWL_EXSTYLE is a standard style query.
    let ex_style = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) } as u32;
    let width = (rect.right - rect.left).max(0);
    let height = (rect.bottom - rect.top).max(0);
    // SAFETY: `candidates` points to the vector owned by `find_title_hwnd`,
    // which stays alive for the duration of EnumWindows.
    unsafe {
        (*candidates).push(WindowInfo {
            hwnd: hwnd as isize,
            visible,
            width,
            height,
            ex_style,
        });
    }
    TRUE
}

fn find_title_hwnd() -> Option<isize> {
    let mut candidates: Vec<WindowInfo> = Vec::new();
    // SAFETY: the callback receives a pointer to `candidates`, which outlives
    // this call.
    let enumerated = unsafe {
        EnumWindows(
            Some(enum_window_proc),
            &mut candidates as *mut Vec<WindowInfo> as LPARAM,
        )
    };
    if enumerated == 0 && candidates.is_empty() {
        return None;
    }
    pick_window(&candidates)
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

// SAFETY: Windows invokes this WNDPROC for the fallback window owned by this
// thread; DefWindowProcW handles all messages.
unsafe extern "system" fn fallback_window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: default processing for a window owned by this thread.
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

// SAFETY: called on the dedicated window thread; Win32 class/window names are
// NUL-terminated UTF-16 and all handles are local.
unsafe fn create_fallback_window(width: i32, height: i32) -> isize {
    let class_name = wide("atole_present");
    let window_name = wide("atole");
    // SAFETY: null requests this process's module handle.
    let instance = unsafe { GetModuleHandleW(ptr::null()) };
    let class = WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(fallback_window_proc),
        hInstance: instance,
        lpszClassName: class_name.as_ptr(),
        ..Default::default()
    };
    // SAFETY: `class` has a valid NUL-terminated class name; registering is
    // best-effort (an already-registered class fails harmlessly).
    unsafe { RegisterClassExW(&class) };
    // SAFETY: class/title are NUL-terminated UTF-16 strings; parent/menu are
    // null and the module instance handle is valid.
    let hwnd = unsafe {
        CreateWindowExW(
            0,
            class_name.as_ptr(),
            window_name.as_ptr(),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            100,
            100,
            width,
            height,
            ptr::null_mut(),
            ptr::null_mut(),
            instance,
            ptr::null(),
        )
    };
    hwnd as isize
}

// SAFETY: called on the thread that owns the fallback window; the message loop
// only operates on a local MSG.
unsafe fn pump_messages() {
    let mut msg = MSG::default();
    loop {
        // SAFETY: `msg` is writable and the null filter retrieves messages
        // for this thread's windows.
        let result = unsafe { GetMessageW(&mut msg, ptr::null_mut(), 0, 0) };
        if result <= 0 {
            break;
        }
        // SAFETY: `msg` was filled by GetMessageW for this thread.
        unsafe {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

static FALLBACK_HWND: AtomicIsize = AtomicIsize::new(0);
static FALLBACK_SPAWNED: AtomicBool = AtomicBool::new(false);

fn fallback_window(width: u32, height: u32) -> Option<isize> {
    let existing = FALLBACK_HWND.load(Ordering::Acquire);
    if existing != 0 {
        // SAFETY: IsWindow accepts any value as a window handle.
        if unsafe { IsWindow(existing as HWND) } != 0 {
            return Some(existing);
        }
        FALLBACK_HWND.store(0, Ordering::Release);
    }
    if FALLBACK_SPAWNED.swap(true, Ordering::AcqRel) {
        // One dedicated window thread per process: never spawn a replacement
        // while a previous worker may still own/create or pump a window.
        let settled = FALLBACK_HWND.load(Ordering::Acquire);
        return (settled != 0).then_some(settled);
    }
    let (sender, receiver) = std::sync::mpsc::channel::<isize>();
    let window_w = width.clamp(1, 4096) as i32;
    let window_h = height.clamp(1, 4096) as i32;
    let spawned = std::thread::Builder::new()
        .name("atole-present-window".to_owned())
        .spawn(move || {
            // SAFETY: this thread creates and owns the fallback window; the
            // HWND is sent as an integer value and stored for later callers.
            let hwnd = unsafe { create_fallback_window(window_w, window_h) };
            if hwnd != 0 {
                FALLBACK_HWND.store(hwnd, Ordering::Release);
            }
            let _ = sender.send(hwnd);
            if hwnd != 0 {
                // SAFETY: this is the message-pump thread for that window.
                unsafe { pump_messages() };
            }
        });
    if spawned.is_err() {
        crate::logging::warn(format_args!("stage=fallback_window_thread_failed"));
        return None;
    }
    match receiver.recv_timeout(Duration::from_millis(500)) {
        Ok(hwnd) if hwnd != 0 => Some(hwnd),
        _ => {
            crate::logging::warn(format_args!("stage=fallback_window_failed"));
            None
        }
    }
}

// ---------------------------------------------------------------------------
// Pure format / params / plane / frame-dump helpers
// ---------------------------------------------------------------------------

/// Maps console texture formats to the flip-model swap-chain format,
/// mirroring upstream `swap_format`.
fn swap_format(format: u32) -> Option<u32> {
    match format {
        27..=32 => Some(DXGI_FORMAT_R8G8B8A8_UNORM),
        87 | 90 | 91 => Some(DXGI_FORMAT_B8G8R8A8_UNORM),
        23..=25 => Some(DXGI_FORMAT_R10G10B10A2_UNORM),
        9..=14 => Some(DXGI_FORMAT_R16G16B16A16_FLOAT),
        _ => None,
    }
}

fn swap_chain_flags(tearing: bool) -> u32 {
    if tearing {
        DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING
    } else {
        0
    }
}

fn present_params_for(tearing: bool, vsync: bool) -> (u32, u32) {
    if vsync {
        (1, 0)
    } else {
        (
            0,
            if tearing {
                DXGI_PRESENT_ALLOW_TEARING
            } else {
                0
            },
        )
    }
}

/// Mirrors upstream `present_params()`: `(0, 0)` in the default tearing-off
/// case, `(0, DXGI_PRESENT_ALLOW_TEARING)` with tearing, and `(1, 0)` when
/// `LARP_VSYNC=1` is requested.
fn present_params(tearing: bool) -> (u32, u32) {
    let vsync = std::env::var("LARP_VSYNC").ok().is_some_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "on" | "true"
        )
    });
    present_params_for(tearing, vsync)
}

/// Parses comma-separated 1-based positive present frame numbers, sorting and
/// deduplicating them.
pub fn parse_frame_list(value: &str) -> Result<Vec<u64>, String> {
    let text = value.trim();
    if text.is_empty() {
        return Err("expected one or more positive frame numbers".to_owned());
    }
    let mut frames = Vec::new();
    for part in text.split(',') {
        let part = part.trim();
        if part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err("frame numbers must be positive comma-separated integers".to_owned());
        }
        let frame = part
            .parse::<u64>()
            .map_err(|_| "frame number is out of range".to_owned())?;
        if frame == 0 {
            return Err("frame numbers are 1-based and must be positive".to_owned());
        }
        frames.push(frame);
    }
    frames.sort_unstable();
    frames.dedup();
    Ok(frames)
}

fn format_frame_list(frames: &[u64]) -> String {
    frames
        .iter()
        .map(u64::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

fn parse_plane_bytes(bytes: &[u8; 72]) -> PlaneHeader {
    let token = u64::from_ne_bytes(bytes[0..8].try_into().expect("8-byte token slice"));
    let count = u32::from_ne_bytes(bytes[8..12].try_into().expect("4-byte count slice"));
    let resources = usize::from_ne_bytes(bytes[16..24].try_into().expect("8-byte resources slice"));
    let colour_space =
        u32::from_ne_bytes(bytes[40..44].try_into().expect("4-byte colour space slice"));
    PlaneHeader {
        token,
        count,
        resources,
        colour_space,
    }
}

/// Prefers the HDR10 scene plane (`colour_space == 12`), else the first plane
/// with a non-empty readable-looking resource list.
fn choose_base_plane(planes: &[PlaneHeader]) -> Option<usize> {
    const HDR10_COLOUR_SPACE: u32 = 12;
    let valid = |plane: &PlaneHeader| plane.count > 0 && plane.resources != 0;
    if let Some(index) = planes
        .iter()
        .position(|plane| plane.colour_space == HDR10_COLOUR_SPACE && valid(plane))
    {
        return Some(index);
    }
    planes.iter().position(valid)
}

fn pixel_bytes(format: u32) -> Option<usize> {
    match format {
        DXGI_FORMAT_R8G8B8A8_UNORM | DXGI_FORMAT_B8G8R8A8_UNORM | DXGI_FORMAT_R10G10B10A2_UNORM => {
            Some(4)
        }
        DXGI_FORMAT_R16G16B16A16_FLOAT => Some(8),
        _ => None,
    }
}

fn readback_row_pitch(width: u32, bytes_per_pixel: usize) -> Option<u32> {
    let row_bytes = (width as usize).checked_mul(bytes_per_pixel)?;
    let aligned = row_bytes.checked_add(255)? & !255usize;
    u32::try_from(aligned).ok()
}

/// Extracts top-down tightly packed RGB8 pixels from RGBA8/BGRA8 frame data.
fn extract_bmp_pixels(
    width: u32,
    height: u32,
    format: u32,
    row_pitch: u32,
    data: &[u8],
) -> Option<Vec<u8>> {
    let w = width as usize;
    let h = height as usize;
    let pitch = row_pitch as usize;
    let row_bytes = w.checked_mul(4)?;
    let total = pitch.checked_mul(h)?;
    if w == 0 || h == 0 || pitch < row_bytes || data.len() < total {
        return None;
    }
    let mut rgb = Vec::with_capacity(w.checked_mul(h)?.checked_mul(3)?);
    for y in 0..h {
        let row = &data[y * pitch..y * pitch + row_bytes];
        let (pixels, _) = row.as_chunks::<4>();
        for pixel in pixels {
            match format {
                DXGI_FORMAT_R8G8B8A8_UNORM => {
                    rgb.extend_from_slice(&[pixel[0], pixel[1], pixel[2]]);
                }
                DXGI_FORMAT_B8G8R8A8_UNORM => {
                    rgb.extend_from_slice(&[pixel[2], pixel[1], pixel[0]]);
                }
                _ => return None,
            }
        }
    }
    Some(rgb)
}

/// Encodes top-down RGB8 pixels as a bottom-up 24-bit BMP (54-byte header).
fn encode_bmp_rgb24(width: u32, height: u32, rgb_top_down: &[u8]) -> Option<Vec<u8>> {
    let w = width as usize;
    let h = height as usize;
    let pixel_bytes = w.checked_mul(h)?.checked_mul(3)?;
    if w == 0 || h == 0 || rgb_top_down.len() != pixel_bytes {
        return None;
    }
    let row_stride = (w.checked_mul(3)? + 3) & !3;
    let image_size = row_stride.checked_mul(h)?;
    let file_size = 54usize.checked_add(image_size)?;
    if file_size > u32::MAX as usize {
        return None;
    }
    let mut out = Vec::with_capacity(file_size);
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&(file_size as u32).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&54u32.to_le_bytes());
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(width as i32).to_le_bytes());
    out.extend_from_slice(&(height as i32).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&24u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&(image_size as u32).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    let row_bytes = w * 3;
    for y in (0..h).rev() {
        let row = &rgb_top_down[y * row_bytes..(y + 1) * row_bytes];
        let (pixels, _) = row.as_chunks::<3>();
        for pixel in pixels {
            out.push(pixel[2]);
            out.push(pixel[1]);
            out.push(pixel[0]);
        }
        out.resize(out.len() + (row_stride - row_bytes), 0);
    }
    Some(out)
}

fn build_bmp_from_frame(
    width: u32,
    height: u32,
    format: u32,
    row_pitch: u32,
    data: &[u8],
) -> Option<Vec<u8>> {
    let rgb = extract_bmp_pixels(width, height, format, row_pitch, data)?;
    encode_bmp_rgb24(width, height, &rgb)
}

fn half_to_f32(bits: u16) -> f32 {
    let sign = u32::from(bits >> 15) << 31;
    let exponent = u32::from((bits >> 10) & 0x1f);
    let mantissa = u32::from(bits & 0x3ff);
    let out = if exponent == 0 {
        if mantissa == 0 {
            sign
        } else {
            let mut exp = -14i32;
            let mut frac = mantissa;
            while frac & 0x400 == 0 {
                frac <<= 1;
                exp -= 1;
            }
            frac &= 0x3ff;
            sign | (((exp + 127) as u32) << 23) | (frac << 13)
        }
    } else if exponent == 31 {
        sign | (0xff << 23) | (mantissa << 13)
    } else {
        sign | ((exponent + 127 - 15) << 23) | (mantissa << 13)
    };
    f32::from_bits(out)
}

fn frame_pixel_rgb(format: u32, bytes: &[u8]) -> Option<(f64, f64, f64)> {
    match format {
        DXGI_FORMAT_R8G8B8A8_UNORM => Some((
            f64::from(bytes[0]),
            f64::from(bytes[1]),
            f64::from(bytes[2]),
        )),
        DXGI_FORMAT_B8G8R8A8_UNORM => Some((
            f64::from(bytes[2]),
            f64::from(bytes[1]),
            f64::from(bytes[0]),
        )),
        DXGI_FORMAT_R10G10B10A2_UNORM => {
            let packed = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
            let r = f64::from(packed & 0x3ff) * (255.0 / 1023.0);
            let g = f64::from((packed >> 10) & 0x3ff) * (255.0 / 1023.0);
            let b = f64::from((packed >> 20) & 0x3ff) * (255.0 / 1023.0);
            Some((r, g, b))
        }
        DXGI_FORMAT_R16G16B16A16_FLOAT => {
            let r = (f64::from(half_to_f32(u16::from_le_bytes([bytes[0], bytes[1]]))) * 255.0)
                .clamp(0.0, 255.0);
            let g = (f64::from(half_to_f32(u16::from_le_bytes([bytes[2], bytes[3]]))) * 255.0)
                .clamp(0.0, 255.0);
            let b = (f64::from(half_to_f32(u16::from_le_bytes([bytes[4], bytes[5]]))) * 255.0)
                .clamp(0.0, 255.0);
            Some((r, g, b))
        }
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct FrameStats {
    nonblack_pct: f64,
    mean_r: f64,
    mean_g: f64,
    mean_b: f64,
}

fn frame_stats(
    width: u32,
    height: u32,
    format: u32,
    row_pitch: u32,
    data: &[u8],
) -> Option<FrameStats> {
    let w = width as usize;
    let h = height as usize;
    let pitch = row_pitch as usize;
    let bpp = pixel_bytes(format)?;
    let row_bytes = w.checked_mul(bpp)?;
    let total_bytes = pitch.checked_mul(h)?;
    let pixels = w.checked_mul(h)?;
    if pixels == 0 || pitch < row_bytes || data.len() < total_bytes {
        return None;
    }
    let mut sum_r = 0.0f64;
    let mut sum_g = 0.0f64;
    let mut sum_b = 0.0f64;
    let mut nonblack = 0u64;
    for y in 0..h {
        let row = &data[y * pitch..y * pitch + row_bytes];
        for pixel in row.chunks_exact(bpp) {
            let (r, g, b) = frame_pixel_rgb(format, pixel)?;
            if r > 0.0 || g > 0.0 || b > 0.0 {
                nonblack += 1;
            }
            sum_r += r;
            sum_g += g;
            sum_b += b;
        }
    }
    let count = pixels as f64;
    Some(FrameStats {
        nonblack_pct: (nonblack as f64) * 100.0 / count,
        mean_r: sum_r / count,
        mean_g: sum_g / count,
        mean_b: sum_b / count,
    })
}

// ---------------------------------------------------------------------------
// Presenter state and lifetime
// ---------------------------------------------------------------------------

struct Presenter {
    hwnd: isize,
    swap_chain: *mut c_void,
    swap_chain3: bool,
    queue: *mut c_void,
    device: *mut c_void,
    allocator: *mut c_void,
    cmd_list: *mut c_void,
    fence: *mut c_void,
    fence_next: u64,
    fence_pending: u64,
    width: u32,
    height: u32,
    format: u32,
    buffers: u32,
    tearing: bool,
    back_index: u32,
    /// Source plane resource kept alive while the async GPU copy into the
    /// back buffer may still reference it (released after the fence wait).
    held_source: *mut c_void,
    /// Set when a submitted copy could not be fenced; recycling the allocator
    /// or releasing `held_source` waits for all GPU queues to drain first.
    needs_idle_drain: bool,
}

// SAFETY: every COM pointer in `Presenter` is only accessed while the global
// presenter mutex is held; ownership of each reference is exclusive.
unsafe impl Send for Presenter {}

impl Drop for Presenter {
    fn drop(&mut self) {
        // SAFETY: each pointer is an owned live COM reference; slots 2 and 2
        // are IUnknown::Release. Release order: held source (if any), command
        // list, allocator, fence, swap chain, queue, device.
        unsafe {
            if !self.held_source.is_null() {
                com_release(self.held_source);
            }
            com_release(self.cmd_list);
            com_release(self.allocator);
            com_release(self.fence);
            com_release(self.swap_chain);
            com_release(self.queue);
            com_release(self.device);
        }
    }
}

struct DumpPlan {
    readback: OwnedCom,
    row_pitch: u32,
    total_bytes: usize,
}

struct State {
    presenter: Option<Presenter>,
    present_calls: u64,
    dump_initialized: bool,
    dump_frames: Vec<u64>,
    capture_enabled: bool,
    present_failed_logged: bool,
}

fn state() -> &'static Mutex<State> {
    static STATE: OnceLock<Mutex<State>> = OnceLock::new();
    STATE.get_or_init(|| {
        Mutex::new(State {
            presenter: None,
            present_calls: 0,
            dump_initialized: false,
            dump_frames: Vec::new(),
            capture_enabled: false,
            present_failed_logged: false,
        })
    })
}

// SAFETY: `pc_queue` is the live presenting command queue (AddRef is checked);
// swap-chain parameters were validated from the source descriptor, and every
// created COM reference is owned by the returned Presenter.
unsafe fn create_presenter(
    pc_queue: *mut c_void,
    width: u32,
    height: u32,
    format: u32,
) -> Option<Presenter> {
    let hwnd = match find_title_hwnd() {
        Some(hwnd) => hwnd,
        None => fallback_window(width, height)?,
    };
    let device_ptr = match crate::d3d12_host::device() {
        Ok(ptr) => ptr,
        Err(_) => {
            crate::logging::warn(format_args!("stage=present_device_unavailable"));
            return None;
        }
    };
    let device = OwnedCom::new(device_ptr)?;
    // SAFETY: `pc_queue` is the live command queue presenting to us; keep our
    // own reference for the swap-chain/presenter lifetime.
    let added = unsafe { com_add_ref(pc_queue) };
    if added == 0 {
        return None;
    }
    let queue = OwnedCom::new(pc_queue)?;
    // SAFETY: loads System32\dxgi.dll dynamically and creates the factory
    // through its resolved export.
    let factory = unsafe { create_dxgi_factory() }?;
    crate::logging::info(format_args!(
        "stage=presenter_init hwnd=0x{:x} queue=0x{:x} device=0x{:x} factory=0x{:x}",
        hwnd,
        pc_queue as usize,
        device.as_ptr() as usize,
        factory.as_ptr() as usize
    ));
    // Tearing stays disabled for deterministic bring-up; sync interval 0 with a
    // FLIP_DISCARD windowed swap chain still presents without waiting for vblank.
    let tearing = false;
    let desc = DxgiSwapChainDesc1 {
        width,
        height,
        format,
        stereo: 0,
        sample_desc: DxgiSampleDesc {
            count: 1,
            quality: 0,
        },
        buffer_usage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
        buffer_count: SWAPCHAIN_BUFFERS,
        scaling: DXGI_SCALING_STRETCH,
        swap_effect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
        alpha_mode: DXGI_ALPHA_MODE_UNSPECIFIED,
        flags: swap_chain_flags(tearing),
    };
    // SAFETY: `factory` is a live IDXGIFactory2, `pc_queue`/`device` are live
    // COM objects, `hwnd` a window handle and `desc` a readable stack
    // description. Try the command queue first (the DXGI-recommended path),
    // then the device if the OS DXGI path rejects the queue target. The guard
    // lets overlapping PC device slots (e.g. CreateLifetimeTracker at 57 and
    // CreateFence at 36) reach the real runtime instead of the console hooks.
    let swap_chain1 = {
        let _guard = SwapchainDeviceCallGuard::enter();
        // SAFETY: `factory`, `pc_queue`, `hwnd` and `desc` are live/readable as
        // documented above.
        match unsafe { create_swapchain_for_hwnd(factory.as_ptr(), pc_queue, hwnd, &desc) } {
            Ok(chain) => {
                crate::logging::info(format_args!(
                    "stage=swapchain_create_ok swapchain=0x{:x}",
                    chain.as_ptr() as usize
                ));
                chain
            }
            Err(queue_hr) => {
                log_swapchain_create_failed("queue", queue_hr, hwnd, pc_queue, &desc);
                // SAFETY: `factory`, `device`, `hwnd` and `desc` are live/readable as
                // documented above.
                match unsafe {
                    create_swapchain_for_hwnd(factory.as_ptr(), device.as_ptr(), hwnd, &desc)
                } {
                    Ok(chain) => chain,
                    Err(device_hr) => {
                        log_swapchain_create_failed(
                            "device",
                            device_hr,
                            hwnd,
                            device.as_ptr(),
                            &desc,
                        );
                        return None;
                    }
                }
            }
        }
    };
    // SAFETY: `swap_chain1` is a live IDXGISwapChain1; QueryInterface
    // requests IDXGISwapChain3 for GetCurrentBackBufferIndex.
    let (swap_chain, swap_chain3) =
        match unsafe { com_query_interface(swap_chain1.as_ptr(), &IID_IDXGISWAPCHAIN3) } {
            Some(swap_chain3) => {
                drop(swap_chain1);
                (swap_chain3, true)
            }
            None => (swap_chain1, false),
        };
    crate::logging::info(format_args!(
        "stage=swapchain_raw_created swapchain3={swap_chain3}"
    ));
    // SAFETY: factory2 created the swap chain; hwnd is its window.
    let association =
        unsafe { factory_make_window_association(factory.as_ptr(), hwnd, DXGI_MWA_NO_ALT_ENTER) };
    if association < 0 {
        crate::logging::warn(format_args!(
            "stage=window_association_failed hr=0x{:08x}",
            association as u32
        ));
    }
    drop(factory);
    // SAFETY: `device` is a live host ID3D12Device; each helper forwards the
    // documented PC COM creation ABI.
    let allocator = unsafe { device_create_allocator(device.as_ptr()) }?;
    crate::logging::info(format_args!("stage=presenter_allocator_ready"));
    // SAFETY: `device` and the command allocator created just above are live.
    let cmd_list = unsafe { device_create_graphics_list(device.as_ptr(), allocator.as_ptr()) }?;
    crate::logging::info(format_args!("stage=presenter_list_ready"));
    // SAFETY: creates a fence through the patched device slot and resolves
    // its console wrapper to an owning raw PC fence reference.
    let fence = unsafe { device_create_pc_fence(device.as_ptr()) }?;
    crate::logging::info(format_args!("stage=presenter_fence_ready"));
    let presenter = Presenter {
        hwnd,
        swap_chain: swap_chain.into_raw(),
        swap_chain3,
        queue: queue.into_raw(),
        device: device.into_raw(),
        allocator: allocator.into_raw(),
        cmd_list: cmd_list.into_raw(),
        fence: fence.into_raw(),
        fence_next: 0,
        fence_pending: 0,
        width,
        height,
        format,
        buffers: SWAPCHAIN_BUFFERS,
        tearing,
        back_index: 0,
        held_source: ptr::null_mut(),
        needs_idle_drain: false,
    };
    crate::logging::info(format_args!(
        "stage=swapchain_created hwnd=0x{:x} width={width} height={height} format={format} buffers={} tearing={} swapchain3={}",
        hwnd, SWAPCHAIN_BUFFERS, tearing, swap_chain3
    ));
    Some(presenter)
}

// SAFETY: `plan.readback` is a live READBACK resource sized for
// row_pitch * height and the GPU copy plus fence wait have completed.
unsafe fn dump_readback_to_file(
    plan: &DumpPlan,
    width: u32,
    height: u32,
    format: u32,
    frame: u64,
    planes: u32,
    source_resource: usize,
) {
    let resource = plan.readback.as_ptr();
    // SAFETY: `resource` is a live readback ID3D12Resource created for this
    // dump.
    let map_result = unsafe { resource_map(resource, plan.total_bytes) };
    let Some(mapped) = map_result else {
        static MAP_FAILED: AtomicBool = AtomicBool::new(false);
        log_once_warn(&MAP_FAILED, format_args!("stage=frame_dump_map_failed"));
        return;
    };
    let (stats, bmp, raw) = {
        // SAFETY: Map returned a readable pointer covering `total_bytes` of
        // the readback resource whose size was validated before creation.
        let data = unsafe { std::slice::from_raw_parts(mapped, plan.total_bytes) };
        let stats = frame_stats(width, height, format, plan.row_pitch, data);
        let bmp = build_bmp_from_frame(width, height, format, plan.row_pitch, data);
        let raw = if bmp.is_none() {
            Some(data.to_vec())
        } else {
            None
        };
        (stats, bmp, raw)
    };
    // SAFETY: the pointer returned by Map is unmapped once.
    unsafe { resource_unmap(resource) };
    let (bytes, extension) = match (bmp, raw) {
        (Some(bmp), _) => (bmp, "bmp"),
        (None, Some(raw)) => (raw, "raw"),
        (None, None) => {
            crate::logging::warn(format_args!("stage=frame_dump_encode_failed frame={frame}"));
            return;
        }
    };
    let captures = Path::new("captures");
    if let Err(error) = std::fs::create_dir_all(captures) {
        crate::logging::warn(format_args!(
            "stage=frame_dump_mkdir_failed frame={frame} kind={:?}",
            error.kind()
        ));
        return;
    }
    let filename = format!("frame-{frame}-{}.{extension}", unix_millis());
    let path = captures.join(&filename);
    if let Err(error) = std::fs::write(&path, &bytes) {
        crate::logging::warn(format_args!(
            "stage=frame_dump_write_failed frame={frame} kind={:?}",
            error.kind()
        ));
        return;
    }
    match stats {
        Some(stats) => crate::logging::info(format_args!(
            "stage=frame_dump frame={frame} path=captures/{filename} width={width} height={height} format={format} planes={planes} resource=0x{source_resource:x} nonblack_pct={:.2} mean={:.2},{:.2},{:.2}",
            stats.nonblack_pct, stats.mean_r, stats.mean_g, stats.mean_b
        )),
        None => crate::logging::info(format_args!(
            "stage=frame_dump frame={frame} path=captures/{filename} width={width} height={height} format={format} planes={planes} resource=0x{source_resource:x} stats=unavailable"
        )),
    }
}

fn present_inner(pc_queue: *mut c_void, planes: u32, plane_parameters: *const c_void) -> HRESULT {
    crate::hle::events::note_present_activity();
    let mut guard = state().lock().unwrap_or_else(|e| e.into_inner());
    guard.present_calls = guard.present_calls.wrapping_add(1);
    let frame = guard.present_calls;
    let mut gpu_wait_us = 0u64;

    if !guard.dump_initialized {
        guard.dump_initialized = true;
        guard.capture_enabled = crate::RuntimeConfig::from_env().capture_enabled;
        if let Some(raw) = std::env::var_os(DUMP_FRAME_ENV) {
            let text = raw.to_string_lossy();
            if !text.trim().is_empty() {
                match parse_frame_list(&text) {
                    Ok(frames) => guard.dump_frames = frames,
                    Err(_) => {
                        crate::logging::warn(format_args!("stage=frame_dump_invalid_env"));
                    }
                }
            }
        }
        if !guard.capture_enabled && !guard.dump_frames.is_empty() {
            crate::logging::info(format_args!(
                "stage=frame_dump_disabled capture=0 frames={}",
                format_frame_list(&guard.dump_frames)
            ));
        }
    }
    let dump_requested = guard.capture_enabled && guard.dump_frames.contains(&frame);

    if pc_queue.is_null() {
        static NO_QUEUE: AtomicBool = AtomicBool::new(false);
        log_once_warn(
            &NO_QUEUE,
            format_args!("stage=present_skipped reason=no_queue"),
        );
        return S_OK;
    }
    if planes == 0 || plane_parameters.is_null() {
        static NO_PLANE: AtomicBool = AtomicBool::new(false);
        log_once_info(
            &NO_PLANE,
            format_args!("stage=present_skipped reason=no_plane"),
        );
        return S_OK;
    }
    let plane_count = planes as usize;
    if plane_count > MAX_PLANES {
        static TOO_MANY: AtomicBool = AtomicBool::new(false);
        log_once_warn(
            &TOO_MANY,
            format_args!("stage=present_skipped reason=too_many_planes planes={plane_count}"),
        );
        return S_OK;
    }
    let Some(plane_bytes) = plane_count.checked_mul(size_of::<Plane>()) else {
        return S_OK;
    };
    if !readable_range(plane_parameters, plane_bytes) {
        static BAD_PLANES: AtomicBool = AtomicBool::new(false);
        log_once_warn(
            &BAD_PLANES,
            format_args!("stage=present_skipped reason=unreadable_planes planes={plane_count}"),
        );
        return S_OK;
    }
    let mut headers: Vec<PlaneHeader> = Vec::with_capacity(plane_count);
    for index in 0..plane_count {
        // SAFETY: `readable_range` verified the whole plane array is committed
        // readable for `plane_count` 72-byte `Plane` records; the const
        // assertions above tie that size and layout to `Plane`.
        let bytes: [u8; 72] =
            unsafe { ptr::read_unaligned((plane_parameters as *const [u8; 72]).add(index)) };
        headers.push(parse_plane_bytes(&bytes));
    }
    let Some(base) = choose_base_plane(&headers) else {
        static NO_VALID_PLANE: AtomicBool = AtomicBool::new(false);
        log_once_info(
            &NO_VALID_PLANE,
            format_args!("stage=present_skipped reason=no_valid_plane"),
        );
        return S_OK;
    };
    let plane = headers[base];
    let resources_ptr = plane.resources as *const *const c_void;
    if !readable_range(resources_ptr as *const c_void, size_of::<*const c_void>()) {
        static BAD_RES_LIST: AtomicBool = AtomicBool::new(false);
        log_once_warn(
            &BAD_RES_LIST,
            format_args!("stage=present_skipped reason=unreadable_resources"),
        );
        return S_OK;
    }
    // SAFETY: `readable_range` verified the first resource slot is readable.
    let resource = unsafe { *resources_ptr } as *mut c_void;
    if resource.is_null() || !readable_range(resource as *const c_void, size_of::<*const c_void>())
    {
        static BAD_RES: AtomicBool = AtomicBool::new(false);
        log_once_warn(
            &BAD_RES,
            format_args!("stage=present_skipped reason=invalid_resource"),
        );
        return S_OK;
    }
    // SAFETY: `resource` is a live ID3D12Resource whose first word was
    // checked readable above; GetDesc reads its description.
    let Some(desc) = (unsafe { resource_get_desc(resource) }) else {
        static NO_DESC: AtomicBool = AtomicBool::new(false);
        log_once_warn(
            &NO_DESC,
            format_args!("stage=present_skipped reason=no_desc"),
        );
        return S_OK;
    };
    if desc.dimension != D3D12_RESOURCE_DIMENSION_TEXTURE2D
        || desc.width == 0
        || desc.width > MAX_DIMENSION
        || desc.height == 0
        || u64::from(desc.height) > MAX_DIMENSION
    {
        static BAD_DESC: AtomicBool = AtomicBool::new(false);
        log_once_warn(
            &BAD_DESC,
            format_args!(
                "stage=present_skipped reason=bad_desc dim={} width={} height={} format={}",
                desc.dimension, desc.width, desc.height, desc.format
            ),
        );
        return S_OK;
    }
    let width = desc.width as u32;
    let height = desc.height;
    if desc.sample_desc.count != 1 || desc.depth_or_array_size == 0 || desc.mip_levels == 0 {
        static BAD_SAMPLE: AtomicBool = AtomicBool::new(false);
        log_once_warn(
            &BAD_SAMPLE,
            format_args!(
                "stage=present_skipped reason=bad_sample count={} array={} mips={}",
                desc.sample_desc.count, desc.depth_or_array_size, desc.mip_levels
            ),
        );
        return S_OK;
    }
    let Some(format) = swap_format(desc.format) else {
        static BAD_FORMAT: AtomicBool = AtomicBool::new(false);
        log_once_warn(
            &BAD_FORMAT,
            format_args!(
                "stage=present_skipped reason=unsupported_format format={}",
                desc.format
            ),
        );
        return S_OK;
    };

    if guard.presenter.is_none() {
        // SAFETY: GetCurrentThreadId has no preconditions.
        let tid = unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() };
        crate::logging::info(format_args!("stage=present_thread tid={tid}"));
        // SAFETY: `pc_queue` is the live presenting queue and the swap-chain
        // description was validated from the source descriptor above.
        match unsafe { create_presenter(pc_queue, width, height, format) } {
            Some(presenter) => guard.presenter = Some(presenter),
            None => {
                static CREATE_FAILED: AtomicBool = AtomicBool::new(false);
                log_once_warn(
                    &CREATE_FAILED,
                    format_args!("stage=present_skipped reason=swapchain_unavailable"),
                );
                return S_OK;
            }
        }
    }
    let window_alive = {
        let presenter = guard.presenter.as_ref().expect("presenter set above");
        // SAFETY: IsWindow accepts any handle value safely.
        let alive = unsafe { IsWindow(presenter.hwnd as HWND) };
        alive != 0
    };
    if !window_alive {
        let hwnd = guard
            .presenter
            .as_ref()
            .map_or(0, |presenter| presenter.hwnd);
        crate::logging::info(format_args!(
            "stage=swapchain_window_gone hwnd=0x{:x}",
            hwnd
        ));
        guard.presenter = None;
        return S_OK;
    }
    let presenter = guard.presenter.as_mut().expect("presenter set above");

    if presenter.needs_idle_drain {
        // A previous Present submitted the copy list but could not signal its
        // fence. Do not recycle the allocator/list or release the source until
        // every GPU queue is confirmed idle; retry on the next Present.
        if !timed_gpu_wait(&mut gpu_wait_us, || {
            crate::console_queue::wait_all_queues_idle()
        }) {
            static DRAIN_PENDING: AtomicBool = AtomicBool::new(false);
            log_once_warn(
                &DRAIN_PENDING,
                format_args!("stage=present_skipped reason=drain_pending"),
            );
            return S_OK;
        }
        presenter.needs_idle_drain = false;
        presenter.fence_pending = 0;
        if !presenter.held_source.is_null() {
            // SAFETY: held_source is a COM reference owned by this presenter.
            unsafe { com_release(presenter.held_source) };
            presenter.held_source = ptr::null_mut();
        }
        crate::d3d12_host::reset_native_allocation_arenas();
        if crate::d3d12_host::has_retired_title_shadows() {
            // SAFETY: `wait_all_queues_idle` confirmed every GPU queue is
            // idle, so retired shadow upload buffers are unreferenced.
            unsafe { crate::d3d12_host::harvest_retired_title_shadows() };
        }
    }

    if presenter.width != width || presenter.height != height || presenter.format != format {
        if presenter.fence_pending != 0 {
            // SAFETY: fence is a live PC fence from the presenter.
            let idle = unsafe {
                timed_gpu_wait(&mut gpu_wait_us, || {
                    fence_wait(presenter.fence, presenter.fence_pending, WAIT_TIMEOUT)
                })
            };
            if !idle {
                crate::logging::warn(format_args!("stage=present_fence_timeout frame={frame}"));
            }
        }
        timed_gpu_wait(&mut gpu_wait_us, || {
            crate::console_queue::wait_all_queues_idle()
        });
        // SAFETY: presenter owns a live swap chain and no back-buffer
        // references are held across presents.
        let resized = unsafe {
            swapchain_resize(
                presenter.swap_chain,
                presenter.buffers,
                width,
                height,
                format,
                swap_chain_flags(presenter.tearing),
            )
        };
        if resized < 0 {
            static RESIZE_FAILED: AtomicBool = AtomicBool::new(false);
            log_once_warn(
                &RESIZE_FAILED,
                format_args!(
                    "stage=swapchain_resize_failed hr=0x{:08x} width={width} height={height} format={format}",
                    resized as u32
                ),
            );
            return S_OK;
        }
        presenter.width = width;
        presenter.height = height;
        presenter.format = format;
        presenter.back_index = 0;
        crate::logging::info(format_args!(
            "stage=swapchain_resized width={width} height={height} format={format} buffers={}",
            presenter.buffers
        ));
    }
    if presenter.width != width || presenter.height != height || presenter.format != format {
        return S_OK;
    }
    if swap_format(desc.format) != Some(presenter.format) {
        static FORMAT_MISMATCH: AtomicBool = AtomicBool::new(false);
        log_once_warn(
            &FORMAT_MISMATCH,
            format_args!(
                "stage=present_skipped reason=format_mismatch source={} swapchain={}",
                desc.format, presenter.format
            ),
        );
        return S_OK;
    }
    let back_index = if presenter.swap_chain3 {
        // SAFETY: `swap_chain` was queried as IDXGISwapChain3.
        unsafe { swapchain_current_index(presenter.swap_chain) }.unwrap_or(presenter.back_index)
    } else {
        presenter.back_index
    };
    let back_index = back_index % presenter.buffers.max(1);
    // SAFETY: live swap chain and valid back-buffer index.
    let Some(back) = (unsafe { swapchain_get_buffer(presenter.swap_chain, back_index) }) else {
        static GET_BUFFER_FAILED: AtomicBool = AtomicBool::new(false);
        log_once_warn(
            &GET_BUFFER_FAILED,
            format_args!("stage=present_skipped reason=get_buffer_failed"),
        );
        return S_OK;
    };

    if presenter.fence_pending != 0 {
        // SAFETY: fence is a live PC fence from the presenter.
        let idle = unsafe {
            timed_gpu_wait(&mut gpu_wait_us, || {
                fence_wait(presenter.fence, presenter.fence_pending, WAIT_TIMEOUT)
            })
        };
        if !idle {
            // Never recycle the allocator/command list or overwrite the swap
            // chain while the GPU may still reference them: skip this Present
            // and retry the wait on the next call.
            static FENCE_TIMEOUTS: AtomicU64 = AtomicU64::new(0);
            let n = FENCE_TIMEOUTS.fetch_add(1, Ordering::Relaxed);
            if n == 0 || n.is_multiple_of(60) {
                crate::logging::warn(format_args!(
                    "stage=present_fence_timeout frame={frame} count={}",
                    n + 1
                ));
            }
            return S_OK;
        }
        if !presenter.held_source.is_null() {
            // SAFETY: held_source is a COM reference owned by this presenter.
            unsafe { com_release(presenter.held_source) };
            presenter.held_source = ptr::null_mut();
        }
        if crate::console_queue::queues_currently_idle() {
            // All GPU queues are already idle: descriptor/table allocations
            // from the completed frame and retired title shadows can be
            // recycled. Poll non-blocking here: a title queue may wait on a
            // fence the title signals after this frame, and blocking the
            // present thread on it would starve the GPU into a TDR.
            crate::d3d12_host::reset_native_allocation_arenas();
            if crate::d3d12_host::has_retired_title_shadows() {
                // SAFETY: `queues_currently_idle` confirmed every GPU queue
                // is idle, so retired shadow upload buffers are unreferenced.
                unsafe { crate::d3d12_host::harvest_retired_title_shadows() };
            }
        }
    }
    if presenter.queue != pc_queue {
        // Follow the console queue the title now presents on; the previous
        // queue's copy fence was just confirmed idle above.
        // SAFETY: pc_queue is the live console queue passed to Present.
        let added = unsafe { com_add_ref(pc_queue) };
        if added == 0 {
            return S_OK;
        }
        // SAFETY: presenter.queue is an owned COM reference.
        unsafe { com_release(presenter.queue) };
        presenter.queue = pc_queue;
    }
    // SAFETY: the previous frame's fence wait completed above, so the
    // presenter's live allocator is idle.
    if !(unsafe { command_allocator_reset(presenter.allocator) }) {
        static RESET_FAILED: AtomicBool = AtomicBool::new(false);
        log_once_warn(
            &RESET_FAILED,
            format_args!("stage=present_skipped reason=allocator_reset_failed"),
        );
        return S_OK;
    }
    // SAFETY: the presenter's live command list is closed and its allocator
    // was reset above.
    if !(unsafe { command_list_reset(presenter.cmd_list, presenter.allocator) }) {
        static LIST_RESET_FAILED: AtomicBool = AtomicBool::new(false);
        log_once_warn(
            &LIST_RESET_FAILED,
            format_args!("stage=present_skipped reason=list_reset_failed"),
        );
        return S_OK;
    }

    let mut dump_plan: Option<DumpPlan> = None;
    if dump_requested {
        if let Some(bpp) = pixel_bytes(format) {
            if let Some(row_pitch) = readback_row_pitch(width, bpp) {
                match (row_pitch as usize).checked_mul(height as usize) {
                    Some(total_bytes) if total_bytes > 0 && total_bytes <= MAX_DUMP_BYTES => {
                        // SAFETY: `presenter.device` is a live PC device; the
                        // size was bounded by `MAX_DUMP_BYTES`.
                        if let Some(readback) = unsafe {
                            device_create_readback_buffer(presenter.device, total_bytes as u64)
                        } {
                            dump_plan = Some(DumpPlan {
                                readback,
                                row_pitch,
                                total_bytes,
                            });
                        }
                    }
                    Some(total_bytes) => {
                        static TOO_LARGE: AtomicBool = AtomicBool::new(false);
                        log_once_warn(
                            &TOO_LARGE,
                            format_args!(
                                "stage=frame_dump_skipped reason=readback_too_large bytes={total_bytes}"
                            ),
                        );
                    }
                    None => {}
                }
            }
        }
    }

    let list = presenter.cmd_list;
    let back_ptr = back.as_ptr();
    // SAFETY: live command list, back buffer and source resource.
    let mut recorded = unsafe {
        command_list_transition(
            list,
            back_ptr,
            D3D12_RESOURCE_STATE_PRESENT,
            D3D12_RESOURCE_STATE_COPY_DEST,
        ) && command_list_transition(
            list,
            resource,
            D3D12_RESOURCE_STATE_COMMON,
            D3D12_RESOURCE_STATE_COPY_SOURCE,
        ) && command_list_copy_resource(list, back_ptr, resource)
    };
    let mut back_state = D3D12_RESOURCE_STATE_COPY_DEST;
    if let Some(plan) = dump_plan.as_ref() {
        let dst = D3D12TextureCopyLocation {
            resource: plan.readback.as_ptr(),
            typ: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            data: D3D12TextureCopyLocationData {
                placed_footprint: D3D12PlacedSubresourceFootprint {
                    offset: 0,
                    footprint: D3D12SubresourceFootprint {
                        format,
                        width,
                        height,
                        depth: 1,
                        row_pitch: plan.row_pitch,
                    },
                },
            },
        };
        let src = D3D12TextureCopyLocation {
            resource: back_ptr,
            typ: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            data: D3D12TextureCopyLocationData {
                subresource_index: 0,
            },
        };
        // SAFETY: live command list; placed footprint targets the readback
        // buffer sized for row_pitch * height; source is the back buffer.
        let transitioned = unsafe {
            command_list_transition(
                list,
                back_ptr,
                D3D12_RESOURCE_STATE_COPY_DEST,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            )
        };
        if transitioned {
            back_state = D3D12_RESOURCE_STATE_COPY_SOURCE;
            // SAFETY: live command list and readable copy locations.
            let copied = unsafe { command_list_copy_texture_region(list, &dst, &src) };
            recorded &= copied;
        } else {
            recorded = false;
        }
    }
    // SAFETY: live command list and resources; restores source/back states.
    let restored = unsafe {
        command_list_transition(
            list,
            resource,
            D3D12_RESOURCE_STATE_COPY_SOURCE,
            D3D12_RESOURCE_STATE_COMMON,
        ) && command_list_transition(list, back_ptr, back_state, D3D12_RESOURCE_STATE_PRESENT)
    };
    // SAFETY: `list` is the presenter's live command list in the recording
    // state.
    let closed = restored && unsafe { command_list_close(list) };
    if !recorded || !closed {
        static RECORD_FAILED: AtomicBool = AtomicBool::new(false);
        log_once_warn(
            &RECORD_FAILED,
            format_args!("stage=present_skipped reason=record_failed"),
        );
        return S_OK;
    }

    // Keep the source resource alive until the copy fence is confirmed
    // complete on a later Present; the title may release it right after
    // Present returns while the GPU copy is still in flight. Take the
    // reference before submitting so a failure cannot leave the GPU copy
    // running without a fence or a held source.
    // SAFETY: `resource` is a live D3D12 resource object.
    if unsafe { com_add_ref(resource) } == 0 {
        return S_OK;
    }
    // SAFETY: live queue and a closed live command list.
    if !(unsafe { queue_execute(presenter.queue, list) }) {
        // SAFETY: nothing was submitted, so release the extra reference.
        unsafe { com_release(resource) };
        return S_OK;
    }
    if !presenter.held_source.is_null() {
        // SAFETY: held_source is a COM reference owned by this presenter.
        unsafe { com_release(presenter.held_source) };
    }
    presenter.held_source = resource;
    presenter.fence_next = presenter.fence_next.wrapping_add(1);
    let signal_value = presenter.fence_next;
    // SAFETY: live queue/fence; monotonically increasing signal value.
    presenter.fence_pending =
        match unsafe { queue_signal(presenter.queue, presenter.fence, signal_value) } {
            Some(hr) if hr >= 0 => signal_value,
            _ => {
                static SIGNAL_FAILED: AtomicBool = AtomicBool::new(false);
                log_once_warn(&SIGNAL_FAILED, format_args!("stage=present_signal_failed"));
                // Do not present an unsynchronized copy; the next Present
                // drains the GPU queues before recycling the allocator or
                // releasing the source resource.
                presenter.fence_pending = 0;
                presenter.needs_idle_drain = true;
                return S_OK;
            }
        };

    if let Some(plan) = dump_plan.as_ref() {
        if presenter.fence_pending == signal_value {
            // SAFETY: live fence from the presenter.
            let done = unsafe {
                timed_gpu_wait(&mut gpu_wait_us, || {
                    fence_wait(presenter.fence, signal_value, WAIT_TIMEOUT)
                })
            };
            if done {
                // SAFETY: readback buffer is live and the GPU copy into it
                // has completed.
                unsafe {
                    dump_readback_to_file(plan, width, height, format, frame, planes, resource as usize)
                };
            } else {
                static DUMP_TIMEOUT: AtomicBool = AtomicBool::new(false);
                log_once_warn(
                    &DUMP_TIMEOUT,
                    format_args!("stage=frame_dump_wait_timeout frame={frame}"),
                );
            }
        }
    }

    let (sync_interval, present_flags) = present_params(presenter.tearing);
    let present_start = Instant::now();
    // SAFETY: live swap chain.
    let hr = unsafe { swapchain_present(presenter.swap_chain, sync_interval, present_flags) };
    let prep_us = present_start.elapsed().as_micros().min(u32::MAX as u128) as u32;
    let gpu_wait_us = gpu_wait_us.min(u32::MAX as u64) as u32;
    let stats = crate::frame_clock::on_present(prep_us, gpu_wait_us);
    if frame == 1 || frame.is_multiple_of(30) {
        crate::logging::info(format_args!(
            "stage=present count={frame} sync_interval={sync_interval} flags=0x{:x} hr=0x{:08x}",
            present_flags, hr as u32
        ));
    }
    if frame == 1 || frame.is_multiple_of(120) {
        crate::logging::info(format_args!(
            "stage=frame_stats frame={frame} fps_cap={} avg_fps={:.2} low1_fps={:.2} med_ms={:.2} p95_ms={:.2} p99_ms={:.2} prep_ms={:.2} gpu_wait_ms={:.2}",
            crate::frame_clock::fps_cap(),
            stats.avg_fps,
            stats.one_percent_low_fps,
            stats.median_ms,
            stats.p95_ms,
            stats.p99_ms,
            stats.avg_prep_ms,
            stats.avg_gpu_wait_ms
        ));
        crate::api_stats::log_summary(frame);
        crate::mh_bridge::log_dispatch_mesh_summary(frame);
        crate::title_probe::log_pager_state(frame);
        crate::hle::dstorage::log_progress(frame);
    }
    crate::title_probe::note_state_change(frame);
    if hr < 0 {
        crate::d3d12_host::log_device_removed_reason(hr);
        if !guard.present_failed_logged {
            guard.present_failed_logged = true;
            crate::logging::warn(format_args!(
                "stage=present_failed hr=0x{:08x} frame={frame}",
                hr as u32
            ));
        }
    } else {
        presenter.back_index = (back_index + 1) % presenter.buffers.max(1);
    }
    // `back` is released here after Present, as required by GetBuffer.
    S_OK
}

/// Console `present` sink. Always returns `S_OK` so a presentation error
/// never terminates the title; failures are logged once where useful.
///
/// # Safety
/// `pc_queue` must be a live PC `ID3D12CommandQueue*` (or null);
/// `planes`/`plane_parameters` follow the console `present` contract.
pub(crate) fn present(
    pc_queue: *mut c_void,
    planes: u32,
    plane_parameters: *const c_void,
) -> HRESULT {
    let result = catch_unwind(AssertUnwindSafe(|| {
        present_inner(pc_queue, planes, plane_parameters)
    }));
    match result {
        Ok(hr) => hr,
        Err(_) => {
            static PANIC_LOGGED: AtomicBool = AtomicBool::new(false);
            log_once_warn(&PANIC_LOGGED, format_args!("stage=present_panic"));
            S_OK
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(hwnd: isize, visible: bool, width: i32, height: i32, ex_style: u32) -> WindowInfo {
        WindowInfo {
            hwnd,
            visible,
            width,
            height,
            ex_style,
        }
    }

    #[test]
    fn pick_window_prefers_largest_plausible_visible_window() {
        let candidates = [
            window(0x10, false, 1920, 1080, 0),
            window(0x11, true, 100, 100, 0),
            window(0x12, true, 800, 600, WS_EX_TOOLWINDOW),
            window(0x13, true, 640, 480, 0),
            window(0x14, true, 1280, 720, 0),
            window(0x15, true, 1280, 720, 0),
        ];
        assert_eq!(pick_window(&candidates), Some(0x14));
        assert_eq!(pick_window(&[]), None);
        assert_eq!(
            pick_window(&[window(0x20, true, 319, 200, 0)]),
            None,
            "below minimum width is rejected"
        );
        assert_eq!(
            pick_window(&[window(0x21, true, 320, 199, 0)]),
            None,
            "below minimum height is rejected"
        );
    }

    fn synthetic_plane(token: u64, count: u32, resources: usize, colour_space: u32) -> [u8; 72] {
        let mut bytes = [0u8; 72];
        bytes[0..8].copy_from_slice(&token.to_ne_bytes());
        bytes[8..12].copy_from_slice(&count.to_ne_bytes());
        bytes[16..24].copy_from_slice(&resources.to_ne_bytes());
        bytes[40..44].copy_from_slice(&colour_space.to_ne_bytes());
        bytes
    }

    #[test]
    fn plane_bytes_parse_and_base_selection_prefers_hdr10() {
        let first = parse_plane_bytes(&synthetic_plane(7, 1, 0x1000, 0));
        assert_eq!(
            first,
            PlaneHeader {
                token: 7,
                count: 1,
                resources: 0x1000,
                colour_space: 0,
            }
        );
        let second = parse_plane_bytes(&synthetic_plane(9, 2, 0x2000, 12));
        assert_eq!(second.token, 9);
        assert_eq!(second.count, 2);
        assert_eq!(second.resources, 0x2000);
        assert_eq!(second.colour_space, 12);

        let planes = [first, second];
        assert_eq!(choose_base_plane(&planes), Some(1));
        // HDR10 plane with no resources is skipped in favour of the first
        // valid plane.
        let empty_hdr = PlaneHeader {
            token: 10,
            count: 0,
            resources: 0,
            colour_space: 12,
        };
        let no_ptr_hdr = PlaneHeader {
            token: 11,
            count: 1,
            resources: 0,
            colour_space: 12,
        };
        assert_eq!(choose_base_plane(&[empty_hdr, no_ptr_hdr, first]), Some(2));
        assert_eq!(choose_base_plane(&[empty_hdr, no_ptr_hdr]), None);
    }

    #[test]
    fn swap_format_maps_upstream_families() {
        for input in 27..=32 {
            assert_eq!(swap_format(input), Some(28), "format {input}");
        }
        for input in [87, 90, 91] {
            assert_eq!(swap_format(input), Some(87), "format {input}");
        }
        for input in 23..=25 {
            assert_eq!(swap_format(input), Some(24), "format {input}");
        }
        for input in 9..=14 {
            assert_eq!(swap_format(input), Some(10), "format {input}");
        }
        for input in [0, 1, 8, 15, 22, 26, 33, 86, 92, u32::MAX] {
            assert_eq!(swap_format(input), None, "format {input}");
        }
    }

    #[test]
    fn present_params_mirror_upstream_defaults() {
        assert_eq!(present_params_for(false, false), (0, 0));
        assert_eq!(
            present_params_for(true, false),
            (0, DXGI_PRESENT_ALLOW_TEARING)
        );
        assert_eq!(present_params_for(false, true), (1, 0));
        assert_eq!(present_params_for(true, true), (1, 0));
        assert_eq!(swap_chain_flags(false), 0);
        assert_eq!(swap_chain_flags(true), DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING);
    }

    #[test]
    fn frame_list_parser_accepts_positive_comma_separated_frames() {
        assert_eq!(parse_frame_list("7").unwrap(), vec![7]);
        assert_eq!(parse_frame_list(" 10, 2,10 ,3 ").unwrap(), vec![2, 3, 10]);
        for bad in ["", " ", "0", "1,0", "1,,2", "-1", "1,abc", "1,", "1.5"] {
            assert!(parse_frame_list(bad).is_err(), "should reject {bad:?}");
        }
        assert_eq!(format_frame_list(&[2, 3, 10]), "2,3,10");
    }

    #[test]
    fn bmp_pipeline_from_rgba_and_bgra_frames() {
        // 2x2 RGBA8, row pitch padded to 16 bytes: top row red/green, bottom
        // row blue/white.
        let width = 2u32;
        let height = 2u32;
        let row_pitch = 16u32;
        let mut rgba = vec![0u8; row_pitch as usize * height as usize];
        rgba[0..4].copy_from_slice(&[255, 0, 0, 255]);
        rgba[4..8].copy_from_slice(&[0, 255, 0, 255]);
        rgba[16..20].copy_from_slice(&[0, 0, 255, 255]);
        rgba[20..24].copy_from_slice(&[255, 255, 255, 255]);
        let bmp = build_bmp_from_frame(width, height, DXGI_FORMAT_R8G8B8A8_UNORM, row_pitch, &rgba)
            .unwrap();
        assert_eq!(bmp.len(), 70);
        assert_eq!(&bmp[0..2], b"BM");
        assert_eq!(u32::from_le_bytes(bmp[2..6].try_into().unwrap()), 70);
        assert_eq!(u32::from_le_bytes(bmp[10..14].try_into().unwrap()), 54);
        assert_eq!(u32::from_le_bytes(bmp[14..18].try_into().unwrap()), 40);
        assert_eq!(i32::from_le_bytes(bmp[18..22].try_into().unwrap()), 2);
        assert_eq!(i32::from_le_bytes(bmp[22..26].try_into().unwrap()), 2);
        assert_eq!(u16::from_le_bytes(bmp[26..28].try_into().unwrap()), 1);
        assert_eq!(u16::from_le_bytes(bmp[28..30].try_into().unwrap()), 24);
        assert_eq!(u32::from_le_bytes(bmp[30..34].try_into().unwrap()), 0);
        assert_eq!(u32::from_le_bytes(bmp[34..38].try_into().unwrap()), 16);
        // Bottom-up order: bottom row first (blue, white, padding), then
        // top row (red, green, padding).
        assert_eq!(
            &bmp[54..70],
            &[255, 0, 0, 255, 255, 255, 0, 0, 0, 0, 255, 0, 255, 0, 0, 0]
        );

        // Same pixels in BGRA order produce the identical BMP.
        let mut bgra = vec![0u8; row_pitch as usize * height as usize];
        bgra[0..4].copy_from_slice(&[0, 0, 255, 255]);
        bgra[4..8].copy_from_slice(&[0, 255, 0, 255]);
        bgra[16..20].copy_from_slice(&[255, 0, 0, 255]);
        bgra[20..24].copy_from_slice(&[255, 255, 255, 255]);
        let bmp_bgra =
            build_bmp_from_frame(width, height, DXGI_FORMAT_B8G8R8A8_UNORM, row_pitch, &bgra)
                .unwrap();
        assert_eq!(bmp_bgra, bmp);
        assert!(build_bmp_from_frame(
            width,
            height,
            DXGI_FORMAT_R10G10B10A2_UNORM,
            row_pitch,
            &rgba
        )
        .is_none());
    }

    #[test]
    fn frame_stats_counts_nonblack_and_channel_means() {
        let width = 2u32;
        let height = 2u32;
        let row_pitch = 16u32;
        let mut data = vec![0u8; row_pitch as usize * height as usize];
        data[0..4].copy_from_slice(&[10, 20, 30, 255]);
        data[4..8].copy_from_slice(&[0, 0, 0, 255]);
        data[16..20].copy_from_slice(&[100, 0, 0, 255]);
        data[20..24].copy_from_slice(&[0, 50, 0, 0]);
        let stats =
            frame_stats(width, height, DXGI_FORMAT_R8G8B8A8_UNORM, row_pitch, &data).unwrap();
        assert!((stats.nonblack_pct - 75.0).abs() < 1e-9, "{stats:?}");
        assert!((stats.mean_r - 27.5).abs() < 1e-9, "{stats:?}");
        assert!((stats.mean_g - 17.5).abs() < 1e-9, "{stats:?}");
        assert!((stats.mean_b - 7.5).abs() < 1e-9, "{stats:?}");

        // BGRA order swaps red/blue bytes.
        let stats_bgra =
            frame_stats(width, height, DXGI_FORMAT_B8G8R8A8_UNORM, row_pitch, &data).unwrap();
        assert!((stats_bgra.mean_r - 7.5).abs() < 1e-9, "{stats_bgra:?}");
        assert!((stats_bgra.mean_b - 27.5).abs() < 1e-9, "{stats_bgra:?}");

        // 10-bit packed format: one nonzero pixel decodes to ~255.
        let mut packed = [0u8; 4];
        let white = 1023u32 | (1023u32 << 10) | (1023u32 << 20);
        packed.copy_from_slice(&white.to_le_bytes());
        let stats_10 = frame_stats(1, 1, DXGI_FORMAT_R10G10B10A2_UNORM, 4, &packed).unwrap();
        assert!((stats_10.nonblack_pct - 100.0).abs() < 1e-9);
        assert!((stats_10.mean_r - 255.0).abs() < 1e-6);
        assert!((stats_10.mean_g - 255.0).abs() < 1e-6);
        assert!((stats_10.mean_b - 255.0).abs() < 1e-6);
        assert!(frame_stats(width, height, DXGI_FORMAT_R8G8B8A8_UNORM, 4, &data).is_none());
    }
}
