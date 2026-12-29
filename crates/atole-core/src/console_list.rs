//! Console command-list COM object backed by a real PC D3D12 command list.
//!
//! The title creates its lists through the console `CreateCommandListX`
//! description (device slot 73) with the console `ID3D12GraphicsCommandList5/6`
//! IIDs. Those interfaces use the Xbox 160-slot layout described by
//! `refs/vodka/crates/larp-gpu/src/list.rs`; the inline part of the object is
//! read/written by the title's inlined command-recording code, so the first
//! 2400 bytes must match that layout exactly. All `put` pointers and limits are
//! left at zero so every inline fast-path check fails and falls through to the
//! method table.
//!
//! Every vtable entry wraps a real PC command list created through the
//! device's unhooked PC `CreateCommandList` slot. State-changing calls are
//! forwarded to the PC list while calling the in-process `mh_bridge`
//! (`atole-mh`) helpers that implement mesh-shader/dispatch emulation.

#![allow(clippy::not_unsafe_ptr_arg_deref)]

use core::ffi::c_void;
use std::collections::HashMap;
use std::mem::size_of;
use std::panic::AssertUnwindSafe;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock, RwLock};

use atole_amd_fallback::{far_shadow_mesh, ShadowSkip};
use atole_mh::ExecuteIndirectOutcome;
use mh_d3d12_raw::guids::{
    guid_eq, IID_ID3D12_COMMAND_LIST, IID_ID3D12_DEVICE_CHILD, IID_ID3D12_GRAPHICS_COMMAND_LIST6,
    IID_ID3D12_GRAPHICS_COMMAND_LIST7, IID_ID3D12_OBJECT, IID_ID3D12_PAGEABLE, IID_IUNKNOWN,
};
use mh_d3d12_raw::types::{
    D3D12BarrierGroup, D3D12CpuDescriptorHandle,
    D3D12IndexBufferView, D3D12Rect, D3D12ResourceBarrier, D3D12ResourceBarrierUnion,
    D3D12ResourceUavBarrier, D3D12VertexBufferView,
    D3D12_BARRIER_ACCESS_COPY_DEST, D3D12_BARRIER_ACCESS_DEPTH_STENCIL_WRITE,
    D3D12_BARRIER_ACCESS_RENDER_TARGET, D3D12_BARRIER_ACCESS_RESOLVE_DEST,
    D3D12_BARRIER_ACCESS_STREAM_OUTPUT, D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
    D3D12_BARRIER_ACCESS_VIDEO_DECODE_WRITE, D3D12_BARRIER_ACCESS_VIDEO_ENCODE_WRITE,
    D3D12_BARRIER_ACCESS_VIDEO_PROCESS_WRITE,
    D3D12_BARRIER_ACCESS_RAYTRACING_ACCELERATION_STRUCTURE_WRITE, D3D12_BARRIER_TYPE_BUFFER,
    D3D12_BARRIER_TYPE_GLOBAL, D3D12_BARRIER_TYPE_TEXTURE, D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
    D3D12_RESOURCE_BARRIER_TYPE_UAV, D3D12_RESOURCE_STATE_COPY_DEST,
    D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
};
use windows_sys::core::{GUID, HRESULT};

// ---------------------------------------------------------------------------
// HRESULTs used by the wrapper
// ---------------------------------------------------------------------------
const S_OK: HRESULT = 0;
const E_FAIL: HRESULT = 0x8000_4005_u32 as i32;
const E_INVALIDARG: HRESULT = 0x8007_0057_u32 as i32;
const E_NOINTERFACE: HRESULT = 0x8000_4002_u32 as i32;
const E_POINTER: HRESULT = 0x8000_4003_u32 as i32;
const NOT_FOUND: HRESULT = 0x887A_0002_u32 as i32;
const MORE_DATA: HRESULT = 0x887A_0003_u32 as i32;

pub const CONSOLE_IID_GRAPHICS_COMMAND_LIST5: GUID =
    GUID::from_u128(0x5505_0859_4024_474c_98cf_645b_51dc_4874);
pub const CONSOLE_IID_GRAPHICS_COMMAND_LIST6: GUID =
    GUID::from_u128(0xc382_7890_4024_474c_98cf_645b_51dc_4874);

/// Console `CreateCommandListX` descriptor `{kind, flags, nodes, barrier_batch}`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct ConsoleListDesc {
    pub kind: u32,
    pub flags: u32,
    pub nodes: u32,
    pub barrier_batch: u32,
}

/// Maximum slots in the console list method table.
const MAX_SLOTS: usize = 160;
/// Offset of the first Rust-only field (end of the title-visible inline area).
const INLINE_SIZE: usize = 2400;

/// Global newer-layout switch. The target title creates the device as
/// `ID3D12Device11`, which selects the newer console list layout where every
/// base slot >= 59 is shifted by two and slots 142/146/148 exist.
static NEWER_LAYOUT: AtomicBool = AtomicBool::new(true);

/// Sets whether newly created console lists use the newer (slot >= 59 shifted)
/// layout. Called from the device-creation hook with the requested device IID.
pub fn set_newer_layout(newer: bool) {
    NEWER_LAYOUT.store(newer, Ordering::Relaxed);
}

/// Whether console lists currently use the newer layout (default: true).
pub fn newer_layout() -> bool {
    NEWER_LAYOUT.load(Ordering::Relaxed)
}

/// Serializes tests that temporarily flip `NEWER_LAYOUT` with tests that
/// create/use console command lists.
#[cfg(test)]
pub(crate) static TEST_NEWER_LAYOUT_LOCK: Mutex<()> = Mutex::new(());

/// The inline layout the title's inlined code reads.
#[repr(C)]
#[allow(dead_code)]
struct ConsoleList {
    /// Offset 0: pointer to the 160-slot immutable method table.
    functions: *const *const (),
    /// Offset 8: device index / bookkeeping bits; zero.
    bits: u32,
    /// Offset 12: COM reference count (starts at 1).
    refs: AtomicU32,
    /// Offset 16: command-list type (`D3D12_COMMAND_LIST_TYPE`).
    kind: u32,
    /// Offset 24: put pointer + four limits, all zero so inline fast paths fail.
    put: [u64; 5],
    reserved: [u32; 64],
    graphics_root_headers: [u32; 128],
    compute_root_headers: [u32; 128],
    pipeline_shadow: [u32; 8],
    newer: [u32; 256],
    /// Rust-only state appended after the title-visible 0x960-byte prefix.
    state: *mut ListState,
}

const _: () = assert!(core::mem::offset_of!(ConsoleList, bits) == 8);
const _: () = assert!(core::mem::offset_of!(ConsoleList, refs) == 12);
const _: () = assert!(core::mem::offset_of!(ConsoleList, kind) == 16);
const _: () = assert!(core::mem::offset_of!(ConsoleList, put) == 24);
const _: () = assert!(core::mem::offset_of!(ConsoleList, reserved) == 64);
const _: () = assert!(core::mem::offset_of!(ConsoleList, graphics_root_headers) == 320);
const _: () = assert!(core::mem::offset_of!(ConsoleList, compute_root_headers) == 832);
const _: () = assert!(core::mem::offset_of!(ConsoleList, pipeline_shadow) == 1344);
const _: () = assert!(core::mem::offset_of!(ConsoleList, newer) == 1376);
const _: () = assert!(core::mem::offset_of!(ConsoleList, state) == INLINE_SIZE);
const _: () = assert!(size_of::<ConsoleList>() == INLINE_SIZE + size_of::<*mut ListState>());

/// Per-command-list far-shadow guard state (`ATOLE_SKIP_SHADOW_MESH`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct ShadowMeshState {
    /// Resource size `(width, height)` of the DSV bound with zero RTVs.
    depth_only_size: Option<(u32, u32)>,
    /// First viewport `[x, y, width, height]` bound on the list.
    first_viewport: Option<[f32; 4]>,
}

/// Immutable per-wrapper state kept outside the title-visible layout.
struct ListState {
    pc_list: *mut c_void,
    device: *mut c_void,
    stored_iid: GUID,
    kind: u32,
    newer: bool,
    private: Mutex<Vec<([u8; 16], Vec<u8>)>>,
    uploads: Mutex<Vec<Vec<u8>>>,
    /// Shadow-cascade skip tracking (cleared on Reset/ClearState/destroy).
    shadow_mesh: Mutex<ShadowMeshState>,
}

#[derive(Default)]
struct Registry {
    /// Console wrapper address -> underlying PC command list address.
    console_to_pc: HashMap<usize, usize>,
    /// Underlying PC command list address -> host device address.
    pc_to_device: HashMap<usize, usize>,
}

fn registry() -> &'static RwLock<Registry> {
    static REGISTRY: OnceLock<RwLock<Registry>> = OnceLock::new();
    REGISTRY.get_or_init(|| RwLock::new(Registry::default()))
}

fn register_mapping(console: usize, pc_list: *mut c_void, device: *mut c_void) {
    let mut reg = registry().write().unwrap_or_else(|e| e.into_inner());
    reg.console_to_pc.insert(console, pc_list as usize);
    if !pc_list.is_null() {
        reg.pc_to_device
            .insert(pc_list as usize, device as usize);
    }
}

fn guid_text(g: &GUID) -> String {
    format!(
        "{:08x}-{:04x}-{:04x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        g.data1,
        g.data2,
        g.data3,
        g.data4[0],
        g.data4[1],
        g.data4[2],
        g.data4[3],
        g.data4[4],
        g.data4[5],
        g.data4[6],
        g.data4[7]
    )
}

fn guid_bytes(g: &GUID) -> [u8; 16] {
    let mut out = [0u8; 16];
    out[0..4].copy_from_slice(&g.data1.to_le_bytes());
    out[4..6].copy_from_slice(&g.data2.to_le_bytes());
    out[6..8].copy_from_slice(&g.data3.to_le_bytes());
    out[8..16].copy_from_slice(&g.data4);
    out
}

fn is_console_list_iid(iid: &GUID) -> bool {
    guid_eq(iid, &CONSOLE_IID_GRAPHICS_COMMAND_LIST5)
        || guid_eq(iid, &CONSOLE_IID_GRAPHICS_COMMAND_LIST6)
}

/// Every command-list IID (console List5/6 plus PC `ID3D12CommandList` /
/// `ID3D12GraphicsCommandList` .. List10) must receive the console wrapper:
/// vodka's `LIST_IIDS` returns the console object for all of them, and the
/// console calling convention differs from PC slots past 26/59.
fn is_wrapped_list_iid(iid: &GUID) -> bool {
    use mh_d3d12_raw::guids as g;
    is_console_list_iid(iid)
        || guid_eq(iid, &IID_ID3D12_COMMAND_LIST)
        || guid_eq(iid, &g::IID_ID3D12_GRAPHICS_COMMAND_LIST)
        || guid_eq(iid, &g::IID_ID3D12_GRAPHICS_COMMAND_LIST1)
        || guid_eq(iid, &g::IID_ID3D12_GRAPHICS_COMMAND_LIST2)
        || guid_eq(iid, &g::IID_ID3D12_GRAPHICS_COMMAND_LIST3)
        || guid_eq(iid, &g::IID_ID3D12_GRAPHICS_COMMAND_LIST4)
        || guid_eq(iid, &g::IID_ID3D12_GRAPHICS_COMMAND_LIST5)
        || guid_eq(iid, &g::IID_ID3D12_GRAPHICS_COMMAND_LIST6)
        || guid_eq(iid, &g::IID_ID3D12_GRAPHICS_COMMAND_LIST7)
        || guid_eq(iid, &g::IID_ID3D12_GRAPHICS_COMMAND_LIST8)
        || guid_eq(iid, &g::IID_ID3D12_GRAPHICS_COMMAND_LIST9)
        || guid_eq(iid, &g::IID_ID3D12_GRAPHICS_COMMAND_LIST10)
}

fn is_known_list_iid(iid: &GUID, stored: Option<GUID>) -> bool {
    is_wrapped_list_iid(iid)
        || guid_eq(iid, &IID_IUNKNOWN)
        || guid_eq(iid, &IID_ID3D12_OBJECT)
        || guid_eq(iid, &IID_ID3D12_DEVICE_CHILD)
        || guid_eq(iid, &IID_ID3D12_PAGEABLE)
        || stored.is_some_and(|stored| guid_eq(iid, &stored))
}

// ---------------------------------------------------------------------------
// Logging helpers
// ---------------------------------------------------------------------------

static SLOT_LOGGED: [AtomicBool; MAX_SLOTS] = [const { AtomicBool::new(false) }; MAX_SLOTS];

fn trace_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var_os("ATOLE_TRACE_MESH_HOOKS")
            .is_some_and(|v| v != "0" && !v.is_empty())
    })
}

fn trace(tag: &str) {
    if trace_on() {
        crate::logging::info(format_args!("stage=trace_cl {tag}"));
    }
}

fn log_slot_once(slot: usize) -> bool {
    if slot >= MAX_SLOTS {
        return false;
    }
    !SLOT_LOGGED[slot].swap(true, Ordering::Relaxed)
}

fn diagnostic_slot(list: *mut ConsoleList, base: usize) -> usize {
    if base < 59 {
        return base;
    }
    let newer = unsafe { state_of(list) }.map_or_else(newer_layout, |state| state.newer);
    if newer {
        base + 2
    } else {
        base
    }
}

/// Runs `f`, catching any unwind so it never crosses an `extern "system"` edge.
fn catch_ffi<R>(slot: usize, default: R, f: impl FnOnce() -> R) -> R {
    if trace_on() && slot != 2 {
        crate::logging::info(format_args!("stage=trace_cl slot={slot}"));
    }
    let result = match std::panic::catch_unwind(AssertUnwindSafe(f)) {
        Ok(value) => value,
        Err(_) => {
            if log_slot_once(slot) {
                crate::logging::warn(format_args!(
                    "stage=console_list_panic slot={slot} once=true"
                ));
            }
            default
        }
    };
    crate::d3d12_host::check_device_removed("console_list", || {
        format!("slot={slot} method={}", console_slot_name(slot))
    });
    result
}

/// Diagnostic label for a console command-list vtable slot (used only when
/// `ATOLE_TRACE_DEVICE_REMOVAL` is enabled).
fn console_slot_name(slot: usize) -> &'static str {
    match slot {
        9 => "close",
        12 => "draw_instanced",
        13 => "draw_indexed_instanced",
        16 => "copy_texture_region",
        20 => "ia_set_primitive_topology",
        25 => "set_pipeline_state",
        26 => "resource_barrier",
        32 => "set_descriptor_heaps",
        34 => "set_graphics_root_signature",
        36 => "set_graphics_root_descriptor_table",
        38 => "set_graphics_root_32bit_constant",
        40 => "set_graphics_root_32bit_constants",
        42 => "set_graphics_root_cbv",
        44 => "set_graphics_root_srv",
        46 => "set_graphics_root_uav",
        47 => "ia_set_index_buffer",
        48 => "ia_set_vertex_buffers",
        50 => "om_set_render_targets",
        51 => "clear_depth_stencil_view",
        52 => "clear_render_target_view",
        59 | 61 => "execute_indirect",
        83 | 85 => "copy_texture_region_x",
        98 | 100 => "dispatch_mesh_x",
        127 | 129 => "dispatch_mesh",
        _ => "other",
    }
}

// ---------------------------------------------------------------------------
// Wrapper access / PC vtable forwarding
// ---------------------------------------------------------------------------

unsafe fn state_of<'a>(this: *mut ConsoleList) -> Option<&'a ListState> {
    if this.is_null() {
        return None;
    }
    let state = (*this).state;
    if state.is_null() {
        None
    } else {
        Some(&*state)
    }
}

unsafe fn pc_of(this: *mut ConsoleList) -> *mut c_void {
    state_of(this).map_or(ptr::null_mut(), |state| state.pc_list)
}

// ---------------------------------------------------------------------------
// Far-shadow mesh skip guard (`ATOLE_SKIP_SHADOW_MESH=far|all|off|keep=N`)
// ---------------------------------------------------------------------------

static SHADOW_MESH_SKIPS: AtomicU64 = AtomicU64::new(0);
static DRAW_INSTANCED_CALLS: AtomicU64 = AtomicU64::new(0);
static DRAW_INDEXED_CALLS: AtomicU64 = AtomicU64::new(0);
static DISPATCH_MESH_CALLS: AtomicU64 = AtomicU64::new(0);
static ROOT_DETAIL_ENABLED: AtomicBool = AtomicBool::new(false);
static ROOT_DETAIL_EVENTS: AtomicU64 = AtomicU64::new(0);
static ROOT_VA_UNMAPPED_COUNTS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// Starts bounded per-call root-state tracing (diagnostic, only when
/// `ATOLE_TRACE_DEVICE_REMOVAL` is enabled). Called when the first emulated
/// mesh PSO is bound or dispatched.
pub(crate) fn enable_root_call_detail() {
    if crate::d3d12_host::trace_device_removal_enabled() {
        ROOT_DETAIL_ENABLED.store(true, Ordering::Relaxed);
    }
}

fn root_detail_trace() -> bool {
    if !ROOT_DETAIL_ENABLED.load(Ordering::Relaxed)
        || !crate::d3d12_host::trace_device_removal_enabled()
    {
        return false;
    }
    ROOT_DETAIL_EVENTS.fetch_add(1, Ordering::Relaxed) < 512
}
static EXECUTE_INDIRECT_CALLS: AtomicU64 = AtomicU64::new(0);
static MESH_INDIRECT_EMULATED: AtomicU64 = AtomicU64::new(0);
static MESH_INDIRECT_FAILED: AtomicU64 = AtomicU64::new(0);
static TOTAL_DRAW_CALLS: AtomicU64 = AtomicU64::new(0);

fn record_draw_summary(counter: &AtomicU64) {
    counter.fetch_add(1, Ordering::Relaxed);
    let total = TOTAL_DRAW_CALLS.fetch_add(1, Ordering::Relaxed) + 1;
    if matches!(total, 1 | 64 | 512) || total.is_multiple_of(4096) {
        crate::logging::info(format_args!(
            "stage=draw_summary draw_instanced={} draw_indexed={} execute_indirect={} dispatch_mesh={}",
            DRAW_INSTANCED_CALLS.load(Ordering::Relaxed),
            DRAW_INDEXED_CALLS.load(Ordering::Relaxed),
            EXECUTE_INDIRECT_CALLS.load(Ordering::Relaxed),
            DISPATCH_MESH_CALLS.load(Ordering::Relaxed),
        ));
    }
}

/// Diagnostic count of mesh draws omitted by the far-shadow guard.
pub fn shadow_mesh_skipped_count() -> u64 {
    SHADOW_MESH_SKIPS.load(Ordering::Relaxed)
}

/// Pure decision helper: skips a mesh draw only when the bound target is a
/// depth-only atlas cell that [`far_shadow_mesh`] classifies as far. Missing
/// depth-only/viewport state, non-square viewports, non-atlas depth maps and
/// `ShadowSkip::Off` all keep the draw.
fn should_skip_shadow_mesh(skip: ShadowSkip, state: &ShadowMeshState) -> bool {
    let Some((depth_w, depth_h)) = state.depth_only_size else {
        return false;
    };
    let Some([vp_x, vp_y, vp_w, vp_h]) = state.first_viewport else {
        return false;
    };
    far_shadow_mesh(skip, depth_w, depth_h, vp_x, vp_y, vp_w, vp_h)
}

fn clear_shadow_mesh_state(state: &ListState) {
    let mut guard = state
        .shadow_mesh
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    *guard = ShadowMeshState::default();
}

/// Releases the upload blocks allocated through `AllocateUpload` for the
/// previous recording session. Pointers returned from `AllocateUpload` are
/// only valid until the command list is reset/closed.
fn clear_list_uploads(state: &ListState) {
    state
        .uploads
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
}

// SAFETY: `this` is null or our live console list wrapper pointer.
unsafe fn shadow_mesh_should_skip(this: *mut ConsoleList) -> bool {
    let skip = crate::d3d12_host::runtime_shadow_skip();
    if skip == ShadowSkip::Off {
        return false;
    }
    let Some(state) = state_of(this) else {
        return false;
    };
    let guard = state
        .shadow_mesh
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    should_skip_shadow_mesh(skip, &guard)
}

/// Only `NotMesh` ExecuteIndirect calls may fall through to the host slot;
/// emulated and failed mesh signatures never reach native dispatch.
fn execute_indirect_forwards_native(outcome: ExecuteIndirectOutcome) -> bool {
    matches!(outcome, ExecuteIndirectOutcome::NotMesh)
}

/// Reads a raw function pointer from `pc`'s vtable at `slot`.
unsafe fn pc_slot(pc: *mut c_void, slot: usize) -> Option<*const ()> {
    if pc.is_null() {
        return None;
    }
    // Object -> vtable (`*const *const ()`) -> slot (`*const ()`).
    let vtable: *const *const () = *(pc as *const *const *const ());
    if vtable.is_null() {
        return None;
    }
    let entry: *const () = *vtable.add(slot);
    if entry.is_null() {
        None
    } else {
        Some(entry)
    }
}

macro_rules! pc_call {
    ($pc:expr, $slot:expr, $ty:ty $(, $arg:expr)* $(,)?) => {{
        let pc = $pc;
        // SAFETY: caller is inside an unsafe context and guarantees `pc` is a
        // live COM object whose vtable has `slot` with signature `$ty`.
        match pc_slot(pc, $slot) {
            Some(raw) => {
                let f: $ty = std::mem::transmute(raw);
                let result = f(pc $(, $arg)*);
                crate::d3d12_host::check_device_removed("console_list_call", || {
                    format!("slot={}", stringify!($slot))
                });
                Some(result)
            }
            None => None,
        }
    }};
}

// PC vtable slots not covered by `mh_d3d12_raw::vtables::slots`.
const PC_CL_CLEAR_DEPTH_STENCIL_VIEW: usize = 47;
const PC_CL_CLEAR_RENDER_TARGET_VIEW: usize = 48;
const PC_CL_BEGIN_QUERY: usize = 52;
const PC_CL_END_QUERY: usize = 53;
const PC_CL_RESOLVE_QUERY_DATA: usize = 54;

unsafe fn release_pc_list(pc: *mut c_void) {
    if pc.is_null() {
        return;
    }
    if let Some(raw) = pc_slot(pc, 2) {
        let release: unsafe extern "system" fn(*mut c_void) -> u32 =
            std::mem::transmute(raw);
        let _ = release(pc);
    }
}

unsafe fn release_wrapper(
    this: *mut ConsoleList,
    release_pc: unsafe fn(*mut c_void),
    use_bridge: bool,
) -> u32 {
    if this.is_null() {
        return 0;
    }
    let updated = (*this)
        .refs
        .try_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1));
    match updated {
        Ok(1) => {
            let state_ptr = (*this).state;
            (*this).state = ptr::null_mut();
            let pc_list = if state_ptr.is_null() {
                ptr::null_mut()
            } else {
                (*state_ptr).pc_list
            };
            {
                let mut reg = registry().write().unwrap_or_else(|e| e.into_inner());
                reg.console_to_pc.remove(&(this as usize));
                if !pc_list.is_null() {
                    reg.pc_to_device.remove(&(pc_list as usize));
                }
            }
            if use_bridge && !pc_list.is_null() {
                crate::mh_bridge::on_cl_destroyed(pc_list);
            }
            if !pc_list.is_null() {
                crate::d3d12_host::forget_list_root_context(pc_list);
            }
            if !state_ptr.is_null() {
                // SAFETY: `state_ptr` is our live boxed ListState until dropped.
                clear_shadow_mesh_state(unsafe { &*state_ptr });
                clear_list_uploads(unsafe { &*state_ptr });
                // SAFETY: last reference; reclaim the per-wrapper state.
                drop(unsafe { Box::from_raw(state_ptr) });
            }
            if !pc_list.is_null() {
                release_pc(pc_list);
            }
            drop(Box::from_raw(this));
            0
        }
        Ok(n) => n - 1,
        Err(_) => 0,
    }
}

// ---------------------------------------------------------------------------
// Public entry points
// ---------------------------------------------------------------------------

/// Device slot 73 (`CreateCommandListX`) hook target.
///
/// If `iid` is the console `ID3D12GraphicsCommandList5` or `List6` IID, creates
/// a console COM object wrapping a real PC command list. Otherwise forwards to
/// `orig_create_list` with the PC `CreateCommandList` signature.
///
/// # Safety
/// `device` must be a live PC `ID3D12Device`, `desc`/`iid`/`out` must follow
/// the console `CreateCommandListX` contract, and `orig_create_list` must be
/// the device's unhooked PC `CreateCommandList` method.
pub unsafe fn create_command_list_x(
    device: *mut c_void,
    desc: *const ConsoleListDesc,
    allocator: *mut c_void,
    pipeline: *mut c_void,
    iid: *const GUID,
    out: *mut *mut c_void,
    orig_create_list: unsafe extern "system" fn(
        *mut c_void,
        u32,
        u32,
        *mut c_void,
        *mut c_void,
        *const GUID,
        *mut *mut c_void,
    ) -> HRESULT,
) -> HRESULT {
    if !out.is_null() {
        *out = ptr::null_mut();
    }
    match std::panic::catch_unwind(AssertUnwindSafe(|| unsafe {
        create_command_list_x_inner(
            device,
            desc,
            allocator,
            pipeline,
            iid,
            out,
            orig_create_list,
        )
    })) {
        Ok(hr) => hr,
        Err(_) => {
            if !out.is_null() {
                *out = ptr::null_mut();
            }
            crate::logging::warn(format_args!("stage=console_list_create_panic"));
            E_FAIL
        }
    }
}

unsafe fn create_command_list_x_inner(
    device: *mut c_void,
    desc: *const ConsoleListDesc,
    allocator: *mut c_void,
    pipeline: *mut c_void,
    iid: *const GUID,
    out: *mut *mut c_void,
    orig_create_list: unsafe extern "system" fn(
        *mut c_void,
        u32,
        u32,
        *mut c_void,
        *mut c_void,
        *const GUID,
        *mut *mut c_void,
    ) -> HRESULT,
) -> HRESULT {
    if desc.is_null() || iid.is_null() || out.is_null() || device.is_null() {
        return E_INVALIDARG;
    }
    let desc = *desc;
    let requested_iid = *iid;
    let node_mask = if desc.nodes > 1 { 0 } else { desc.nodes };

    if !is_wrapped_list_iid(&requested_iid) {
        return orig_create_list(
            device,
            node_mask,
            desc.kind,
            allocator,
            pipeline,
            iid,
            out,
        );
    }
    if allocator.is_null() {
        return E_INVALIDARG;
    }

    // Never pass a lightweight emulated stand-in PSO into the real PC driver.
    let real_pipeline = if !pipeline.is_null() && atole_mh::is_emu_pso(pipeline) {
        ptr::null_mut()
    } else {
        pipeline
    };

    let mut pc_list = ptr::null_mut();
    let mut has_list7 = false;
    let mut hr = E_FAIL;
    // Prefer List7 (Barrier) then fall back through older PC interfaces so the
    // wrapper works on inbox runtimes without ID3D12GraphicsCommandList6/7.
    // DispatchMesh is always emulated (never called natively), and all bridge
    // ops exist on base ID3D12GraphicsCommandList.
    let candidates = [
        (&IID_ID3D12_GRAPHICS_COMMAND_LIST7, true),
        (&IID_ID3D12_GRAPHICS_COMMAND_LIST6, false),
        (&mh_d3d12_raw::guids::IID_ID3D12_GRAPHICS_COMMAND_LIST5, false),
        (&mh_d3d12_raw::guids::IID_ID3D12_GRAPHICS_COMMAND_LIST4, false),
        (&mh_d3d12_raw::guids::IID_ID3D12_GRAPHICS_COMMAND_LIST1, false),
        (&mh_d3d12_raw::guids::IID_ID3D12_GRAPHICS_COMMAND_LIST, false),
        (&IID_ID3D12_COMMAND_LIST, false),
    ];
    for (candidate_iid, is_list7) in candidates {
        let mut candidate = ptr::null_mut();
        hr = orig_create_list(
            device,
            node_mask,
            desc.kind,
            allocator,
            real_pipeline,
            candidate_iid,
            &mut candidate,
        );
        if hr >= 0 && !candidate.is_null() {
            pc_list = candidate;
            has_list7 = is_list7;
            break;
        }
    }
    if hr < 0 || pc_list.is_null() {
        crate::logging::warn(format_args!(
            "stage=console_list_create_failed hr=0x{:08x} iid={} kind={}",
            hr as u32,
            guid_text(&requested_iid),
            desc.kind
        ));
        return if hr < 0 { hr } else { E_FAIL };
    }

    let newer = newer_layout();
    let table: &'static [*const (); MAX_SLOTS] = if newer {
        &NEWER_LIST_FUNCTIONS.0
    } else {
        &LIST_FUNCTIONS.0
    };
    let state = Box::new(ListState {
        pc_list,
        device,
        stored_iid: requested_iid,
        kind: desc.kind,
        newer,
        private: Mutex::new(Vec::new()),
        uploads: Mutex::new(Vec::new()),
        shadow_mesh: Mutex::new(ShadowMeshState::default()),
    });
    let list = Box::new(ConsoleList {
        functions: table.as_ptr(),
        bits: 0,
        refs: AtomicU32::new(1),
        kind: desc.kind,
        put: [0; 5],
        reserved: [0; 64],
        graphics_root_headers: [0; 128],
        compute_root_headers: [0; 128],
        pipeline_shadow: [0; 8],
        newer: [0; 256],
        state: Box::into_raw(state),
    });
    let console_ptr = Box::into_raw(list);
    register_mapping(console_ptr as usize, pc_list, device);
    crate::mh_bridge::register_list_device(pc_list, device);
    // CreateCommandList starts like a Reset with the initial pipeline state.
    crate::mh_bridge::on_cl_reset(pc_list, pipeline as usize);
    *out = console_ptr.cast::<c_void>();
    crate::logging::info(format_args!(
        "stage=console_list_created kind={} flags={} nodes={} barrier_batch={} iid={} newer={} has_list7={} pc=0x{:x} console=0x{:x}",
        desc.kind,
        desc.flags,
        desc.nodes,
        desc.barrier_batch,
        guid_text(&requested_iid),
        newer,
        has_list7,
        pc_list as usize,
        console_ptr as usize,
    ));
    S_OK
}

/// If `ptr` is a live console list wrapper, returns its underlying real PC
/// list pointer; otherwise returns `ptr` unchanged.
///
/// # Safety
/// `ptr` must be null or a valid COM interface pointer (or an opaque value
/// being passed through).
pub unsafe fn resolve_pc_list(ptr: *mut c_void) -> *mut c_void {
    if ptr.is_null() {
        return ptr;
    }
    let reg = registry().read().unwrap_or_else(|e| e.into_inner());
    match reg.console_to_pc.get(&(ptr as usize)) {
        Some(&pc) => pc as *mut c_void,
        None => ptr,
    }
}

/// Maps a slice of mixed console/PC list pointers to real PC list pointers.
///
/// # Safety
/// `lists` must be null or point to `count` readable pointers.
pub unsafe fn map_lists_to_pc(lists: *const *mut c_void, count: u32) -> Vec<*mut c_void> {
    if lists.is_null() || count == 0 {
        return Vec::new();
    }
    let slice = std::slice::from_raw_parts(lists, count as usize);
    let reg = registry().read().unwrap_or_else(|e| e.into_inner());
    let mut out = Vec::with_capacity(slice.len());
    for &list in slice {
        if list.is_null() {
            out.push(list);
        } else {
            match reg.console_to_pc.get(&(list as usize)) {
                Some(&pc) => out.push(pc as *mut c_void),
                None => out.push(list),
            }
        }
    }
    out
}

/// Whether `ptr` is a live console list wrapper managed by this module.
pub fn is_console_list(ptr: *mut c_void) -> bool {
    if ptr.is_null() {
        return false;
    }
    let reg = registry().read().unwrap_or_else(|e| e.into_inner());
    if !reg.console_to_pc.contains_key(&(ptr as usize)) {
        return false;
    }
    // The object cannot be freed while its registry entry is present.
    let functions = unsafe { (*(ptr as *const ConsoleList)).functions };
    functions == LIST_FUNCTIONS.0.as_ptr() || functions == NEWER_LIST_FUNCTIONS.0.as_ptr()
}

// ---------------------------------------------------------------------------
// IUnknown / ID3D12Object / ID3D12DeviceChild / ID3D12CommandList
// ---------------------------------------------------------------------------

unsafe extern "system" fn list_query(
    this: *mut ConsoleList,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    if trace_on() {
        let text = if iid.is_null() {
            "null".to_owned()
        } else {
            guid_text(unsafe { &*iid })
        };
        crate::logging::info(format_args!("stage=trace_cl op=query iid={text}"));
    }
    if out.is_null() {
        return E_POINTER;
    }
    *out = ptr::null_mut();
    if this.is_null() || iid.is_null() {
        return E_NOINTERFACE;
    }
    let iid = &*iid;
    let stored = state_of(this).map(|state| state.stored_iid);
    if is_known_list_iid(iid, stored) {
        (*this).refs.fetch_add(1, Ordering::Relaxed);
        *out = this.cast::<c_void>();
        S_OK
    } else {
        static QI_UNKNOWN: AtomicU32 = AtomicU32::new(0);
        if QI_UNKNOWN.fetch_add(1, Ordering::Relaxed) < 8 {
            crate::logging::warn(format_args!(
                "stage=console_list_qi_unknown iid={}",
                guid_text(iid)
            ));
        }
        E_NOINTERFACE
    }
}

unsafe extern "system" fn list_add_ref(this: *mut ConsoleList) -> u32 {
    if this.is_null() {
        return 0;
    }
    (*this).refs.fetch_add(1, Ordering::Relaxed) + 1
}

unsafe extern "system" fn list_release(this: *mut ConsoleList) -> u32 {
    if trace_on() {
        crate::logging::info(format_args!(
            "stage=trace_cl op=release this=0x{:x}",
            this as usize
        ));
    }
    let r = catch_ffi(2, 0, || unsafe {
        release_wrapper(this, release_pc_list, true)
    });
    if trace_on() {
        crate::logging::info(format_args!(
            "stage=trace_cl op=release_done this=0x{:x} refs={r}",
            this as usize
        ));
    }
    r
}

unsafe extern "system" fn list_get_private_data(
    this: *mut ConsoleList,
    id: *const GUID,
    size: *mut u32,
    data: *mut u8,
) -> HRESULT {
    if id.is_null() || size.is_null() {
        return E_INVALIDARG;
    }
    let Some(state) = state_of(this) else {
        return E_FAIL;
    };
    let key = guid_bytes(&*id);
    let private = state.private.lock().unwrap_or_else(|e| e.into_inner());
    let Some((_, value)) = private.iter().find(|(k, _)| *k == key) else {
        *size = 0;
        return NOT_FOUND;
    };
    let len = value.len() as u32;
    let room = *size;
    *size = len;
    if data.is_null() {
        return S_OK;
    }
    if room < len {
        return MORE_DATA;
    }
    std::ptr::copy_nonoverlapping(value.as_ptr(), data, value.len());
    S_OK
}

unsafe extern "system" fn list_set_private_data(
    this: *mut ConsoleList,
    id: *const GUID,
    size: u32,
    data: *const u8,
) -> HRESULT {
    if id.is_null() {
        return E_INVALIDARG;
    }
    let Some(state) = state_of(this) else {
        return E_FAIL;
    };
    let key = guid_bytes(&*id);
    let mut private = state.private.lock().unwrap_or_else(|e| e.into_inner());
    if data.is_null() {
        private.retain(|(k, _)| *k != key);
        return S_OK;
    }
    let value = std::slice::from_raw_parts(data, size as usize).to_vec();
    if let Some((_, existing)) = private.iter_mut().find(|(k, _)| *k == key) {
        *existing = value;
    } else {
        private.push((key, value));
    }
    S_OK
}

unsafe extern "system" fn list_set_private_data_interface(
    this: *mut ConsoleList,
    id: *const GUID,
    data: *const c_void,
) -> HRESULT {
    if id.is_null() {
        return E_INVALIDARG;
    }
    if data.is_null() {
        if let Some(state) = state_of(this) {
            let key = guid_bytes(&*id);
            let mut private = state.private.lock().unwrap_or_else(|e| e.into_inner());
            private.retain(|(k, _)| *k != key);
        }
    }
    S_OK
}

unsafe extern "system" fn list_set_name(_this: *mut ConsoleList, _name: *const u16) -> HRESULT {
    S_OK
}

unsafe extern "system" fn list_get_device(
    this: *mut ConsoleList,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    *out = ptr::null_mut();
    if iid.is_null() {
        return E_INVALIDARG;
    }
    let Some(state) = state_of(this) else {
        return E_NOINTERFACE;
    };
    let device = state.device;
    if device.is_null() {
        return E_NOINTERFACE;
    }
    pc_call!(
        device,
        0,
        unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
        iid,
        out
    )
    .unwrap_or(E_NOINTERFACE)
}

unsafe extern "system" fn list_get_type(this: *mut ConsoleList) -> u32 {
    state_of(this).map_or(0, |state| state.kind)
}

// ---------------------------------------------------------------------------
// Lifecycle: Close / Reset / ClearState / pipeline state
// ---------------------------------------------------------------------------

unsafe extern "system" fn list_close(this: *mut ConsoleList) -> HRESULT {
    let slot = 9;
    trace("op=close");
    if trace_on() {
        let pc = unsafe { pc_of(this) };
        crate::logging::info(format_args!(
            "stage=trace_cl op=close this=0x{:x} pc=0x{:x}",
            this as usize,
            pc as usize
        ));
    }
    catch_ffi(slot, E_FAIL, || unsafe {
        let pc = pc_of(this);
        if pc.is_null() {
            return S_OK;
        }
        crate::mh_bridge::flush_pending_if_any(pc);
        crate::mh_bridge::restore_host_state_if_active(pc, true, true);
        let hr = pc_call!(
            pc,
            9,
            unsafe extern "system" fn(*mut c_void) -> HRESULT
        )
        .unwrap_or(S_OK);
        if trace_on() {
            crate::logging::info(format_args!(
                "stage=trace_cl op=close_done this=0x{:x} hr=0x{:08x}",
                this as usize,
                hr as u32
            ));
        }
        crate::d3d12_host::check_device_removed("list_close", || {
            format!("pc=0x{:x} hr=0x{:08x}", pc as usize, hr as u32)
        });
        if hr >= 0 {
            crate::mh_bridge::on_cl_close(pc);
        }
        hr
    })
}

unsafe fn reset_core(
    this: *mut ConsoleList,
    allocator: *mut c_void,
    pipeline: *mut c_void,
) -> HRESULT {
    let pc = pc_of(this);
    if trace_on() {
        crate::logging::info(format_args!(
            "stage=trace_cl op=reset this=0x{:x} pc=0x{:x} allocator=0x{:x} pipeline=0x{:x}",
            this as usize,
            pc as usize,
            allocator as usize,
            pipeline as usize
        ));
    }
    if pc.is_null() {
        return E_FAIL;
    }
    let real_pipeline = if !pipeline.is_null() && atole_mh::is_emu_pso(pipeline) {
        ptr::null_mut()
    } else {
        pipeline
    };
    let hr = pc_call!(
        pc,
        10,
        unsafe extern "system" fn(*mut c_void, *mut c_void, *mut c_void) -> HRESULT,
        allocator,
        real_pipeline
    )
    .unwrap_or(E_FAIL);
    if hr >= 0 {
        if let Some(state) = state_of(this) {
            clear_shadow_mesh_state(state);
            clear_list_uploads(state);
        }
        let binding_pso = if !real_pipeline.is_null() {
            real_pipeline
        } else if !pipeline.is_null() && atole_mh::is_emu_pso(pipeline) {
            pipeline
        } else {
            ptr::null_mut()
        };
        crate::d3d12_host::forget_list_root_context(pc);
        if !binding_pso.is_null() {
            crate::d3d12_host::note_list_pso(pc, binding_pso);
        }
        crate::mh_bridge::on_cl_reset(pc, pipeline as usize);
    }
    if trace_on() {
        crate::logging::info(format_args!(
            "stage=trace_cl op=reset_done this=0x{:x} allocator=0x{:x} hr=0x{:08x} allocator_vtable=0x{:x}",
            this as usize,
            allocator as usize,
            hr as u32,
            if allocator.is_null() {
                0
            } else {
                // SAFETY: the allocator is a live COM object supplied by the caller.
                unsafe { *(allocator as *const usize) }
            }
        ));
    }
    hr
}

unsafe extern "system" fn list_reset(
    this: *mut ConsoleList,
    allocator: *mut c_void,
    pipeline: *mut c_void,
) -> HRESULT {
    catch_ffi(10, E_FAIL, || unsafe {
        reset_core(this, allocator, pipeline)
    })
}

unsafe extern "system" fn list_reset_x(
    this: *mut ConsoleList,
    allocator: *mut c_void,
    pipeline: *mut c_void,
    _flags: u32,
) -> HRESULT {
    catch_ffi(137, E_FAIL, || unsafe {
        reset_core(this, allocator, pipeline)
    })
}

unsafe extern "system" fn list_clear_state(this: *mut ConsoleList, pso: *mut c_void) {
    trace("op=clear_state");
    catch_ffi(11, (), || unsafe {
        if let Some(state) = state_of(this) {
            clear_shadow_mesh_state(state);
        }
        let pc = pc_of(this);
        if pc.is_null() {
            return;
        }
        crate::mh_bridge::flush_pending_if_any(pc);
        let real_pso = if !pso.is_null() && atole_mh::is_emu_pso(pso) {
            ptr::null_mut()
        } else {
            pso
        };
        let binding_pso = if !pso.is_null() && atole_mh::is_emu_pso(pso) {
            pso
        } else {
            real_pso
        };
        let _ = pc_call!(
            pc,
            11,
            unsafe extern "system" fn(*mut c_void, *mut c_void),
            real_pso
        );
        crate::d3d12_host::forget_list_root_context(pc);
        if !binding_pso.is_null() {
            crate::d3d12_host::note_list_pso(pc, binding_pso);
        }
        crate::mh_bridge::on_cl_clear_state(pc, pso as usize);
    });
}

unsafe extern "system" fn list_set_pipeline_state(this: *mut ConsoleList, pso: *mut c_void) {
    let slot = diagnostic_slot(this, 25);
    trace("op=set_pipeline_state");
    catch_ffi(slot, (), || unsafe {
        crate::api_stats::bump(&crate::api_stats::SET_PIPELINE_STATE);
        let pc = pc_of(this);
        if pc.is_null() {
            return;
        }
        let is_emu = !pso.is_null() && atole_mh::is_emu_pso(pso);
        if trace_on() {
            crate::logging::info(format_args!(
                "stage=trace_cl op=set_pipeline_state_detail pso=0x{:x} emu={} pc=0x{:x}",
                pso as usize, is_emu, pc as usize
            ));
        }
        if !is_emu {
            let (g_active, c_active) = crate::mh_bridge::cl_stage_flags(pc);
            if !pso.is_null()
                && (g_active || c_active)
                && atole_mh::track::tracked_pso(pc as usize) == pso as usize
            {
                // Same non-emulated PSO while emulation owns host state: no
                // need to restore/bind the host state just to re-set it.
                if trace_on() {
                    crate::logging::info(format_args!(
                        "stage=trace_cl op=set_pipeline_state_unchanged pso=0x{:x}",
                        pso as usize
                    ));
                }
                return;
            }
            crate::mh_bridge::flush_pending_if_any(pc);
            crate::mh_bridge::restore_host_state_if_active(pc, true, true);
        }
        atole_mh::track::on_cmd_set_pso(pc as usize, pso as usize);
        if crate::d3d12_host::trace_device_removal_enabled() {
            static PSO_LOG: AtomicU64 = AtomicU64::new(0);
            if PSO_LOG.fetch_add(1, Ordering::Relaxed) < 48 {
                let (trs, brs, hrs) = crate::d3d12_host::list_root_state(pc, true);
                crate::logging::warn(format_args!(
                    "stage=console_set_pso pso=0x{:x} emu={is_emu} title_rs_before=0x{trs:x} binding_host_root_before=0x{brs:x} host_rs_bound=0x{hrs:x}",
                    pso as usize
                ));
            }
        }
        if is_emu {
            // An emulated mesh PSO is not bound on the PC list, but its
            // translated stages still map the title root signature/root
            // parameters onto the synthesized host root signature carried by
            // the mesh PSO stream; activate that binding so root calls track
            // and bind in host-plan space. While emulation owns the stage the
            // host list may be in the middle of a deferred emulated batch, so
            // only tracked state is updated and host list writes are skipped.
            enable_root_call_detail();
            crate::d3d12_host::note_list_pso(pc, pso);
            if let Some((graphics, host_root)) = crate::d3d12_host::rebind_root_after_pso(pc) {
                let (g_active, c_active) = crate::mh_bridge::cl_stage_flags(pc);
                let active = if graphics { g_active } else { c_active };
                atole_mh::track::retarget_root_signature(pc as usize, graphics, host_root);
                if !active {
                    let slot = if graphics { 30 } else { 29 };
                    let _ = pc_call!(
                        pc,
                        slot,
                        unsafe extern "system" fn(*mut c_void, *mut c_void),
                        host_root as *mut c_void
                    );
                    crate::d3d12_host::note_host_root_signature(pc, graphics, host_root);
                }
                // SAFETY: mirrors the internal pseudo-root descriptors for the
                // host root signature (host list only when not emulating).
                bind_internal_root_params(pc, graphics, !active);
            }
            if root_detail_trace() {
                let (trs, brs, hrs) = crate::d3d12_host::list_root_state(pc, true);
                let (ga, ca) = crate::mh_bridge::cl_stage_flags(pc);
                crate::logging::warn(format_args!(
                    "stage=trace_root op=set_pso_emu pso=0x{:x} title_rs=0x{trs:x} binding_root=0x{brs:x} host_bound=0x{hrs:x} tracked_rs=0x{:x} stage_flags=({ga},{ca})",
                    pso as usize,
                    atole_mh::track::tracked_root_signature(pc as usize, true),
                ));
            }
            return;
        }
        let _ = pc_call!(
            pc,
            25,
            unsafe extern "system" fn(*mut c_void, *mut c_void),
            pso
        );
        crate::d3d12_host::note_list_pso(pc, pso);
        if let Some((graphics, host_root)) = crate::d3d12_host::rebind_root_after_pso(pc) {
            atole_mh::track::retarget_root_signature(pc as usize, graphics, host_root);
            let slot = if graphics { 30 } else { 29 };
            let _ = pc_call!(
                pc,
                slot,
                unsafe extern "system" fn(*mut c_void, *mut c_void),
                host_root as *mut c_void
            );
            crate::d3d12_host::note_host_root_signature(pc, graphics, host_root);
            // SAFETY: binds the internal pseudo-root descriptors for the
            // native binding captured above on this live command list.
            bind_internal_root_params(pc, graphics, true);
        }
        if root_detail_trace() {
            let (trs, brs, hrs) = crate::d3d12_host::list_root_state(pc, true);
            crate::logging::warn(format_args!(
                "stage=trace_root op=set_pso pso=0x{:x} title_rs=0x{trs:x} binding_root=0x{brs:x} host_bound=0x{hrs:x} tracked_rs=0x{:x}",
                pso as usize,
                atole_mh::track::tracked_root_signature(pc as usize, true),
            ));
        }
    });
}

// ---------------------------------------------------------------------------
// Draw / Dispatch
// ---------------------------------------------------------------------------

unsafe extern "system" fn list_draw_instanced(
    this: *mut ConsoleList,
    vertex_count: u32,
    instance_count: u32,
    start_vertex: u32,
    start_instance: u32,
) {
    if trace_on() {
        crate::logging::info(format_args!(
            "stage=trace_cl op=draw_instanced vc={vertex_count} ic={instance_count} sv={start_vertex} si={start_instance} pc=0x{:x}",
            pc_of(this) as usize
        ));
    }
    catch_ffi(12, (), || unsafe {
        let pc = pc_of(this);
        if pc.is_null() {
            return;
        }
        record_draw_summary(&DRAW_INSTANCED_CALLS);
        crate::mh_bridge::flush_pending_if_any(pc);
        crate::mh_bridge::flush_emu_state_if_active(pc);
        let _ = pc_call!(
            pc,
            12,
            unsafe extern "system" fn(*mut c_void, u32, u32, u32, u32),
            vertex_count,
            instance_count,
            start_vertex,
            start_instance
        );
    });
}

unsafe extern "system" fn list_draw_indexed_instanced(
    this: *mut ConsoleList,
    index_count: u32,
    instance_count: u32,
    start_index: u32,
    base_vertex: i32,
    start_instance: u32,
) {
    if trace_on() {
        crate::logging::info(format_args!(
            "stage=trace_cl op=draw_indexed ic={index_count} inst={instance_count} first={start_index} base={base_vertex} start_inst={start_instance} pc=0x{:x}",
            pc_of(this) as usize
        ));
    }
    catch_ffi(13, (), || unsafe {
        let pc = pc_of(this);
        if pc.is_null() {
            return;
        }
        record_draw_summary(&DRAW_INDEXED_CALLS);
        crate::mh_bridge::flush_pending_if_any(pc);
        crate::mh_bridge::flush_emu_state_if_active(pc);
        let _ = pc_call!(
            pc,
            13,
            unsafe extern "system" fn(*mut c_void, u32, u32, u32, i32, u32),
            index_count,
            instance_count,
            start_index,
            base_vertex,
            start_instance
        );
    });
}

unsafe extern "system" fn list_dispatch(this: *mut ConsoleList, x: u32, y: u32, z: u32) {
    if trace_on() {
        crate::logging::info(format_args!(
            "stage=trace_cl op=dispatch x={x} y={y} z={z} pc=0x{:x}",
            pc_of(this) as usize
        ));
    }
    catch_ffi(14, (), || unsafe {
        crate::api_stats::bump(&crate::api_stats::DISPATCHES);
        let pc = pc_of(this);
        if pc.is_null() {
            return;
        }
        crate::mh_bridge::flush_pending_if_any(pc);
        crate::mh_bridge::flush_emu_state_if_active(pc);
        let _ = pc_call!(
            pc,
            14,
            unsafe extern "system" fn(*mut c_void, u32, u32, u32),
            x,
            y,
            z
        );
    });
}

const USE_THREAD_DIMENSIONS: u32 = 1 << 5;

unsafe extern "system" fn list_dispatch_x(
    this: *mut ConsoleList,
    x: u32,
    y: u32,
    z: u32,
    flags: u32,
) {
    let slot = diagnostic_slot(this, 78);
    if trace_on() {
        crate::logging::info(format_args!(
            "stage=trace_cl op=dispatch_x x={x} y={y} z={z} flags={flags} pc=0x{:x}",
            pc_of(this) as usize
        ));
    }
    catch_ffi(slot, (), || unsafe {
        crate::api_stats::bump(&crate::api_stats::DISPATCHES);
        let pc = pc_of(this);
        if pc.is_null() {
            return;
        }
        if flags & USE_THREAD_DIMENSIONS != 0 {
            if log_slot_once(slot) {
                crate::logging::warn(format_args!(
                    "stage=console_list_method slot={slot} status=stub_thread_dimensions_once once=true"
                ));
            }
            return;
        }
        crate::mh_bridge::flush_pending_if_any(pc);
        crate::mh_bridge::flush_emu_state_if_active(pc);
        let _ = pc_call!(
            pc,
            14,
            unsafe extern "system" fn(*mut c_void, u32, u32, u32),
            x,
            y,
            z
        );
    });
}

unsafe fn dispatch_mesh_core(this: *mut ConsoleList, x: u32, y: u32, z: u32) {
    if trace_on() {
        crate::logging::info(format_args!("stage=trace_cl op=dispatch_mesh x={x} y={y} z={z}"));
    }
    let pc = pc_of(this);
    if pc.is_null() {
        return;
    }
    let calls = DISPATCH_MESH_CALLS.fetch_add(1, Ordering::Relaxed) + 1;
    TOTAL_DRAW_CALLS.fetch_add(1, Ordering::Relaxed);
    if matches!(calls, 1 | 10 | 100) || calls.is_multiple_of(1024) {
        crate::logging::info(format_args!(
            "stage=dispatch_mesh_calls calls={calls} skipped_shadow={} x={x} y={y} z={z}",
            SHADOW_MESH_SKIPS.load(Ordering::Relaxed)
        ));
    }
    if shadow_mesh_should_skip(this) {
        SHADOW_MESH_SKIPS.fetch_add(1, Ordering::Relaxed);
        if trace_on() {
            crate::logging::info(format_args!(
                "stage=trace_cl op=dispatch_mesh_skipped_shadow x={x} y={y} z={z}"
            ));
        }
        return;
    }
    let _ = crate::mh_bridge::handle_dispatch_mesh(pc, x, y, z);
}

unsafe extern "system" fn list_dispatch_mesh(
    this: *mut ConsoleList,
    x: u32,
    y: u32,
    z: u32,
) {
    let slot = diagnostic_slot(this, 127);
    catch_ffi(slot, (), || unsafe {
        dispatch_mesh_core(this, x, y, z);
    });
}

unsafe extern "system" fn list_dispatch_mesh_x(
    this: *mut ConsoleList,
    x: u32,
    _flags: u64,
    indirect: u64,
    _payload: u64,
) {
    let slot = diagnostic_slot(this, 98);
    catch_ffi(slot, (), || unsafe {
        if indirect != 0 {
            if log_slot_once(slot) {
                crate::logging::warn(format_args!(
                    "stage=console_list_method slot={slot} status=stub_indirect_mesh_dispatch_once once=true"
                ));
            }
            return;
        }
        dispatch_mesh_core(this, x, 1, 1);
    });
}

unsafe extern "system" fn list_execute_indirect(
    this: *mut ConsoleList,
    signature: *mut c_void,
    max_count: u32,
    args: *mut c_void,
    args_offset: u64,
    count: *mut c_void,
    count_offset: u64,
) {
    if trace_on() {
        crate::logging::info(format_args!(
            "stage=trace_cl op=execute_indirect sig=0x{:x} max={max_count} args=0x{:x}",
            signature as usize,
            args as usize
        ));
    }
    let slot = diagnostic_slot(this, 59);
    catch_ffi(slot, (), || unsafe {
        let pc = pc_of(this);
        if pc.is_null() {
            return;
        }
        record_draw_summary(&EXECUTE_INDIRECT_CALLS);
        crate::mh_bridge::flush_pending_if_any(pc);
        if signature.is_null() {
            if log_slot_once(slot) {
                crate::logging::warn(format_args!(
                    "stage=console_list_method slot={slot} status=null_command_signature_once once=true"
                ));
            }
            return;
        }
        if atole_mh::is_mesh_command_signature(signature) && shadow_mesh_should_skip(this) {
            SHADOW_MESH_SKIPS.fetch_add(1, Ordering::Relaxed);
            if trace_on() {
                crate::logging::info(format_args!(
                    "stage=trace_cl op=execute_indirect_skipped_shadow max={max_count}"
                ));
            }
            return;
        }
        let outcome = crate::mh_bridge::handle_execute_indirect(
            pc,
            signature,
            max_count,
            args,
            args_offset,
            count,
            count_offset,
        );
        match outcome {
            ExecuteIndirectOutcome::Emulated => {
                let n = MESH_INDIRECT_EMULATED.fetch_add(1, Ordering::Relaxed) + 1;
                if n <= 10 || n.is_multiple_of(1024) {
                    crate::logging::info(format_args!(
                        "stage=mesh_indirect_emulated count={n} max={max_count}"
                    ));
                }
            }
            ExecuteIndirectOutcome::Failed => {
                let n = MESH_INDIRECT_FAILED.fetch_add(1, Ordering::Relaxed) + 1;
                if n <= 10 || n.is_multiple_of(1024) {
                    crate::logging::warn(format_args!(
                        "stage=mesh_indirect_failed count={n} max={max_count}"
                    ));
                }
            }
            ExecuteIndirectOutcome::NotMesh => {}
        }
        if execute_indirect_forwards_native(outcome) {
            crate::mh_bridge::flush_emu_state_if_active(pc);
            let _ = pc_call!(
                pc,
                59,
                unsafe extern "system" fn(
                    *mut c_void,
                    *mut c_void,
                    u32,
                    *mut c_void,
                    u64,
                    *mut c_void,
                    u64,
                ),
                signature,
                max_count,
                args,
                args_offset,
                count,
                count_offset
            );
        }
    });
}

// ---------------------------------------------------------------------------
// Copies / Resolve
// ---------------------------------------------------------------------------

unsafe extern "system" fn list_copy_buffer_region(
    this: *mut ConsoleList,
    dst: *mut c_void,
    dst_offset: u64,
    src: *mut c_void,
    src_offset: u64,
    len: u64,
) {
    if trace_on() {
        crate::logging::info(format_args!(
            "stage=trace_cl op=copy_buffer dst=0x{:x} dst_off={dst_offset} src=0x{:x} src_off={src_offset} len={len} pc=0x{:x}",
            dst as usize,
            src as usize,
            pc_of(this) as usize
        ));
    }
    catch_ffi(15, (), || unsafe {
        let pc = pc_of(this);
        if pc.is_null() {
            return;
        }
        crate::mh_bridge::flush_pending_if_any(pc);
        atole_mh::notify_resource_mutated(dst as usize);
        let _ = pc_call!(
            pc,
            15,
            unsafe extern "system" fn(*mut c_void, *mut c_void, u64, *mut c_void, u64, u64),
            dst,
            dst_offset,
            src,
            src_offset,
            len
        );
    });
}

/// Extracts `D3D12_TEXTURE_COPY_LOCATION::pResource` from a copy-location
/// pointer, returning 0 (global invalidation) when it cannot be read.
fn copy_location_resource(location: *const c_void) -> usize {
    if location.is_null()
        || !crate::d3d12_host::readable_range(location as u64, size_of::<usize>())
    {
        return 0;
    }
    // SAFETY: readable_range validated the leading pointer word; console and
    // PC `D3D12_TEXTURE_COPY_LOCATION` both begin with `pResource`.
    unsafe { (location as *const *mut c_void).read_unaligned() as usize }
}

unsafe extern "system" fn list_copy_texture_region(
    this: *mut ConsoleList,
    dst: *const c_void,
    x: u32,
    y: u32,
    z: u32,
    src: *const c_void,
    source_box: *const c_void,
) {
    if trace_on() {
        crate::logging::info(format_args!(
            "stage=trace_cl op=copy_texture_region dst_loc=0x{:x} src_loc=0x{:x} x={x} y={y} z={z} pc=0x{:x}",
            dst as usize,
            src as usize,
            pc_of(this) as usize
        ));
    }
    catch_ffi(16, (), || unsafe {
        let pc = pc_of(this);
        if pc.is_null() {
            return;
        }
        crate::mh_bridge::flush_pending_if_any(pc);
        atole_mh::notify_resource_mutated(copy_location_resource(dst));
        let _ = pc_call!(
            pc,
            16,
            unsafe extern "system" fn(
                *mut c_void,
                *const c_void,
                u32,
                u32,
                u32,
                *const c_void,
                *const c_void,
            ),
            dst,
            x,
            y,
            z,
            src,
            source_box
        );
    });
}

#[allow(clippy::too_many_arguments)]
unsafe extern "system" fn list_copy_texture_region_x(
    this: *mut ConsoleList,
    dst: *const c_void,
    x: u32,
    y: u32,
    z: u32,
    src: *const c_void,
    source_box: *const c_void,
    _flags: u32,
) {
    catch_ffi(83, (), || unsafe {
        crate::api_stats::bump(&crate::api_stats::COPY_TEXTURE_REGION);
        let pc = pc_of(this);
        if pc.is_null() {
            return;
        }
        crate::mh_bridge::flush_pending_if_any(pc);
        atole_mh::notify_resource_mutated(copy_location_resource(dst));
        let _ = pc_call!(
            pc,
            16,
            unsafe extern "system" fn(
                *mut c_void,
                *const c_void,
                u32,
                u32,
                u32,
                *const c_void,
                *const c_void,
            ),
            dst,
            x,
            y,
            z,
            src,
            source_box
        );
    });
}

unsafe extern "system" fn list_copy_resource(
    this: *mut ConsoleList,
    dst: *mut c_void,
    src: *mut c_void,
) {
    if trace_on() {
        crate::logging::info(format_args!(
            "stage=trace_cl op=copy_resource dst=0x{:x} src=0x{:x} pc=0x{:x}",
            dst as usize,
            src as usize,
            pc_of(this) as usize
        ));
    }
    catch_ffi(17, (), || unsafe {
        let pc = pc_of(this);
        if pc.is_null() {
            return;
        }
        crate::mh_bridge::flush_pending_if_any(pc);
        atole_mh::notify_resource_mutated(dst as usize);
        let _ = pc_call!(
            pc,
            17,
            unsafe extern "system" fn(*mut c_void, *mut c_void, *mut c_void),
            dst,
            src
        );
    });
}

unsafe extern "system" fn list_copy_resource_x(
    this: *mut ConsoleList,
    dst: *mut c_void,
    src: *mut c_void,
    _flags: u32,
) {
    catch_ffi(84, (), || unsafe {
        crate::api_stats::bump(&crate::api_stats::COPY_RESOURCE);
        let pc = pc_of(this);
        if pc.is_null() {
            return;
        }
        crate::mh_bridge::flush_pending_if_any(pc);
        atole_mh::notify_resource_mutated(dst as usize);
        let _ = pc_call!(
            pc,
            17,
            unsafe extern "system" fn(*mut c_void, *mut c_void, *mut c_void),
            dst,
            src
        );
    });
}

unsafe extern "system" fn list_copy_memory(
    this: *mut ConsoleList,
    dst: u64,
    src: u64,
    len: u64,
    _flags: u32,
) {
    let slot = diagnostic_slot(this, 60);
    catch_ffi(slot, (), || unsafe {
        let _ = pc_of(this);
        crate::api_stats::bump(&crate::api_stats::COPY_MEMORY);
        static CALLS: AtomicU64 = AtomicU64::new(0);
        let n = CALLS.fetch_add(1, Ordering::Relaxed) + 1;
        if n <= 16 || n.is_multiple_of(1024) {
            crate::logging::info(format_args!(
                "stage=console_copy_memory count={n} dst=0x{dst:x} src=0x{src:x} len={len} flags={_flags}"
            ));
        }
        copy_title_memory(dst, src, len);
    });
}

/// Copies `len` bytes between title-memory ranges (`CopyMemoryX`), mirroring
/// the non-owned title-memory path of `refs/vodka` `larp-gpu/src/list.rs`
/// `copy_memory`. Ranges are committed on demand so lazy XMem reservations
/// are touched through the same path the title uses.
unsafe fn copy_title_memory(dst: u64, src: u64, len: u64) {
    if dst == 0 || src == 0 || len == 0 {
        return;
    }
    let Ok(len) = usize::try_from(len) else {
        return;
    };
    if len > 256 * 1024 * 1024 {
        return;
    }
    if !crate::memory::ensure_committed_writable(dst as usize, len)
        || !crate::memory::ensure_committed_writable(src as usize, len)
    {
        static SKIPPED: AtomicU64 = AtomicU64::new(0);
        if SKIPPED.fetch_add(1, Ordering::Relaxed) < 8 {
            crate::logging::warn(format_args!(
                "stage=console_copy_memory_skipped dst=0x{dst:x} src=0x{src:x} len={len}"
            ));
        }
        return;
    }
    // SAFETY: both ranges were committed readable/writable above.
    unsafe { std::ptr::copy(src as *const u8, dst as *mut u8, len) };
    static COPIED: AtomicU64 = AtomicU64::new(0);
    let count = COPIED.fetch_add(1, Ordering::Relaxed) + 1;
    if count <= 8 || count.is_multiple_of(1024) {
        crate::logging::info(format_args!(
            "stage=console_copy_memory_done count={count} dst=0x{dst:x} src=0x{src:x} len={len}"
        ));
    }
}

unsafe extern "system" fn list_resolve_subresource(
    this: *mut ConsoleList,
    dst: *mut c_void,
    dst_subresource: u32,
    src: *mut c_void,
    src_subresource: u32,
    format: u32,
) {
    if trace_on() {
        crate::logging::info(format_args!(
            "stage=trace_cl op=resolve_subresource dst=0x{:x} src=0x{:x} fmt={format} pc=0x{:x}",
            dst as usize,
            src as usize,
            pc_of(this) as usize
        ));
    }
    catch_ffi(19, (), || unsafe {
        let pc = pc_of(this);
        if pc.is_null() {
            return;
        }
        crate::mh_bridge::flush_pending_if_any(pc);
        let format = crate::d3d12_host::pc_format(format);
        atole_mh::notify_resource_mutated(dst as usize);
        let _ = pc_call!(
            pc,
            19,
            unsafe extern "system" fn(*mut c_void, *mut c_void, u32, *mut c_void, u32, u32),
            dst,
            dst_subresource,
            src,
            src_subresource,
            format
        );
    });
}

// ---------------------------------------------------------------------------
// Input assembler / render state
// ---------------------------------------------------------------------------

/// Maps a console input-assembler primitive topology to the PC
/// `D3D_PRIMITIVE_TOPOLOGY` value (`refs/vodka` `draw.rs` `apply_topology`):
/// rectangles (17), line loops (18), quads (19), quad strips (20) and
/// triangle fans (6) are drawn as native triangle lists on the host. Standard
/// PC list/strip and patch topologies pass through unchanged.
fn map_console_ia_primitive_topology(topology: u32) -> u32 {
    match topology {
        6 | 17 | 18 | 19 | 20 => 4,
        other => other,
    }
}

unsafe extern "system" fn list_ia_set_primitive_topology(
    this: *mut ConsoleList,
    topology: u32,
) {
    catch_ffi(20, (), || unsafe {
        let pc = pc_of(this);
        if pc.is_null() {
            return;
        }
        crate::mh_bridge::flush_pending_if_any(pc);
        crate::mh_bridge::restore_host_state_if_active(pc, true, false);
        let host_topology = map_console_ia_primitive_topology(topology);
        atole_mh::track::on_cmd_topology(pc as usize, host_topology);
        let _ = pc_call!(
            pc,
            20,
            unsafe extern "system" fn(*mut c_void, u32),
            host_topology
        );
    });
}

unsafe extern "system" fn list_rs_set_viewports(
    this: *mut ConsoleList,
    count: u32,
    viewports: *const c_void,
) {
    catch_ffi(21, (), || unsafe {
        let pc = pc_of(this);
        if pc.is_null() {
            return;
        }
        crate::mh_bridge::flush_pending_if_any(pc);
        let first_viewport = if count > 0 && !viewports.is_null() {
            // SAFETY: the title passes `count` readable console viewports;
            // each viewport is six f32 values (x, y, w, h, min_z, max_z).
            let raw = *(viewports as *const [f32; 6]);
            Some([raw[0], raw[1], raw[2], raw[3]])
        } else {
            None
        };
        if let Some(state) = state_of(this) {
            let mut guard = state
                .shadow_mesh
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard.first_viewport = first_viewport;
        }
        if trace_on() {
            static LOGGED: std::sync::atomic::AtomicU32 =
                std::sync::atomic::AtomicU32::new(0);
            if LOGGED.fetch_add(1, Ordering::Relaxed) < 16 && count > 0 && !viewports.is_null() {
                // SAFETY: the title passes `count` readable console viewports.
                let first = (viewports as *const [f32; 6]).read();
                crate::logging::info(format_args!(
                    "stage=trace_cl op=set_viewports count={count} first=[{}] pc=0x{:x}",
                    first
                        .iter()
                        .map(|v| format!("{v}"))
                        .collect::<Vec<_>>()
                        .join(","),
                    pc as usize
                ));
            }
        }
        let _ = pc_call!(
            pc,
            21,
            unsafe extern "system" fn(*mut c_void, u32, *const c_void),
            count,
            viewports
        );
    });
}

unsafe extern "system" fn list_rs_set_scissor_rects(
    this: *mut ConsoleList,
    count: u32,
    rects: *const c_void,
) {
    catch_ffi(22, (), || unsafe {
        let pc = pc_of(this);
        if pc.is_null() {
            return;
        }
        crate::mh_bridge::flush_pending_if_any(pc);
        if trace_on() {
            static LOGGED: std::sync::atomic::AtomicU32 =
                std::sync::atomic::AtomicU32::new(0);
            if LOGGED.fetch_add(1, Ordering::Relaxed) < 16 && count > 0 && !rects.is_null() {
                // SAFETY: the title passes `count` readable console scissor rects.
                let first = (rects as *const [i32; 4]).read();
                crate::logging::info(format_args!(
                    "stage=trace_cl op=set_scissor count={count} first=[{}, {}, {}, {}] pc=0x{:x}",
                    first[0], first[1], first[2], first[3], pc as usize
                ));
            }
        }
        let _ = pc_call!(
            pc,
            22,
            unsafe extern "system" fn(*mut c_void, u32, *const c_void),
            count,
            rects
        );
    });
}

unsafe extern "system" fn list_om_set_blend_factor(
    this: *mut ConsoleList,
    factor: *const f32,
) {
    catch_ffi(23, (), || unsafe {
        let pc = pc_of(this);
        if pc.is_null() {
            return;
        }
        crate::mh_bridge::flush_pending_if_any(pc);
        let _ = pc_call!(
            pc,
            23,
            unsafe extern "system" fn(*mut c_void, *const f32),
            factor
        );
    });
}

unsafe extern "system" fn list_om_set_stencil_ref(
    this: *mut ConsoleList,
    stencil_ref: u32,
) {
    catch_ffi(24, (), || unsafe {
        let pc = pc_of(this);
        if pc.is_null() {
            return;
        }
        crate::mh_bridge::flush_pending_if_any(pc);
        let _ = pc_call!(
            pc,
            24,
            unsafe extern "system" fn(*mut c_void, u32),
            stencil_ref
        );
    });
}

unsafe extern "system" fn list_set_depth_bounds(
    this: *mut ConsoleList,
    min: f32,
    max: f32,
) {
    let slot = diagnostic_slot(this, 68);
    catch_ffi(slot, (), || unsafe {
        let pc = pc_of(this);
        if pc.is_null() {
            return;
        }
        crate::mh_bridge::flush_pending_if_any(pc);
        let _ = pc_call!(
            pc,
            62,
            unsafe extern "system" fn(*mut c_void, f32, f32),
            min,
            max
        );
    });
}

static INDEX_SHADOW_RANGE_LOGGED: AtomicBool = AtomicBool::new(false);
static VERTEX_SHADOW_RANGE_LOGGED: AtomicBool = AtomicBool::new(false);
static INDEX_SHADOW_TRACE_LOGGED: AtomicU32 = AtomicU32::new(0);
static VERTEX_SHADOW_TRACE_LOGGED: AtomicU32 = AtomicU32::new(0);
static ROOT_SHADOW_TRACE_LOGGED: [AtomicU32; 2] = [const { AtomicU32::new(0) }; 2];

fn buffer_view_within_backing(remaining: Option<u64>, location: u64, len: u64) -> bool {
    if location.checked_add(len).is_none() {
        return false;
    }
    match remaining {
        Some(rem) => len <= rem,
        // Raw XMem/CPU-GPU shared buffers have no placed-resource backing
        // entry; `shadow_title_buffer_va` validates process readability via
        // VirtualQuery and enforces the bounded per-entry / cache caps.
        None => true,
    }
}

/// Shadows a title VA backing a vertex/index buffer view when the whole view
/// range fits inside the registered title backing (or is a raw XMem-backed
/// buffer whose readability and size caps `shadow_title_buffer_va` validates).
/// Returns `None` so the caller keeps the existing translation path (and
/// warning) on failure.
// SAFETY: `location` is a title GPU virtual address provided by the title.
unsafe fn shadow_buffer_view_va(location: u64, size_in_bytes: u32, kind: &str) -> Option<u64> {
    if location == 0 || size_in_bytes == 0 {
        return None;
    }
    let len = u64::from(size_in_bytes);
    let fits = buffer_view_within_backing(
        crate::mh_bridge::title_va_backing_remaining(location),
        location,
        len,
    );
    if !fits {
        let logged = if kind == "index" {
            &INDEX_SHADOW_RANGE_LOGGED
        } else {
            &VERTEX_SHADOW_RANGE_LOGGED
        };
        if !logged.swap(true, Ordering::Relaxed) {
            crate::logging::warn(format_args!(
                "stage=console_{kind}_buffer_shadow_out_of_range location=0x{location:x} len={len}"
            ));
        }
        return None;
    }
    // SAFETY: `shadow_title_buffer_va` validates process readability
    // (`readable_range`) and bounded shadow caps before copying into an owned
    // upload buffer.
    unsafe { crate::d3d12_host::shadow_title_buffer_va(location, len, kind) }
}

unsafe extern "system" fn list_ia_set_index_buffer(
    this: *mut ConsoleList,
    view: *const D3D12IndexBufferView,
) {
    catch_ffi(47, (), || unsafe {
        let pc = pc_of(this);
        if pc.is_null() {
            return;
        }
        crate::mh_bridge::flush_pending_if_any(pc);
        crate::mh_bridge::restore_host_state_if_active(pc, true, false);
        let value = view.as_ref().copied();
        let translated = value.map(|mut v| {
            if v.buffer_location != 0 {
                let title_location = v.buffer_location;
                // SAFETY: `title_location` is the title GPU VA for this index
                // buffer view and `v.size_in_bytes` is the view byte length.
                let shadowed = shadow_buffer_view_va(title_location, v.size_in_bytes, "index");
                if let Some(shadow_va) = shadowed {
                    if trace_on()
                        && INDEX_SHADOW_TRACE_LOGGED.fetch_add(1, Ordering::Relaxed) < 16
                    {
                        crate::logging::info(format_args!(
                            "stage=trace_cl op=ib_shadow title_va=0x{title_location:x} len={} shadow_va=0x{shadow_va:x}",
                            v.size_in_bytes
                        ));
                    }
                    v.buffer_location = shadow_va;
                } else {
                    match crate::mh_bridge::translate_title_va(title_location) {
                        Some(va) => v.buffer_location = va,
                        None => {
                            if log_slot_once(152) {
                                crate::logging::warn(format_args!(
                                    "stage=console_index_buffer_unmapped location=0x{title_location:x}"
                                ));
                            }
                            v.buffer_location = 0;
                        }
                    }
                }
            }
            v
        });
        // Track the translated host-space view: emulation and host-state
        // restoration both execute against the PC command list.
        atole_mh::track::on_cmd_index_buffer(pc as usize, translated);
        let _ = pc_call!(
            pc,
            43,
            unsafe extern "system" fn(*mut c_void, *const D3D12IndexBufferView),
            translated
                .as_ref()
                .map_or(ptr::null(), |v| v as *const D3D12IndexBufferView)
        );
    });
}

unsafe extern "system" fn list_ia_set_vertex_buffers(
    this: *mut ConsoleList,
    start_slot: u32,
    count: u32,
    views: *const D3D12VertexBufferView,
) {
    catch_ffi(48, (), || unsafe {
        let pc = pc_of(this);
        if pc.is_null() {
            return;
        }
        crate::mh_bridge::flush_pending_if_any(pc);
        crate::mh_bridge::restore_host_state_if_active(pc, true, false);
        let mut translated: Vec<D3D12VertexBufferView> = Vec::new();
        if !views.is_null() && count > 0 {
            let slice = std::slice::from_raw_parts(views, count as usize);
            translated.reserve(slice.len());
            for (index, mut view) in slice.iter().copied().enumerate() {
                if view.buffer_location != 0 {
                    let title_location = view.buffer_location;
                    // SAFETY: `title_location` is the title GPU VA for this
                    // vertex buffer view and `view.size_in_bytes` is its length.
                    let shadowed =
                        shadow_buffer_view_va(title_location, view.size_in_bytes, "vertex");
                    if let Some(shadow_va) = shadowed {
                        if trace_on()
                            && VERTEX_SHADOW_TRACE_LOGGED.fetch_add(1, Ordering::Relaxed) < 16
                        {
                            let slot = start_slot.wrapping_add(index as u32);
                            crate::logging::info(format_args!(
                                "stage=trace_cl op=vb_shadow slot={slot} title_va=0x{title_location:x} len={} shadow_va=0x{shadow_va:x}",
                                view.size_in_bytes
                            ));
                        }
                        view.buffer_location = shadow_va;
                    } else {
                        match crate::mh_bridge::translate_title_va(title_location) {
                            Some(va) => view.buffer_location = va,
                            None => {
                                if log_slot_once(153) {
                                    crate::logging::warn(format_args!(
                                        "stage=console_vertex_buffer_unmapped location=0x{title_location:x}"
                                    ));
                                }
                                view.buffer_location = 0;
                            }
                        }
                    }
                }
                translated.push(view);
            }
        }
        // Track the translated host-space views for emulation/restoration.
        atole_mh::track::on_cmd_vertex_buffers(pc as usize, start_slot, &translated);
        let _ = pc_call!(
            pc,
            44,
            unsafe extern "system" fn(*mut c_void, u32, u32, *const D3D12VertexBufferView),
            start_slot,
            translated.len() as u32,
            if translated.is_empty() {
                ptr::null()
            } else {
                translated.as_ptr()
            }
        );
    });
}

unsafe extern "system" fn list_om_set_render_targets(
    this: *mut ConsoleList,
    count: u32,
    handles: *const u64,
    one_range: i32,
    depth: *const u64,
) {
    if trace_on() {
        crate::logging::info(format_args!(
            "stage=trace_cl op=set_targets count={count} one_range={one_range} handles=0x{:x} depth=0x{:x}",
            handles as usize,
            depth as usize
        ));
    }
    catch_ffi(50, (), || unsafe {
        let pc = pc_of(this);
        if pc.is_null() {
            return;
        }
        crate::mh_bridge::flush_pending_if_any(pc);
        // Console `one_range != 0`: `handles` points to the FIRST handle only;
        // the remaining targets follow at the RTV descriptor increment.
        let mut expanded = [D3D12CpuDescriptorHandle { ptr: 0 }; 8];
        let mut translated_handles: Vec<D3D12CpuDescriptorHandle> = Vec::new();
        let mut translated_depth: u64 = 0;
        let has_depth = !depth.is_null();
        if has_depth {
            // SAFETY: `depth` is checked non-null and points at a console handle.
            translated_depth =
                crate::console_heap::translate_cpu_handle(*depth);
        }
        let depth_only_size = if count == 0 && has_depth && translated_depth != 0 {
            crate::d3d12_host::dsv_dimensions(translated_depth)
        } else {
            None
        };
        if let Some(state) = state_of(this) {
            let mut guard = state
                .shadow_mesh
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard.depth_only_size = depth_only_size;
        }
        let mut pc_count = count;
        let pc_handles: *const D3D12CpuDescriptorHandle = if one_range != 0
            && !handles.is_null()
            && count > 0
        {
            let first = crate::console_heap::translate_cpu_handle(*handles);
            if trace_on() {
                // SAFETY: `handles` was checked non-null and count > 0 above.
                let raw_handles = *handles;
                crate::logging::info(format_args!(
                    "stage=trace_cl op=set_targets_range count={count} raw=0x{raw_handles:x} pc=0x{first:x} valid={} depth_pc=0x{translated_depth:x}",
                    crate::console_heap::is_valid_pc_cpu_handle(first)
                ));
            }
            pc_count = count.min(expanded.len() as u32);
            let step = {
                let device = state_of(this).map_or(ptr::null_mut(), |s| s.device);
                if device.is_null() {
                    0u64
                } else {
                    pc_call!(
                        device,
                        15,
                        unsafe extern "system" fn(*mut c_void, u32) -> u32,
                        2u32
                    )
                    .unwrap_or(0) as u64
                }
            };
            let step = if step == 0 { 32 } else { step };
            for (i, slot) in expanded.iter_mut().take(pc_count as usize).enumerate() {
                slot.ptr = (first + i as u64 * step) as usize;
            }
            expanded.as_ptr()
        } else if !handles.is_null() && count > 0 {
            // SAFETY: caller passes `count` console CPU descriptor handles.
            let slice = std::slice::from_raw_parts(handles, count as usize);
            translated_handles.reserve(slice.len());
            for &handle in slice {
                translated_handles.push(D3D12CpuDescriptorHandle {
                    ptr: crate::console_heap::translate_cpu_handle(handle) as usize,
                });
            }
            if trace_on() {
                let raw: Vec<String> = slice.iter().map(|h| format!("0x{h:x}")).collect();
                let pcv: Vec<String> = translated_handles
                    .iter()
                    .map(|h| format!("0x{:x}", h.ptr))
                    .collect();
                let valid: Vec<&str> = translated_handles
                    .iter()
                    .map(|h| {
                        if crate::console_heap::is_valid_pc_cpu_handle(h.ptr as u64) {
                            "1"
                        } else {
                            "0"
                        }
                    })
                    .collect();
                crate::logging::info(format_args!(
                    "stage=trace_cl op=set_targets_detail count={count} raw=[{}] pc=[{}] valid=[{}] depth_pc=0x{translated_depth:x} depth_valid={}",
                    raw.join(","),
                    pcv.join(","),
                    valid.join(","),
                    crate::console_heap::is_valid_pc_cpu_handle(translated_depth)
                ));
            }
            translated_handles.as_ptr()
        } else {
            handles.cast::<D3D12CpuDescriptorHandle>()
        };
        let _ = pc_call!(
            pc,
            46,
            unsafe extern "system" fn(
                *mut c_void,
                u32,
                *const D3D12CpuDescriptorHandle,
                i32,
                *const D3D12CpuDescriptorHandle,
            ),
            pc_count,
            pc_handles,
            0,
            if has_depth {
                &translated_depth as *const u64 as *const D3D12CpuDescriptorHandle
            } else {
                depth.cast::<D3D12CpuDescriptorHandle>()
            }
        );
    });
}

unsafe extern "system" fn list_clear_depth_stencil_view(
    this: *mut ConsoleList,
    handle: u64,
    flags: u32,
    depth: f32,
    stencil: u8,
    count: u32,
    rects: *const D3D12Rect,
) {
    catch_ffi(51, (), || unsafe {
        let pc = pc_of(this);
        if pc.is_null() {
            return;
        }
        crate::mh_bridge::flush_pending_if_any(pc);
        let dsv = D3D12CpuDescriptorHandle {
            ptr: crate::console_heap::translate_cpu_handle(handle) as usize,
        };
        if trace_on() {
            static LOGGED: std::sync::atomic::AtomicU32 =
                std::sync::atomic::AtomicU32::new(0);
            if LOGGED.fetch_add(1, Ordering::Relaxed) < 16 {
                crate::logging::info(format_args!(
                    "stage=trace_cl op=clear_dsv handle=0x{handle:x} pc_handle=0x{:x} flags=0x{flags:x} depth={depth} stencil={stencil} count={count} pc=0x{:x}",
                    dsv.ptr,
                    pc as usize
                ));
            }
        }
        let _ = pc_call!(
            pc,
            PC_CL_CLEAR_DEPTH_STENCIL_VIEW,
            unsafe extern "system" fn(*mut c_void, D3D12CpuDescriptorHandle, u32, f32, u8, u32, *const D3D12Rect),
            dsv,
            flags,
            depth,
            stencil,
            count,
            rects
        );
    });
}

unsafe extern "system" fn list_clear_render_target_view(
    this: *mut ConsoleList,
    handle: u64,
    color: *const f32,
    count: u32,
    rects: *const D3D12Rect,
) {
    catch_ffi(52, (), || unsafe {
        let pc = pc_of(this);
        if pc.is_null() {
            return;
        }
        crate::mh_bridge::flush_pending_if_any(pc);
        let rtv = D3D12CpuDescriptorHandle {
            ptr: crate::console_heap::translate_cpu_handle(handle) as usize,
        };
        if trace_on() {
            let clear_color = if color.is_null() {
                None
            } else {
                // SAFETY: non-null clear value points at the four color floats
                // passed by the title for a render-target clear.
                Some(*(color as *const [f32; 4]))
            };
            crate::logging::info(format_args!(
                "stage=trace_cl op=clear_rtv handle=0x{handle:x} pc_handle=0x{:x} valid={} pc=0x{:x} color={clear_color:?}",
                rtv.ptr,
                crate::console_heap::is_valid_pc_cpu_handle(rtv.ptr as u64),
                pc as usize
            ));
        }
        let _ = pc_call!(
            pc,
            PC_CL_CLEAR_RENDER_TARGET_VIEW,
            unsafe extern "system" fn(*mut c_void, D3D12CpuDescriptorHandle, *const f32, u32, *const D3D12Rect),
            rtv,
            color,
            count,
            rects
        );
    });
}

// ---------------------------------------------------------------------------
// Descriptor heaps / root signatures / root parameters
// ---------------------------------------------------------------------------

unsafe extern "system" fn list_set_descriptor_heaps(
    this: *mut ConsoleList,
    count: u32,
    heaps: *const *mut c_void,
) {
    trace("op=set_heaps");
    catch_ffi(32, (), || unsafe {
        let pc = pc_of(this);
        if pc.is_null() {
            return;
        }
        crate::mh_bridge::flush_pending_if_any(pc);
        crate::mh_bridge::restore_host_state_if_active(pc, true, true);
        let mapped: Vec<*mut c_void> = if heaps.is_null() || count == 0 {
            Vec::new()
        } else {
            // SAFETY: caller passes `count` heap pointers.
            let slice = std::slice::from_raw_parts(heaps, count as usize);
            slice
                .iter()
                .map(|&heap| crate::console_heap::resolve_pc_heap(heap))
                .collect()
        };
        let heaps_ptr = if mapped.is_empty() {
            heaps
        } else {
            mapped.as_ptr()
        };
        let _ = pc_call!(
            pc,
            28,
            unsafe extern "system" fn(*mut c_void, u32, *const *mut c_void),
            count,
            heaps_ptr
        );
        if trace_on() {
            let resolved: Vec<String> = mapped
                .iter()
                .map(|p| format!("0x{:x}", *p as usize))
                .collect();
            crate::logging::info(format_args!(
                "stage=trace_cl op=set_heaps_detail count={count} resolved=[{}]",
                resolved.join(",")
            ));
        }
    });
}

// SAFETY: invoked on the live PC command list `pc` after root bindings are
// captured from the active native PSO; calls root-parameter vtable slots with
// validated handles while mirroring the bindings into `atole-mh` tracking.
// The host command list is only written when `bind_host` is true.
unsafe fn bind_internal_root_params(pc: *mut c_void, graphics: bool, bind_host: bool) {
    use crate::d3d12_host::InternalRootBinding;
    let bindings = crate::d3d12_host::internal_root_bindings(pc, graphics);
    for (param, binding) in bindings {
        if trace_on() {
            crate::logging::info(format_args!(
                "stage=trace_cl op=internal_root graphics={graphics} param={param} binding={binding:?}"
            ));
        }
        match binding {
            InternalRootBinding::Table(gpu) => unsafe {
                crate::d3d12_host::plan_set_root_descriptor_table(
                    pc, graphics, bind_host, param, gpu,
                );
            },
            InternalRootBinding::RootSrv(address) => unsafe {
                crate::d3d12_host::plan_set_root_srv(pc, graphics, bind_host, param, address);
            },
            InternalRootBinding::RootUav(address) => unsafe {
                crate::d3d12_host::plan_set_root_uav(pc, graphics, bind_host, param, address);
            },
            InternalRootBinding::RootCbv(address) => unsafe {
                crate::d3d12_host::plan_set_root_cbv(pc, graphics, bind_host, param, address);
            },
        }
    }
}

unsafe fn set_root_signature_core(
    this: *mut ConsoleList,
    rs: *mut c_void,
    graphics: bool,
) {
    if trace_on() {
        crate::logging::info(format_args!(
            "stage=trace_cl op=set_root_signature graphics={graphics} rs=0x{:x}",
            rs as usize
        ));
    }
    let pc = pc_of(this);
    if pc.is_null() {
        return;
    }
    crate::mh_bridge::flush_pending_if_any(pc);
    let (g_active, c_active) = crate::mh_bridge::cl_stage_flags(pc);
    let active = if graphics { g_active } else { c_active };
    // Resolve the host-plan root signature for the active PSO binding before
    // comparing/tracking so `atole-mh` sees the synthesized host root
    // signature (what the translated stages and mesh PSO streams use).
    let mapped_rs = crate::d3d12_host::note_list_root_signature(pc, graphics, rs as usize);
    let host_rs = if rs.is_null() {
        0
    } else {
        mapped_rs.unwrap_or(rs as usize)
    };
    if crate::d3d12_host::trace_device_removal_enabled() {
        static RS_LOG: AtomicU64 = AtomicU64::new(0);
        if RS_LOG.fetch_add(1, Ordering::Relaxed) < 48 {
            let (trs, brs, hrs) = crate::d3d12_host::list_root_state(pc, graphics);
            crate::logging::warn(format_args!(
                "stage=console_set_rs graphics={graphics} title_rs=0x{:x} host_rs=0x{host_rs:x} active={active} ctx_title=0x{trs:x} binding_root=0x{brs:x} host_bound=0x{hrs:x}",
                rs as usize
            ));
        }
    }
    if root_detail_trace() {
        let (trs, brs, hrs) = crate::d3d12_host::list_root_state(pc, graphics);
        crate::logging::warn(format_args!(
            "stage=trace_root op=set_rs graphics={graphics} title_rs=0x{:x} host_rs=0x{host_rs:x} active={active} ctx_title=0x{trs:x} binding_root=0x{brs:x} host_bound=0x{hrs:x}",
            rs as usize
        ));
    }
    if active {
        if atole_mh::track::root_signature_unchanged_while_active(
            pc as usize,
            graphics,
            host_rs,
        ) {
            // Re-setting the same root signature while emulation owns this
            // stage is a no-op: keep the emulated bindings cached so the host
            // root signature is not bounced (host_gfx_rs/emu_gfx_rs ping-pong)
            // and a later host restore still replays the tracked state.
            if trace_on() {
                crate::logging::info(format_args!(
                    "stage=trace_cl op=set_root_signature_unchanged graphics={graphics} rs=0x{:x}",
                    rs as usize
                ));
            }
            return;
        }
        if graphics {
            crate::mh_bridge::prepare_new_graphics_root_signature(pc);
        } else {
            crate::mh_bridge::prepare_new_compute_root_signature(pc);
        }
    }
    atole_mh::track::on_cmd_set_root_signature(pc as usize, graphics, host_rs);
    if trace_on() {
        crate::logging::info(format_args!(
            "stage=trace_cl op=set_root_signature_host graphics={graphics} title=0x{:x} host=0x{host_rs:x} pc=0x{:x}",
            rs as usize,
            pc as usize
        ));
    }
    let slot = if graphics { 30 } else { 29 };
    let _ = pc_call!(
        pc,
        slot,
        unsafe extern "system" fn(*mut c_void, *mut c_void),
        host_rs as *mut c_void
    );
    crate::d3d12_host::note_host_root_signature(pc, graphics, host_rs);
    // SAFETY: binds the internal pseudo-root descriptors for the host root
    // signature just set on this live command list.
    bind_internal_root_params(pc, graphics, true);
    // Initialize host user-data root constants (zeroed) so no native shader
    // reads an uninitialized parameter before the title sets its own values.
    crate::d3d12_host::init_host_user_data(pc, graphics);
}

unsafe extern "system" fn list_set_compute_root_signature(
    this: *mut ConsoleList,
    rs: *mut c_void,
) {
    catch_ffi(33, (), || unsafe {
        set_root_signature_core(this, rs, false);
    });
}

unsafe extern "system" fn list_set_graphics_root_signature(
    this: *mut ConsoleList,
    rs: *mut c_void,
) {
    catch_ffi(34, (), || unsafe {
        set_root_signature_core(this, rs, true);
    });
}

unsafe fn set_root_table_core(
    this: *mut ConsoleList,
    slot_index: u32,
    handle: u64,
    graphics: bool,
) {
    let pc = pc_of(this);
    if pc.is_null() {
        return;
    }
    let host_handle = if handle == 0 {
        0
    } else if let Some(translated) = crate::console_heap::translate_gpu_handle(handle) {
        translated.host_gpu
    } else {
        if log_slot_once(if graphics { 159 } else { 158 }) {
            crate::logging::warn(format_args!(
                "stage=console_root_table_handle_untranslated graphics={graphics} slot={slot_index} handle=0x{handle:x}"
            ));
        }
        handle
    };
    let (g_active, c_active) = crate::mh_bridge::cl_stage_flags(pc);
    let active = if graphics { g_active } else { c_active };
    let bind_host = !active;
    let has_binding = crate::d3d12_host::has_native_binding(pc, graphics);
    if bind_host {
        crate::mh_bridge::flush_pending_if_any(pc);
        crate::mh_bridge::restore_host_state_if_active(pc, graphics, !graphics);
    }
    let (title_rs, binding_root, host_rs_bound) = crate::d3d12_host::list_root_state(pc, graphics);
    let tracked_rs = atole_mh::track::tracked_root_signature(pc as usize, graphics);
    if root_detail_trace() {
        crate::logging::warn(format_args!(
            "stage=trace_root op=table graphics={graphics} slot={slot_index} handle=0x{handle:x} host_handle=0x{host_handle:x} active={active} has_binding={has_binding} bind_host={bind_host} title_rs=0x{title_rs:x} binding_root=0x{binding_root:x} host_bound=0x{host_rs_bound:x} tracked=0x{tracked_rs:x}"
        ));
    }
    if bind_host {
        let expected = if has_binding { binding_root } else { title_rs };
        if expected != 0 && host_rs_bound != expected && tracked_rs != expected {
            static RS_MISMATCH: AtomicU64 = AtomicU64::new(0);
            if RS_MISMATCH.fetch_add(1, Ordering::Relaxed) < 16 {
                crate::logging::warn(format_args!(
                    "stage=console_root_table_rs_mismatch graphics={graphics} slot={slot_index} handle=0x{handle:x} host_handle=0x{host_handle:x} has_binding={has_binding} title_rs=0x{title_rs:x} binding_host_root=0x{binding_root:x} host_rs_bound=0x{host_rs_bound:x} tracked_rs=0x{tracked_rs:x} pc=0x{:x}",
                    pc as usize
                ));
            }
        }
    }
    if crate::d3d12_host::trace_device_removal_enabled() {
        static TBL_LOG: AtomicU64 = AtomicU64::new(0);
        if TBL_LOG.fetch_add(1, Ordering::Relaxed) < 32 {
            crate::logging::warn(format_args!(
                "stage=console_root_table_call graphics={graphics} slot={slot_index} handle=0x{handle:x} host_handle=0x{host_handle:x} active={active} has_binding={has_binding} bind_host={bind_host} title_rs=0x{title_rs:x} binding_host_root=0x{binding_root:x} host_rs_bound=0x{host_rs_bound:x} tracked_rs=0x{tracked_rs:x}"
            ));
        }
    }
    if has_binding {
        // SAFETY: `pc` is the live PC command list and `handle` is the title's
        // descriptor handle; the native root table translation validates the
        // heap/handles and mirrors the plan-space bindings into `atole-mh`.
        let _ = crate::d3d12_host::bind_native_root_table(
            pc, graphics, bind_host, slot_index, handle,
        );
        crate::d3d12_host::check_device_removed("set_root_table_native", || {
            format!(
                "graphics={graphics} slot={slot_index} handle=0x{handle:x} host_handle=0x{host_handle:x} bind_host={bind_host} title_rs=0x{title_rs:x} binding_host_root=0x{binding_root:x} host_rs_bound=0x{host_rs_bound:x} tracked_rs=0x{tracked_rs:x} pc=0x{:x}",
                pc as usize
            )
        });
        return;
    }
    // Track the host-space handle so emulation restores/uses a valid PC GPU
    // descriptor handle even when the title passed a console handle. For
    // untranslated PSOs the title and host-plan parameter indices are equal.
    // SAFETY: live command list, valid parameter and translated GPU handle.
    unsafe {
        crate::d3d12_host::plan_set_root_descriptor_table(
            pc,
            graphics,
            bind_host,
            slot_index,
            host_handle,
        );
    }
    crate::d3d12_host::check_device_removed("set_root_table_identity", || {
        format!(
            "graphics={graphics} slot={slot_index} handle=0x{handle:x} host_handle=0x{host_handle:x} bind_host={bind_host} title_rs=0x{title_rs:x} binding_host_root=0x{binding_root:x} host_rs_bound=0x{host_rs_bound:x} tracked_rs=0x{tracked_rs:x} pc=0x{:x}",
            pc as usize
        )
    });
}

unsafe extern "system" fn list_set_compute_root_descriptor_table(
    this: *mut ConsoleList,
    slot_index: u32,
    handle: u64,
) {
    catch_ffi(35, (), || unsafe {
        set_root_table_core(this, slot_index, handle, false);
    });
}

unsafe extern "system" fn list_set_graphics_root_descriptor_table(
    this: *mut ConsoleList,
    slot_index: u32,
    handle: u64,
) {
    catch_ffi(36, (), || unsafe {
        set_root_table_core(this, slot_index, handle, true);
    });
}

unsafe fn set_root_const1_core(
    this: *mut ConsoleList,
    slot_index: u32,
    value: u32,
    offset: u32,
    graphics: bool,
) {
    let pc = pc_of(this);
    if pc.is_null() {
        return;
    }
    let (g_active, c_active) = crate::mh_bridge::cl_stage_flags(pc);
    let active = if graphics { g_active } else { c_active };
    let bind_host = !active;
    if root_detail_trace() {
        crate::logging::warn(format_args!(
            "stage=trace_root op=const1 graphics={graphics} slot={slot_index} value=0x{value:x} offset={offset} active={active} bind_host={bind_host}"
        ));
    }
    match crate::d3d12_host::host_root_constant_targets(pc, graphics, slot_index, offset, 1) {
        crate::d3d12_host::RootConstantLookup::Host(targets) => {
            if trace_on() {
                crate::logging::info(format_args!(
                    "stage=trace_cl op=root_const1 graphics={graphics} title_slot={slot_index} value=0x{value:x} offset={offset} targets={targets:?}"
                ));
            }
            if bind_host {
                crate::mh_bridge::flush_pending_if_any(pc);
                crate::mh_bridge::restore_host_state_if_active(pc, graphics, !graphics);
            }
            for host_dword in targets.first().into_iter().flatten() {
                // SAFETY: live command list, host user-data parameter 0 and a
                // valid host dword index from the active PSO binding.
                unsafe {
                    crate::d3d12_host::plan_set_root_32bit_constant(
                        pc, graphics, bind_host, 0u32, value, *host_dword,
                    );
                }
            }
        }
        crate::d3d12_host::RootConstantLookup::Unused => {
            if trace_on() {
                crate::logging::info(format_args!(
                    "stage=trace_cl op=root_const1_unused graphics={graphics} title_slot={slot_index} value=0x{value:x} offset={offset}"
                ));
            }
        }
        crate::d3d12_host::RootConstantLookup::Unknown => {
            if trace_on() {
                crate::logging::info(format_args!(
                    "stage=trace_cl op=root_const1_unknown graphics={graphics} title_slot={slot_index} value=0x{value:x} offset={offset}"
                ));
            }
            if bind_host {
                crate::mh_bridge::flush_pending_if_any(pc);
                crate::mh_bridge::restore_host_state_if_active(pc, graphics, !graphics);
            }
            // SAFETY: live command list and caller root parameter/offset.
            unsafe {
                crate::d3d12_host::plan_set_root_32bit_constant(
                    pc,
                    graphics,
                    bind_host,
                    slot_index,
                    value,
                    offset,
                );
            }
        }
    }
}

unsafe extern "system" fn list_set_compute_root_32bit_constant(
    this: *mut ConsoleList,
    slot_index: u32,
    value: u32,
    offset: u32,
) {
    catch_ffi(37, (), || unsafe {
        set_root_const1_core(this, slot_index, value, offset, false);
    });
}

unsafe extern "system" fn list_set_graphics_root_32bit_constant(
    this: *mut ConsoleList,
    slot_index: u32,
    value: u32,
    offset: u32,
) {
    catch_ffi(38, (), || unsafe {
        set_root_const1_core(this, slot_index, value, offset, true);
    });
}

unsafe fn set_root_consts_core(
    this: *mut ConsoleList,
    slot_index: u32,
    count: u32,
    values: *const u32,
    offset: u32,
    graphics: bool,
) {
    let pc = pc_of(this);
    if pc.is_null() {
        return;
    }
    let (g_active, c_active) = crate::mh_bridge::cl_stage_flags(pc);
    let active = if graphics { g_active } else { c_active };
    let bind_host = !active;
    if root_detail_trace() {
        let first = if values.is_null() || count == 0 {
            0
        } else {
            unsafe { *values }
        };
        crate::logging::warn(format_args!(
            "stage=trace_root op=consts graphics={graphics} slot={slot_index} count={count} offset={offset} first=0x{first:x} active={active} bind_host={bind_host}"
        ));
    }
    let slice: &[u32] = if values.is_null() || count == 0 {
        &[]
    } else {
        // SAFETY: caller passes `count` readable dwords at `values`.
        std::slice::from_raw_parts(values, count as usize)
    };
    match crate::d3d12_host::host_root_constant_targets(pc, graphics, slot_index, offset, count) {
        crate::d3d12_host::RootConstantLookup::Unused => {
            if trace_on() {
                crate::logging::info(format_args!(
                    "stage=trace_cl op=root_consts_unused graphics={graphics} title_slot={slot_index} count={count} offset={offset}"
                ));
            }
        }
        crate::d3d12_host::RootConstantLookup::Unknown => {
            if trace_on() {
                crate::logging::info(format_args!(
                    "stage=trace_cl op=root_consts_unknown graphics={graphics} title_slot={slot_index} count={count} offset={offset}"
                ));
            }
            if bind_host {
                crate::mh_bridge::flush_pending_if_any(pc);
                crate::mh_bridge::restore_host_state_if_active(pc, graphics, !graphics);
            }
            // SAFETY: live command list, caller root parameter/dwords offset,
            // and the validated `slice`.
            unsafe {
                crate::d3d12_host::plan_set_root_32bit_constants(
                    pc, graphics, bind_host, slot_index, slice, offset,
                );
            }
        }
        crate::d3d12_host::RootConstantLookup::Host(targets) => {
            if trace_on() {
                let vals: Vec<String> =
                    slice.iter().map(|v| format!("0x{v:x}")).collect();
                crate::logging::info(format_args!(
                    "stage=trace_cl op=root_consts graphics={graphics} title_slot={slot_index} count={count} offset={offset} values=[{}] targets={targets:?}",
                    vals.join(",")
                ));
            }
            if slice.is_empty() {
                return;
            }
            if bind_host {
                crate::mh_bridge::flush_pending_if_any(pc);
                crate::mh_bridge::restore_host_state_if_active(pc, graphics, !graphics);
            }
            for (index, host_dwords) in targets.iter().enumerate() {
                let Some(&value) = slice.get(index) else {
                    break;
                };
                for &host_dword in host_dwords {
                    // SAFETY: live command list, host user-data parameter 0
                    // and a valid host dword index from the PSO binding.
                    unsafe {
                        crate::d3d12_host::plan_set_root_32bit_constant(
                            pc, graphics, bind_host, 0u32, value, host_dword,
                        );
                    }
                }
            }
        }
    }
}

unsafe extern "system" fn list_set_compute_root_32bit_constants(
    this: *mut ConsoleList,
    slot_index: u32,
    count: u32,
    values: *const u32,
    offset: u32,
) {
    catch_ffi(39, (), || unsafe {
        set_root_consts_core(this, slot_index, count, values, offset, false);
    });
}

unsafe extern "system" fn list_set_graphics_root_32bit_constants(
    this: *mut ConsoleList,
    slot_index: u32,
    count: u32,
    values: *const u32,
    offset: u32,
) {
    catch_ffi(40, (), || unsafe {
        set_root_consts_core(this, slot_index, count, values, offset, true);
    });
}

unsafe fn set_root_va_core(
    this: *mut ConsoleList,
    slot_index: u32,
    address: u64,
    graphics: bool,
    va_kind: u32,
) {
    let pc = pc_of(this);
    if pc.is_null() {
        return;
    }
    let (g_active, c_active) = crate::mh_bridge::cl_stage_flags(pc);
    let active = if graphics { g_active } else { c_active };
    let bind_host = !active;
    // Resolve the host root parameter first so unused slots never trigger a
    // title root shadow copy or a host root descriptor write.
    let (host_param, is_host_binding) = match crate::d3d12_host::host_root_param(
        pc,
        graphics,
        va_kind.min(2) as u8,
        slot_index,
    ) {
        crate::d3d12_host::RootParamLookup::Host(host_param) => (host_param, true),
        crate::d3d12_host::RootParamLookup::Unused => {
            if trace_on() {
                crate::logging::info(format_args!(
                    "stage=trace_cl op=root_va_unused graphics={graphics} kind={va_kind} title_slot={slot_index} title_va=0x{address:x}"
                ));
            }
            return;
        }
        crate::d3d12_host::RootParamLookup::Unknown => (slot_index, false),
    };
    // Translate the title GPU virtual address to the host PC buffer VA through
    // the backing registered by CreateResourceAtAddress (or shadow). Emulation
    // and host-state restoration both operate on host-space VAs, so the tracked
    // value is the translated one even while a stage is emulation-owned.
    let shadowed = if address != 0 && va_kind <= 1 {
        // SAFETY: `address` is a title VA; `shadow_root_va` derives the range
        // from its registered title backing and validates process readability
        // before copying into an owned upload buffer.
        unsafe { crate::d3d12_host::shadow_root_va(address, va_kind) }
    } else {
        None
    };
    let host_address_opt = if address == 0 {
        Some(0)
    } else if let Some(shadow_va) = shadowed {
        if trace_on() {
            let count =
                ROOT_SHADOW_TRACE_LOGGED[va_kind as usize].fetch_add(1, Ordering::Relaxed);
            if count < 16 {
                let len = crate::d3d12_host::title_va_shadow_span(address, va_kind).unwrap_or(0);
                crate::logging::info(format_args!(
                    "stage=trace_cl op=root_va_shadow kind={va_kind} title_va=0x{address:x} shadow_va=0x{shadow_va:x} len={len}"
                ));
            }
        }
        Some(shadow_va)
    } else {
        crate::mh_bridge::translate_title_va(address)
    };
    let unmapped = host_address_opt.is_none();
    let host_address = match host_address_opt {
        Some(host_va) => host_va,
        None => {
            if address != 0 {
                let n = ROOT_VA_UNMAPPED_COUNTS[va_kind.min(2) as usize]
                    .fetch_add(1, Ordering::Relaxed)
                    + 1;
                if n <= 8 || n.is_multiple_of(1024) {
                    crate::logging::warn(format_args!(
                        "stage=console_root_va_unmapped va_kind={va_kind} graphics={graphics} address=0x{address:x} count={n} active={active}"
                    ));
                }
            }
            // A PC root descriptor bound to VA 0 makes shader reads fault on
            // the GPU (hang/removal); substitute a valid zeroed host buffer so
            // unmapped title buffers read as zeros instead.
            crate::d3d12_host::fallback_root_va(va_kind).unwrap_or(0)
        }
    };
    let root_uav_table = va_kind == 2 && slot_index < 64 && is_host_binding;
    if root_detail_trace() {
        crate::logging::warn(format_args!(
            "stage=trace_root op=root_va graphics={graphics} kind={va_kind} title_slot={slot_index} host_param={host_param} title_va=0x{address:x} host_va=0x{host_address:x} unmapped={unmapped} host_binding={is_host_binding} active={active} bind_host={bind_host}"
        ));
    }
    if trace_on() {
        crate::logging::info(format_args!(
            "stage=trace_cl op=root_va graphics={graphics} kind={va_kind} title_slot={slot_index} host_param={host_param} title_va=0x{address:x} host_va=0x{host_address:x} host_binding={is_host_binding} unmapped={unmapped}"
        ));
    }
    if bind_host {
        crate::mh_bridge::flush_pending_if_any(pc);
        crate::mh_bridge::restore_host_state_if_active(pc, graphics, !graphics);
    }
    if root_uav_table {
        // Root UAVs below slot 64 are one-view descriptor tables in the
        // synthesized host root signature; bind a valid null table rather than
        // calling Set*RootUnorderedAccessView on a table parameter.
        let _ = crate::d3d12_host::bind_null_root_uav_table(pc, graphics, bind_host, host_param);
        return;
    }
    match va_kind {
        0 => unsafe {
            crate::d3d12_host::plan_set_root_cbv(pc, graphics, bind_host, host_param, host_address);
        },
        1 => unsafe {
            crate::d3d12_host::plan_set_root_srv(pc, graphics, bind_host, host_param, host_address);
        },
        _ => unsafe {
            crate::d3d12_host::plan_set_root_uav(pc, graphics, bind_host, host_param, host_address);
        },
    }
}

unsafe extern "system" fn list_set_compute_root_cbv(
    this: *mut ConsoleList,
    slot_index: u32,
    address: u64,
) {
    catch_ffi(41, (), || unsafe {
        set_root_va_core(this, slot_index, address, false, 0);
    });
}

unsafe extern "system" fn list_set_graphics_root_cbv(
    this: *mut ConsoleList,
    slot_index: u32,
    address: u64,
) {
    catch_ffi(42, (), || unsafe {
        set_root_va_core(this, slot_index, address, true, 0);
    });
}

unsafe extern "system" fn list_set_compute_root_srv(
    this: *mut ConsoleList,
    slot_index: u32,
    address: u64,
) {
    catch_ffi(43, (), || unsafe {
        set_root_va_core(this, slot_index, address, false, 1);
    });
}

unsafe extern "system" fn list_set_graphics_root_srv(
    this: *mut ConsoleList,
    slot_index: u32,
    address: u64,
) {
    catch_ffi(44, (), || unsafe {
        set_root_va_core(this, slot_index, address, true, 1);
    });
}

unsafe extern "system" fn list_set_compute_root_uav(
    this: *mut ConsoleList,
    slot_index: u32,
    address: u64,
) {
    catch_ffi(45, (), || unsafe {
        set_root_va_core(this, slot_index, address, false, 2);
    });
}

unsafe extern "system" fn list_set_graphics_root_uav(
    this: *mut ConsoleList,
    slot_index: u32,
    address: u64,
) {
    catch_ffi(46, (), || unsafe {
        set_root_va_core(this, slot_index, address, true, 2);
    });
}

// ---------------------------------------------------------------------------
// Barriers
// ---------------------------------------------------------------------------

unsafe extern "system" fn list_resource_barrier(
    this: *mut ConsoleList,
    count: u32,
    barriers: *const D3D12ResourceBarrier,
) -> u32 {
    if trace_on() {
        crate::logging::info(format_args!(
            "stage=trace_cl op=barrier count={count} barriers=0x{:x}",
            barriers as usize
        ));
    }
    catch_ffi(26, (), || unsafe {
        let pc = pc_of(this);
        if pc.is_null() {
            return;
        }
        crate::mh_bridge::flush_pending_if_any(pc);
        if count > 0 && !barriers.is_null() {
            let slice = std::slice::from_raw_parts(barriers, count as usize);
            const MUTABLE_STATES: u32 =
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS | D3D12_RESOURCE_STATE_COPY_DEST;
            for barrier in slice {
                match barrier.typ {
                    D3D12_RESOURCE_BARRIER_TYPE_UAV => {
                        let resource = barrier.data.uav.p_resource;
                        atole_mh::notify_resource_mutated(resource as usize);
                    }
                    D3D12_RESOURCE_BARRIER_TYPE_TRANSITION => {
                        let transition = &barrier.data.transition;
                        if transition.state_before & MUTABLE_STATES != 0 {
                            atole_mh::notify_resource_mutated(
                                transition.p_resource as usize,
                            );
                        }
                    }
                    _ => {}
                }
            }
        }
        let _ = pc_call!(
            pc,
            26,
            unsafe extern "system" fn(*mut c_void, u32, *const D3D12ResourceBarrier),
            count,
            barriers
        );
    });
    0
}

const BARRIER_ACCESS_WRITE_MASK: u32 = D3D12_BARRIER_ACCESS_RENDER_TARGET
    | D3D12_BARRIER_ACCESS_UNORDERED_ACCESS
    | D3D12_BARRIER_ACCESS_DEPTH_STENCIL_WRITE
    | D3D12_BARRIER_ACCESS_STREAM_OUTPUT
    | D3D12_BARRIER_ACCESS_COPY_DEST
    | D3D12_BARRIER_ACCESS_RESOLVE_DEST
    | D3D12_BARRIER_ACCESS_RAYTRACING_ACCELERATION_STRUCTURE_WRITE
    | D3D12_BARRIER_ACCESS_VIDEO_DECODE_WRITE
    | D3D12_BARRIER_ACCESS_VIDEO_PROCESS_WRITE
    | D3D12_BARRIER_ACCESS_VIDEO_ENCODE_WRITE;

unsafe fn scan_barrier_groups(groups: *const D3D12BarrierGroup, count: u32) {
    if groups.is_null() || count == 0 {
        return;
    }
    let groups = std::slice::from_raw_parts(groups, count as usize);
    let mut log = trace_on() && {
        static LOGGED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        LOGGED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 6
    };
    if log {
        crate::logging::info(format_args!(
            "stage=trace_cl op=barrier_groups count={count}"
        ));
    }
    for group in groups {
        match group.typ {
            D3D12_BARRIER_TYPE_GLOBAL => {
                if group.num_barriers == 0 {
                    continue;
                }
                let ptr = group.barriers.p_global_barriers;
                if ptr.is_null() {
                    continue;
                }
                let bars = std::slice::from_raw_parts(ptr, group.num_barriers as usize);
                if bars
                    .iter()
                    .any(|bar| (bar.access_after & BARRIER_ACCESS_WRITE_MASK) != 0)
                {
                    atole_mh::notify_resource_mutated(0);
                }
                if log {
                    log = false;
                    for bar in bars.iter().take(4) {
                        crate::logging::info(format_args!(
                            "stage=trace_cl op=barrier_global sync={:#x}->{:#x} access={:#x}->{:#x}",
                            bar.sync_before,
                            bar.sync_after,
                            bar.access_before,
                            bar.access_after
                        ));
                    }
                }
            }
            D3D12_BARRIER_TYPE_TEXTURE => {
                if group.num_barriers == 0 {
                    continue;
                }
                let ptr = group.barriers.p_texture_barriers;
                if ptr.is_null() {
                    continue;
                }
                let bars = std::slice::from_raw_parts(ptr, group.num_barriers as usize);
                for bar in bars {
                    if !bar.p_resource.is_null()
                        && (bar.access_after & BARRIER_ACCESS_WRITE_MASK) != 0
                    {
                        atole_mh::notify_resource_mutated(bar.p_resource as usize);
                    }
                    if log {
                        log = false;
                        crate::logging::info(format_args!(
                            "stage=trace_cl op=barrier_texture res=0x{:x} layout={}->{} sync={:#x}->{:#x} access={:#x}->{:#x} sub=({},{},{},{},{},{})",
                            bar.p_resource as usize,
                            bar.layout_before,
                            bar.layout_after,
                            bar.sync_before,
                            bar.sync_after,
                            bar.access_before,
                            bar.access_after,
                            bar.subresources.index_or_first_mip_level,
                            bar.subresources.num_mip_levels,
                            bar.subresources.first_array_slice,
                            bar.subresources.num_array_slices,
                            bar.subresources.first_plane,
                            bar.subresources.num_planes
                        ));
                    }
                }
            }
            D3D12_BARRIER_TYPE_BUFFER => {
                if group.num_barriers == 0 {
                    continue;
                }
                let ptr = group.barriers.p_buffer_barriers;
                if ptr.is_null() {
                    continue;
                }
                let bars = std::slice::from_raw_parts(ptr, group.num_barriers as usize);
                for bar in bars {
                    if !bar.p_resource.is_null() {
                        atole_mh::notify_resource_mutated(bar.p_resource as usize);
                    }
                    if log {
                        log = false;
                        crate::logging::info(format_args!(
                            "stage=trace_cl op=barrier_buffer res=0x{:x} sync={:#x}->{:#x} access={:#x}->{:#x} offset={} size={}",
                            bar.p_resource as usize,
                            bar.sync_before,
                            bar.sync_after,
                            bar.access_before,
                            bar.access_after,
                            bar.offset,
                            bar.size
                        ));
                    }
                }
            }
            _ => {}
        }
    }
}

/// Maps an enhanced-barrier layout to the legacy resource state the host
/// device understands. `D3D12_BARRIER_LAYOUT_UNDEFINED` and queue-agnostic
/// common layouts map to COMMON; unknown layouts return `None`.
fn legacy_state_from_layout(layout: u32) -> Option<u32> {
    match layout {
        0 | 18 | 24 | 30 | 31 | 0xffff_ffff => Some(0), // COMMON / PRESENT
        1 | 19 | 25 => Some(0xac3),                    // GENERIC_READ
        2 => Some(0x4),                                // RENDER_TARGET
        3 | 20 | 26 => Some(0x8),                      // UNORDERED_ACCESS
        4 => Some(0x10),                               // DEPTH_WRITE
        5 => Some(0x20),                               // DEPTH_READ
        6 | 21 | 27 => Some(0xc0),                     // SHADER_RESOURCE
        7 | 22 | 28 => Some(0x800),                    // COPY_SOURCE
        8 | 23 | 29 => Some(0x400),                    // COPY_DEST
        9 => Some(0x2000),                             // RESOLVE_SOURCE
        10 => Some(0x1000),                            // RESOLVE_DEST
        _ => None,
    }
}

/// Maps enhanced-barrier access flags for a buffer to a legacy state bitmask.
fn legacy_state_from_access(access: u32) -> Option<u32> {
    if access == 0 || access & 0x8000_0000 != 0 {
        return Some(0);
    }
    let mut state = 0u32;
    if access & 0x8 != 0 {
        state |= 0x4; // RENDER_TARGET
    }
    if access & 0x10 != 0 {
        state |= 0x8; // UNORDERED_ACCESS
    }
    if access & 0x20 != 0 {
        state |= 0x10; // DEPTH_WRITE
    }
    if access & 0x40 != 0 {
        state |= 0x20; // DEPTH_READ
    }
    if access & 0x100 != 0 {
        state |= 0x100; // STREAM_OUT
    }
    if access & 0x400 != 0 {
        state |= 0x400; // COPY_DEST
    }
    if access & 0x800 != 0 {
        state |= 0x800; // COPY_SOURCE
    }
    if access & 0x1000 != 0 {
        state |= 0x1000; // RESOLVE_DEST
    }
    if access & 0x2000 != 0 {
        state |= 0x2000; // RESOLVE_SOURCE
    }
    if access & (0x1 | 0x2 | 0x4 | 0x80 | 0x200) != 0 {
        state |= 0xac3; // GENERIC_READ
    }
    if state == 0 {
        None
    } else {
        Some(state)
    }
}

fn push_legacy_transition(
    out: &mut Vec<D3D12ResourceBarrier>,
    resource: *mut c_void,
    subresource: u32,
    state_before: u32,
    state_after: u32,
) {
    if resource.is_null() || state_before == state_after {
        return;
    }
    out.push(D3D12ResourceBarrier {
        typ: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
        flags: 0,
        data: D3D12ResourceBarrierUnion {
            transition: mh_d3d12_raw::types::D3D12ResourceTransitionBarrier {
                p_resource: resource,
                subresource,
                state_before,
                state_after,
            },
        },
    });
}

fn push_legacy_uav(out: &mut Vec<D3D12ResourceBarrier>, resource: *mut c_void) {
    if resource.is_null() {
        return;
    }
    out.push(D3D12ResourceBarrier {
        typ: D3D12_RESOURCE_BARRIER_TYPE_UAV,
        flags: 0,
        data: D3D12ResourceBarrierUnion {
            uav: D3D12ResourceUavBarrier { p_resource: resource },
        },
    });
}

/// Translates the console's enhanced barrier groups into legacy barriers the
/// host Vega 8 device accepts.
unsafe fn translate_barrier_groups(
    groups: *const D3D12BarrierGroup,
    count: u32,
) -> Vec<D3D12ResourceBarrier> {
    let mut out = Vec::new();
    if groups.is_null() || count == 0 {
        return out;
    }
    const ALL_SUBRESOURCES: u32 = 0xffff_ffff;
    let groups = std::slice::from_raw_parts(groups, count as usize);
    for group in groups {
        match group.typ {
            D3D12_BARRIER_TYPE_TEXTURE => {
                if group.num_barriers == 0 || group.barriers.p_texture_barriers.is_null() {
                    continue;
                }
                let bars = std::slice::from_raw_parts(
                    group.barriers.p_texture_barriers,
                    group.num_barriers as usize,
                );
                for bar in bars {
                    let Some(before) = legacy_state_from_layout(bar.layout_before) else {
                        if log_slot_once(150) {
                            crate::logging::warn(format_args!(
                                "stage=console_barrier_layout_unmapped layout={} direction=before",
                                bar.layout_before
                            ));
                        }
                        continue;
                    };
                    let Some(after) = legacy_state_from_layout(bar.layout_after) else {
                        if log_slot_once(151) {
                            crate::logging::warn(format_args!(
                                "stage=console_barrier_layout_unmapped layout={} direction=after",
                                bar.layout_after
                            ));
                        }
                        continue;
                    };
                    let subresource = if bar.subresources.index_or_first_mip_level == ALL_SUBRESOURCES
                        || bar.subresources.num_planes == 0
                        || bar.subresources.num_mip_levels == 0
                    {
                        ALL_SUBRESOURCES
                    } else {
                        // Non-whole ranges are not used by the current title
                        // path; keep the barrier but target all subresources.
                        ALL_SUBRESOURCES
                    };
                    if before == after {
                        // Same legacy state: a write-after-write/read barrier on
                        // a UAV texture still needs a UAV barrier.
                        if after & 0x8 != 0 {
                            push_legacy_uav(&mut out, bar.p_resource);
                        }
                        continue;
                    }
                    push_legacy_transition(
                        &mut out,
                        bar.p_resource,
                        subresource,
                        before,
                        after,
                    );
                }
            }
            D3D12_BARRIER_TYPE_BUFFER => {
                if group.num_barriers == 0 || group.barriers.p_buffer_barriers.is_null() {
                    continue;
                }
                let bars = std::slice::from_raw_parts(
                    group.barriers.p_buffer_barriers,
                    group.num_barriers as usize,
                );
                for bar in bars {
                    let (Some(before), Some(after)) = (
                        legacy_state_from_access(bar.access_before),
                        legacy_state_from_access(bar.access_after),
                    ) else {
                        continue;
                    };
                    if before == after {
                        if after & 0x8 != 0 {
                            push_legacy_uav(&mut out, bar.p_resource);
                        }
                        continue;
                    }
                    out.push(D3D12ResourceBarrier {
                        typ: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
                        flags: 0,
                        data: D3D12ResourceBarrierUnion {
                            transition: mh_d3d12_raw::types::D3D12ResourceTransitionBarrier {
                                p_resource: bar.p_resource,
                                // PC legacy D3D12 requires `Subresource = 0` for
                                // buffers (`D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES`
                                // is only valid for textures and triggers
                                // E_INVALIDARG / device removal).
                                subresource: 0,
                                state_before: before,
                                state_after: after,
                            },
                        },
                    });
                }
            }
            _ => {}
        }
    }
    out
}

unsafe extern "system" fn list_barrier_groups(
    this: *mut ConsoleList,
    count: u32,
    groups: *const D3D12BarrierGroup,
) {
    catch_ffi(146, (), || unsafe {
        let pc = pc_of(this);
        if pc.is_null() {
            return;
        }
        crate::mh_bridge::flush_pending_if_any(pc);
        atole_mh::track::on_cl_enhanced_barrier(pc as usize);
        crate::mh_bridge::flush_emu_state_if_active(pc);
        scan_barrier_groups(groups, count);
        // The host Vega 8 device does not support enhanced barriers (debug
        // layer rejects ID3D12CommandList::Barrier with
        // ENHANCED_BARRIERS_NOT_SUPPORTED and invalidates the list), so the
        // console barrier groups are translated into legacy transitions and
        // UAV barriers before reaching the PC command list.
        let translated = translate_barrier_groups(groups, count);
        if trace_on() {
            let first = translated.first().map(|b| {
                let t = b.data.transition;
                (
                    t.p_resource as usize,
                    t.state_before,
                    t.state_after,
                )
            });
            crate::logging::info(format_args!(
                "stage=trace_cl op=barriers_legacy n={} slot26={} first={first:?}",
                translated.len(),
                pc_slot(pc, 26).is_some()
            ));
        }
        if !translated.is_empty() {
            let _ = pc_call!(
                pc,
                26,
                unsafe extern "system" fn(
                    *mut c_void,
                    u32,
                    *const D3D12ResourceBarrier,
                ),
                translated.len() as u32,
                translated.as_ptr()
            );
        }
    });
}

// ---------------------------------------------------------------------------
// Queries
// ---------------------------------------------------------------------------

unsafe extern "system" fn list_begin_query(
    this: *mut ConsoleList,
    heap: *mut c_void,
    kind: u32,
    index: u32,
) {
    catch_ffi(28, (), || unsafe {
        let pc = pc_of(this);
        if pc.is_null() {
            return;
        }
        crate::mh_bridge::flush_pending_if_any(pc);
        let _ = pc_call!(
            pc,
            PC_CL_BEGIN_QUERY,
            unsafe extern "system" fn(*mut c_void, *mut c_void, u32, u32),
            heap,
            kind,
            index
        );
    });
}

unsafe extern "system" fn list_end_query(
    this: *mut ConsoleList,
    heap: *mut c_void,
    kind: u32,
    index: u32,
) {
    catch_ffi(29, (), || unsafe {
        let pc = pc_of(this);
        if pc.is_null() {
            return;
        }
        crate::mh_bridge::flush_pending_if_any(pc);
        let _ = pc_call!(
            pc,
            PC_CL_END_QUERY,
            unsafe extern "system" fn(*mut c_void, *mut c_void, u32, u32),
            heap,
            kind,
            index
        );
    });
}

unsafe extern "system" fn list_resolve_query_data(
    this: *mut ConsoleList,
    heap: *mut c_void,
    kind: u32,
    first: u32,
    count: u32,
    buffer: *mut c_void,
    offset: u64,
) {
    catch_ffi(30, (), || unsafe {
        let pc = pc_of(this);
        if pc.is_null() {
            return;
        }
        crate::mh_bridge::flush_pending_if_any(pc);
        let _ = pc_call!(
            pc,
            PC_CL_RESOLVE_QUERY_DATA,
            unsafe extern "system" fn(*mut c_void, *mut c_void, u32, u32, u32, *mut c_void, u64),
            heap,
            kind,
            first,
            count,
            buffer,
            offset
        );
    });
}

// ---------------------------------------------------------------------------
// Bottom-of-pipe writes, waits, sync, hints
// ---------------------------------------------------------------------------

fn gpu_timestamp() -> u64 {
    static START: OnceLock<std::time::Instant> = OnceLock::new();
    let elapsed = START.get_or_init(std::time::Instant::now).elapsed();
    // Same 100 MHz clock exposed by the console queue timestamp frequency.
    (elapsed.as_nanos() / 10) as u64
}

fn system_timestamp() -> u64 {
    static START: OnceLock<std::time::Instant> = OnceLock::new();
    let elapsed = START.get_or_init(std::time::Instant::now).elapsed();
    (elapsed.as_nanos() / 100) as u64
}

unsafe extern "system" fn list_write32(
    _this: *mut ConsoleList,
    address: u64,
    value: u32,
    _flush: u32,
    _flags: u32,
) {
    if address == 0 {
        return;
    }
    (address as *mut u32).write_unaligned(value);
}

unsafe extern "system" fn list_write64(
    _this: *mut ConsoleList,
    address: u64,
    value: u64,
    _flush: u32,
    flags: u32,
) {
    if address == 0 {
        return;
    }
    let written = match flags {
        1 => gpu_timestamp(),
        2 => system_timestamp(),
        _ => value,
    };
    (address as *mut u64).write_unaligned(written);
}

unsafe extern "system" fn list_wait_value(
    this: *mut ConsoleList,
    _address: u64,
    _comparison: u32,
    _reference: u32,
    _mask: u32,
    _flags: u32,
) {
    let slot = diagnostic_slot(this, 71);
    if log_slot_once(slot) {
        crate::logging::warn(format_args!(
            "stage=console_list_method slot={slot} status=stub_wait_value_once once=true"
        ));
    }
}

unsafe extern "system" fn list_wait_value64(
    this: *mut ConsoleList,
    _address: u64,
    _comparison: u32,
    _reference: u64,
    _flags: u32,
) {
    let slot = diagnostic_slot(this, 72);
    if log_slot_once(slot) {
        crate::logging::warn(format_args!(
            "stage=console_list_method slot={slot} status=stub_wait_value64_once once=true"
        ));
    }
}

unsafe extern "system" fn list_sync_cache(
    this: *mut ConsoleList,
    _flags: u32,
    _control: u32,
    _address: u64,
    _size: u64,
) {
    let _ = this;
}

unsafe extern "system" fn list_sync_wait(
    this: *mut ConsoleList,
    _flags: u32,
    _control: u32,
    _address: u64,
    _size: u64,
) {
    let slot = diagnostic_slot(this, 130);
    catch_ffi(slot, (), || unsafe {
        let pc = pc_of(this);
        if pc.is_null() {
            return;
        }
        crate::mh_bridge::flush_pending_if_any(pc);
        crate::mh_bridge::flush_emu_state_if_active(pc);
        let barrier = D3D12ResourceBarrier {
            typ: D3D12_RESOURCE_BARRIER_TYPE_UAV,
            flags: 0,
            data: D3D12ResourceBarrierUnion {
                uav: D3D12ResourceUavBarrier {
                    p_resource: ptr::null_mut(),
                },
            },
        };
        let _ = pc_call!(
            pc,
            26,
            unsafe extern "system" fn(*mut c_void, u32, *const D3D12ResourceBarrier),
            1,
            &barrier as *const D3D12ResourceBarrier
        );
    });
}

unsafe extern "system" fn list_driver_hint(
    _this: *mut ConsoleList,
    _feature: u64,
    _value: u64,
) -> u64 {
    0
}

unsafe extern "system" fn list_quad_mask(_this: *mut ConsoleList, _mask: u64) {}

unsafe extern "system" fn ignored_state(_this: *mut ConsoleList) {}

// ---------------------------------------------------------------------------
// Upload / stubs
// ---------------------------------------------------------------------------

unsafe extern "system" fn list_allocate_upload(
    this: *mut ConsoleList,
    size: u32,
    alignment: u32,
) -> *mut u8 {
    catch_ffi(148, ptr::null_mut(), || unsafe {
        let Some(state) = state_of(this) else {
            return ptr::null_mut();
        };
        let align = (alignment as usize).max(16);
        if !align.is_power_of_two() {
            return ptr::null_mut();
        }
        let size = size as usize;
        let Some(total) = size.checked_add(align) else {
            return ptr::null_mut();
        };
        let mut block = vec![0u8; total];
        let start = block.as_mut_ptr();
        let aligned = start.add(start.align_offset(align));
        state
            .uploads
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(block);
        aligned
    })
}

// ---------------------------------------------------------------------------
// Method table
// ---------------------------------------------------------------------------

unsafe extern "system" fn missing_slot<const SLOT: usize>(
    _this: *mut ConsoleList,
) -> usize {
    if log_slot_once(SLOT) {
        crate::logging::warn(format_args!(
            "stage=console_list_method slot={SLOT} status=unimplemented once=true"
        ));
    }
    0
}

macro_rules! missing_table {
    ($($slot:literal),* $(,)?) => {
        [ $(missing_slot::<$slot> as *const ()),* ]
    };
}

const MISSING_TABLE: [*const (); MAX_SLOTS] = missing_table!(
    0, 1, 2, 3, 4, 5, 6, 7, 8, 9,
    10, 11, 12, 13, 14, 15, 16, 17, 18, 19,
    20, 21, 22, 23, 24, 25, 26, 27, 28, 29,
    30, 31, 32, 33, 34, 35, 36, 37, 38, 39,
    40, 41, 42, 43, 44, 45, 46, 47, 48, 49,
    50, 51, 52, 53, 54, 55, 56, 57, 58, 59,
    60, 61, 62, 63, 64, 65, 66, 67, 68, 69,
    70, 71, 72, 73, 74, 75, 76, 77, 78, 79,
    80, 81, 82, 83, 84, 85, 86, 87, 88, 89,
    90, 91, 92, 93, 94, 95, 96, 97, 98, 99,
    100, 101, 102, 103, 104, 105, 106, 107, 108, 109,
    110, 111, 112, 113, 114, 115, 116, 117, 118, 119,
    120, 121, 122, 123, 124, 125, 126, 127, 128, 129,
    130, 131, 132, 133, 134, 135, 136, 137, 138, 139,
    140, 141, 142, 143, 144, 145, 146, 147, 148, 149,
    150, 151, 152, 153, 154, 155, 156, 157, 158, 159,
);

const fn shifted_slot(newer: bool, slot: usize) -> usize {
    if newer && slot >= 59 {
        slot + 2
    } else {
        slot
    }
}

const fn build_table(newer: bool) -> [*const (); MAX_SLOTS] {
    let mut f = MISSING_TABLE;
    f[0] = list_query as *const ();
    f[1] = list_add_ref as *const ();
    f[2] = list_release as *const ();
    f[3] = list_get_private_data as *const ();
    f[4] = list_set_private_data as *const ();
    f[5] = list_set_private_data_interface as *const ();
    f[6] = list_set_name as *const ();
    f[7] = list_get_device as *const ();
    f[8] = list_get_type as *const ();
    f[9] = list_close as *const ();
    f[10] = list_reset as *const ();
    f[11] = list_clear_state as *const ();
    f[12] = list_draw_instanced as *const ();
    f[13] = list_draw_indexed_instanced as *const ();
    f[14] = list_dispatch as *const ();
    f[15] = list_copy_buffer_region as *const ();
    f[16] = list_copy_texture_region as *const ();
    f[17] = list_copy_resource as *const ();
    f[19] = list_resolve_subresource as *const ();
    f[20] = list_ia_set_primitive_topology as *const ();
    f[21] = list_rs_set_viewports as *const ();
    f[22] = list_rs_set_scissor_rects as *const ();
    f[23] = list_om_set_blend_factor as *const ();
    f[24] = list_om_set_stencil_ref as *const ();
    f[25] = list_set_pipeline_state as *const ();
    f[26] = list_resource_barrier as *const ();
    f[28] = list_begin_query as *const ();
    f[29] = list_end_query as *const ();
    f[30] = list_resolve_query_data as *const ();
    f[32] = list_set_descriptor_heaps as *const ();
    f[33] = list_set_compute_root_signature as *const ();
    f[34] = list_set_graphics_root_signature as *const ();
    f[35] = list_set_compute_root_descriptor_table as *const ();
    f[36] = list_set_graphics_root_descriptor_table as *const ();
    f[37] = list_set_compute_root_32bit_constant as *const ();
    f[38] = list_set_graphics_root_32bit_constant as *const ();
    f[39] = list_set_compute_root_32bit_constants as *const ();
    f[40] = list_set_graphics_root_32bit_constants as *const ();
    f[41] = list_set_compute_root_cbv as *const ();
    f[42] = list_set_graphics_root_cbv as *const ();
    f[43] = list_set_compute_root_srv as *const ();
    f[44] = list_set_graphics_root_srv as *const ();
    f[45] = list_set_compute_root_uav as *const ();
    f[46] = list_set_graphics_root_uav as *const ();
    f[47] = list_ia_set_index_buffer as *const ();
    f[48] = list_ia_set_vertex_buffers as *const ();
    f[50] = list_om_set_render_targets as *const ();
    f[51] = list_clear_depth_stencil_view as *const ();
    f[52] = list_clear_render_target_view as *const ();
    f[shifted_slot(newer, 59)] = list_execute_indirect as *const ();
    f[shifted_slot(newer, 60)] = list_copy_memory as *const ();
    f[shifted_slot(newer, 68)] = list_set_depth_bounds as *const ();
    f[shifted_slot(newer, 69)] = list_write32 as *const ();
    f[shifted_slot(newer, 70)] = list_write64 as *const ();
    f[shifted_slot(newer, 71)] = list_wait_value as *const ();
    f[shifted_slot(newer, 72)] = list_wait_value64 as *const ();
    f[shifted_slot(newer, 73)] = ignored_state as *const ();
    f[shifted_slot(newer, 78)] = list_dispatch_x as *const ();
    f[shifted_slot(newer, 83)] = list_copy_texture_region_x as *const ();
    f[shifted_slot(newer, 84)] = list_copy_resource_x as *const ();
    f[shifted_slot(newer, 98)] = list_dispatch_mesh_x as *const ();
    f[shifted_slot(newer, 99)] = list_driver_hint as *const ();
    f[shifted_slot(newer, 124)] = ignored_state as *const ();
    f[shifted_slot(newer, 127)] = list_dispatch_mesh as *const ();
    f[shifted_slot(newer, 129)] = list_sync_cache as *const ();
    f[shifted_slot(newer, 130)] = list_sync_wait as *const ();
    f[shifted_slot(newer, 137)] = list_reset_x as *const ();
    if newer {
        f[142] = list_quad_mask as *const ();
        f[146] = list_barrier_groups as *const ();
        f[148] = list_allocate_upload as *const ();
    }
    f
}

#[repr(transparent)]
struct ListTable([*const (); MAX_SLOTS]);
// SAFETY: function addresses only; immutable for process lifetime.
unsafe impl Sync for ListTable {}

static LIST_FUNCTIONS: ListTable = ListTable(build_table(false));
static NEWER_LIST_FUNCTIONS: ListTable = ListTable(build_table(true));

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use core::mem::offset_of;

    #[repr(C)]
    struct WindowsGuid {
        data1: u32,
        data2: u16,
        data3: u16,
        data4: [u8; 8],
    }

    unsafe extern "system" fn fail_orig(
        _device: *mut c_void,
        _node_mask: u32,
        _kind: u32,
        _allocator: *mut c_void,
        _pipeline: *mut c_void,
        _iid: *const GUID,
        _out: *mut *mut c_void,
    ) -> HRESULT {
        E_FAIL
    }

    unsafe fn noop_release_pc(_pc: *mut c_void) {}

    static TEST_WRAPPER_LOCK: Mutex<()> = Mutex::new(());

    struct TestWrapper {
        ptr: *mut ConsoleList,
        pc_sentinel: *mut c_void,
    }

    impl TestWrapper {
        unsafe fn new(pc_sentinel: *mut c_void, device: *mut c_void) -> Self {
            let newer = newer_layout();
            let table: &'static [*const (); MAX_SLOTS] = if newer {
                &NEWER_LIST_FUNCTIONS.0
            } else {
                &LIST_FUNCTIONS.0
            };
            let state = Box::new(ListState {
                pc_list: pc_sentinel,
                device,
                stored_iid: CONSOLE_IID_GRAPHICS_COMMAND_LIST6,
                kind: 0,
                newer,
                private: Mutex::new(Vec::new()),
                uploads: Mutex::new(Vec::new()),
                shadow_mesh: Mutex::new(ShadowMeshState::default()),
            });
            let list = Box::new(ConsoleList {
                functions: table.as_ptr(),
                bits: 0,
                refs: AtomicU32::new(1),
                kind: 0,
                put: [0; 5],
                reserved: [0; 64],
                graphics_root_headers: [0; 128],
                compute_root_headers: [0; 128],
                pipeline_shadow: [0; 8],
                newer: [0; 256],
                state: Box::into_raw(state),
            });
            let ptr = Box::into_raw(list);
            register_mapping(ptr as usize, pc_sentinel, device);
            Self { ptr, pc_sentinel }
        }
    }

    #[test]
    fn inline_layout_offsets_match_console_contract() {
        assert_eq!(offset_of!(ConsoleList, functions), 0);
        assert_eq!(offset_of!(ConsoleList, bits), 8);
        assert_eq!(offset_of!(ConsoleList, refs), 12);
        assert_eq!(offset_of!(ConsoleList, kind), 16);
        assert_eq!(offset_of!(ConsoleList, put), 24);
        assert_eq!(offset_of!(ConsoleList, reserved), 64);
        assert_eq!(offset_of!(ConsoleList, graphics_root_headers), 320);
        assert_eq!(offset_of!(ConsoleList, compute_root_headers), 832);
        assert_eq!(offset_of!(ConsoleList, pipeline_shadow), 1344);
        assert_eq!(offset_of!(ConsoleList, newer), 1376);
        assert_eq!(offset_of!(ConsoleList, state), 2400);
        assert_eq!(size_of::<ConsoleList>(), 2408);
        assert_eq!(size_of::<WindowsGuid>(), size_of::<GUID>());
    }

    #[test]
    fn both_tables_are_complete_and_map_required_slots() {
        let old = build_table(false);
        let new = build_table(true);
        for (slot, entry) in old.iter().enumerate() {
            assert!(!entry.is_null(), "old table slot {slot} is null");
        }
        for (slot, entry) in new.iter().enumerate() {
            assert!(!entry.is_null(), "new table slot {slot} is null");
        }
        // Object / base command slots.
        assert_eq!(old[0], list_query as *const ());
        assert_eq!(old[1], list_add_ref as *const ());
        assert_eq!(old[2], list_release as *const ());
        assert_eq!(old[11], list_clear_state as *const ());
        assert_eq!(old[25], list_set_pipeline_state as *const ());
        assert_eq!(old[26], list_resource_barrier as *const ());
        assert_eq!(old[33], list_set_compute_root_signature as *const ());
        assert_eq!(old[34], list_set_graphics_root_signature as *const ());
        assert_eq!(old[47], list_ia_set_index_buffer as *const ());
        assert_eq!(old[48], list_ia_set_vertex_buffers as *const ());

        // Older layout: execute_indirect 59, dispatch_mesh 127, reset_x 137.
        assert_eq!(old[59], list_execute_indirect as *const ());
        assert_eq!(old[60], list_copy_memory as *const ());
        assert_eq!(old[68], list_set_depth_bounds as *const ());
        assert_eq!(old[69], list_write32 as *const ());
        assert_eq!(old[70], list_write64 as *const ());
        assert_eq!(old[71], list_wait_value as *const ());
        assert_eq!(old[72], list_wait_value64 as *const ());
        assert_eq!(old[78], list_dispatch_x as *const ());
        assert_eq!(old[83], list_copy_texture_region_x as *const ());
        assert_eq!(old[98], list_dispatch_mesh_x as *const ());
        assert_eq!(old[99], list_driver_hint as *const ());
        assert_eq!(old[124], ignored_state as *const ());
        assert_eq!(old[127], list_dispatch_mesh as *const ());
        assert_eq!(old[129], list_sync_cache as *const ());
        assert_eq!(old[130], list_sync_wait as *const ());
        assert_eq!(old[137], list_reset_x as *const ());
        assert_ne!(old[61], list_execute_indirect as *const ());
        assert_ne!(old[129], list_dispatch_mesh as *const ());

        // Newer layout: every slot >= 59 shifts +2; newer-only slots exist.
        assert_eq!(new[59], missing_slot::<59> as *const ());
        assert_eq!(new[61], list_execute_indirect as *const ());
        assert_eq!(new[62], list_copy_memory as *const ());
        assert_eq!(new[70], list_set_depth_bounds as *const ());
        assert_eq!(new[71], list_write32 as *const ());
        assert_eq!(new[72], list_write64 as *const ());
        assert_eq!(new[73], list_wait_value as *const ());
        assert_eq!(new[74], list_wait_value64 as *const ());
        assert_eq!(new[80], list_dispatch_x as *const ());
        assert_eq!(new[85], list_copy_texture_region_x as *const ());
        assert_eq!(new[100], list_dispatch_mesh_x as *const ());
        assert_eq!(new[101], list_driver_hint as *const ());
        assert_eq!(new[126], ignored_state as *const ());
        assert_eq!(new[127], missing_slot::<127> as *const ());
        assert_eq!(new[129], list_dispatch_mesh as *const ());
        assert_eq!(new[131], list_sync_cache as *const ());
        assert_eq!(new[132], list_sync_wait as *const ());
        assert_eq!(new[137], missing_slot::<137> as *const ());
        assert_eq!(new[139], list_reset_x as *const ());
        assert_eq!(new[142], list_quad_mask as *const ());
        assert_eq!(new[146], list_barrier_groups as *const ());
        assert_eq!(new[148], list_allocate_upload as *const ());
    }

    #[test]
    fn newer_layout_defaults_true_and_is_switchable() {
        let _guard = TEST_NEWER_LAYOUT_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // Only this test mutates the global switch.
        assert!(newer_layout());
        set_newer_layout(false);
        assert!(!newer_layout());
        set_newer_layout(true);
        assert!(newer_layout());
    }

    #[test]
    fn refcount_add_ref_and_release_reach_zero_and_unregister() {
        let _guard = TEST_WRAPPER_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let wrapper = unsafe { TestWrapper::new(ptr::null_mut(), ptr::null_mut()) };
        let console = wrapper.ptr.cast::<c_void>();
        assert!(is_console_list(console));
        assert_eq!(unsafe { list_add_ref(wrapper.ptr) }, 2);
        assert_eq!(unsafe { list_add_ref(wrapper.ptr) }, 3);
        assert_eq!(unsafe { list_release(wrapper.ptr) }, 2);
        assert_eq!(unsafe { list_release(wrapper.ptr) }, 1);
        assert!(is_console_list(console));
        assert_eq!(unsafe { list_release(wrapper.ptr) }, 0);
        assert!(!is_console_list(console));
    }

    #[test]
    fn resolve_and_map_translate_console_and_pass_through_unknown() {
        let _guard = TEST_WRAPPER_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let pc = 0x1111_2222usize as *mut c_void;
        let dev = 0x3333_4444usize as *mut c_void;
        let wrapper = unsafe { TestWrapper::new(pc, dev) };
        let console = wrapper.ptr.cast::<c_void>();
        let unknown = 0x5555_6666usize as *mut c_void;

        assert!(is_console_list(console));
        assert!(!is_console_list(ptr::null_mut()));
        assert!(!is_console_list(unknown));
        assert!(!is_console_list(pc));
        assert_eq!(unsafe { resolve_pc_list(console) }, pc);
        assert_eq!(unsafe { resolve_pc_list(unknown) }, unknown);
        assert_eq!(unsafe { resolve_pc_list(ptr::null_mut()) }, ptr::null_mut());

        let lists = [console, unknown, ptr::null_mut(), pc];
        let mapped = unsafe { map_lists_to_pc(lists.as_ptr(), lists.len() as u32) };
        assert_eq!(mapped, vec![pc, unknown, ptr::null_mut(), pc]);
        let empty = unsafe { map_lists_to_pc(ptr::null(), 4) };
        assert!(empty.is_empty());
        assert_eq!(wrapper.pc_sentinel, pc);

        let remaining = unsafe { release_wrapper(wrapper.ptr, noop_release_pc, false) };
        assert_eq!(remaining, 0);
        assert!(!is_console_list(console));
        assert_eq!(unsafe { resolve_pc_list(console) }, console);
    }

    #[test]
    fn private_data_roundtrip_and_unknown_query_interface() {
        let _guard = TEST_WRAPPER_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let wrapper = unsafe { TestWrapper::new(ptr::null_mut(), ptr::null_mut()) };
        let key = GUID::from_u128(0x1234_5678_9abc_def0_1122_3344_5566_7788);
        let payload = [1u8, 2, 3, 4];
        assert_eq!(
            unsafe {
                list_set_private_data(
                    wrapper.ptr,
                    &key,
                    payload.len() as u32,
                    payload.as_ptr(),
                )
            },
            S_OK
        );
        let mut size = 0u32;
        assert_eq!(
            unsafe { list_get_private_data(wrapper.ptr, &key, &mut size, ptr::null_mut()) },
            S_OK
        );
        assert_eq!(size, payload.len() as u32);
        let mut out = [0u8; 4];
        assert_eq!(
            unsafe { list_get_private_data(wrapper.ptr, &key, &mut size, out.as_mut_ptr()) },
            S_OK
        );
        assert_eq!(out, payload);

        let mut dummy = 0u8;
        let mut obj = (&mut dummy as *mut u8).cast::<c_void>();
        let unknown = GUID::from_u128(0xaaaa_bbbb_cccc_dddd_eeee_ffff_0011_2233);
        assert_eq!(
            unsafe { list_query(wrapper.ptr, &unknown, &mut obj) },
            E_NOINTERFACE
        );
        assert!(obj.is_null());
        assert_eq!(
            unsafe { list_query(wrapper.ptr, &CONSOLE_IID_GRAPHICS_COMMAND_LIST6, &mut obj) },
            S_OK
        );
        assert_eq!(obj, wrapper.ptr.cast::<c_void>());
        assert_eq!(unsafe { list_release(wrapper.ptr) }, 1);
        assert_eq!(unsafe { list_release(wrapper.ptr) }, 0);
    }

    #[test]
    fn create_rejects_null_desc_and_forwards_non_console_iid() {
        let desc = ConsoleListDesc {
            kind: 0,
            flags: 0,
            nodes: 0,
            barrier_batch: 0,
        };
        let iid = GUID::from_u128(0x1111_2222_3333_4444_5555_6666_7777_8888);
        assert!(is_wrapped_list_iid(&IID_ID3D12_GRAPHICS_COMMAND_LIST6));
        assert!(is_wrapped_list_iid(&mh_d3d12_raw::guids::IID_ID3D12_GRAPHICS_COMMAND_LIST));
        assert!(!is_wrapped_list_iid(&iid));
        let mut out = 0x1234usize as *mut c_void;
        let hr = unsafe {
            create_command_list_x(
                ptr::null_mut(),
                ptr::null(),
                ptr::null_mut(),
                ptr::null_mut(),
                &iid,
                &mut out,
                fail_orig,
            )
        };
        assert_eq!(hr, E_INVALIDARG);
        assert!(out.is_null());

        let mut out2 = 0x5678usize as *mut c_void;
        let hr2 = unsafe {
            create_command_list_x(
                0x1000usize as *mut c_void,
                &desc,
                0x2000usize as *mut c_void,
                ptr::null_mut(),
                &iid,
                &mut out2,
                fail_orig,
            )
        };
        assert_eq!(hr2, E_FAIL);
        assert!(out2.is_null());
    }

    #[test]
    fn console_ia_topology_maps_to_pc_draw_topologies() {
        // Standard PC list/strip topologies and patch topologies pass through.
        for value in 0..=5 {
            assert_eq!(map_console_ia_primitive_topology(value), value);
        }
        for value in 33..=64 {
            assert_eq!(map_console_ia_primitive_topology(value), value);
        }
        // Triangle fan (6), rectangles (17), line loop (18), quads (19) and
        // quad strip (20) all draw as PC triangle lists.
        for value in [6, 17, 18, 19, 20] {
            assert_eq!(map_console_ia_primitive_topology(value), 4);
        }
    }

    #[repr(C)]
    struct FakeListPc {
        vtbl: *const usize,
    }

    // SAFETY: test command-list Reset slot; `_this` and args are not dereferenced.
    unsafe extern "system" fn fake_list_reset_ok(
        _this: *mut c_void,
        _allocator: *mut c_void,
        _pipeline: *mut c_void,
    ) -> HRESULT {
        S_OK
    }

    // SAFETY: test command-list Reset slot; `_this` and args are not dereferenced.
    unsafe extern "system" fn fake_list_reset_fail(
        _this: *mut c_void,
        _allocator: *mut c_void,
        _pipeline: *mut c_void,
    ) -> HRESULT {
        E_FAIL
    }

    #[test]
    fn uploads_clear_on_successful_reset_only() {
        let _guard = TEST_WRAPPER_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut vtbl = [0usize; 16];
        vtbl[10] = fake_list_reset_ok as *const () as usize;
        let mut fake_pc = FakeListPc {
            vtbl: vtbl.as_ptr(),
        };
        let pc = &mut fake_pc as *mut FakeListPc as *mut c_void;
        let wrapper = unsafe { TestWrapper::new(pc, ptr::null_mut()) };
        assert!(!unsafe { list_allocate_upload(wrapper.ptr, 64, 16) }.is_null());
        let state = unsafe { state_of(wrapper.ptr) }.expect("live state");
        assert_eq!(
            state
                .uploads
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .len(),
            1
        );
        assert_eq!(
            unsafe { reset_core(wrapper.ptr, ptr::null_mut(), ptr::null_mut()) },
            S_OK
        );
        assert!(state
            .uploads
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty());

        assert!(!unsafe { list_allocate_upload(wrapper.ptr, 32, 16) }.is_null());
        let mut fail_vtbl = [0usize; 16];
        fail_vtbl[10] = fake_list_reset_fail as *const () as usize;
        fake_pc.vtbl = fail_vtbl.as_ptr();
        let _ = std::hint::black_box(fake_pc.vtbl);
        assert_eq!(
            unsafe { reset_core(wrapper.ptr, ptr::null_mut(), ptr::null_mut()) },
            E_FAIL
        );
        assert_eq!(
            state
                .uploads
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .len(),
            1,
            "failed Reset keeps the active recording session's uploads"
        );
        assert_eq!(
            unsafe { release_wrapper(wrapper.ptr, noop_release_pc, false) },
            0
        );
    }

    #[test]
    fn shadow_mesh_guard_skips_only_far_atlas_cells() {
        let state = |depth: Option<(u32, u32)>, vp: Option<[f32; 4]>| ShadowMeshState {
            depth_only_size: depth,
            first_viewport: vp,
        };
        let atlas_vp = |x: f32, y: f32| {
            state(Some((4096, 4096)), Some([x, y, 1024.0, 1024.0]))
        };
        // 4096 atlas with a 1024 viewport -> 4 columns; keep=2 keeps cells 0,1.
        assert!(!should_skip_shadow_mesh(
            ShadowSkip::Keep(2),
            &atlas_vp(0.0, 0.0)
        ));
        assert!(!should_skip_shadow_mesh(
            ShadowSkip::Keep(2),
            &atlas_vp(1024.0, 0.0)
        ));
        assert!(should_skip_shadow_mesh(
            ShadowSkip::Keep(2),
            &atlas_vp(2048.0, 0.0)
        ));
        assert!(should_skip_shadow_mesh(
            ShadowSkip::Keep(2),
            &atlas_vp(3072.0, 3072.0)
        ));
        assert!(should_skip_shadow_mesh(
            ShadowSkip::Keep(2),
            &atlas_vp(0.0, 1024.0)
        ));
        // Off never skips.
        assert!(!should_skip_shadow_mesh(
            ShadowSkip::Off,
            &atlas_vp(3072.0, 3072.0)
        ));
        // Non-square viewport is not a cascade atlas cell.
        let non_square = state(
            Some((4096, 4096)),
            Some([3072.0, 3072.0, 1024.0, 512.0]),
        );
        assert!(!should_skip_shadow_mesh(ShadowSkip::Keep(2), &non_square));
        // Depth-only plain shadow map (viewport fills it) is not an atlas.
        let plain = state(
            Some((1024, 1024)),
            Some([0.0, 0.0, 1024.0, 1024.0]),
        );
        assert!(!should_skip_shadow_mesh(ShadowSkip::Keep(2), &plain));
        // Missing depth-only state (RTV bound or unknown DSV) never skips.
        let no_depth = state(None, Some([3072.0, 3072.0, 1024.0, 1024.0]));
        assert!(!should_skip_shadow_mesh(ShadowSkip::Keep(2), &no_depth));
    }

    #[test]
    fn execute_indirect_native_forward_is_only_not_mesh() {
        assert!(!execute_indirect_forwards_native(
            ExecuteIndirectOutcome::Emulated
        ));
        assert!(!execute_indirect_forwards_native(
            ExecuteIndirectOutcome::Failed
        ));
        assert!(execute_indirect_forwards_native(
            ExecuteIndirectOutcome::NotMesh
        ));
    }

    #[test]
    fn unchanged_active_root_signature_is_not_rebound() {
        let cl = 0xC105_0E01usize;
        atole_mh::track::on_cmd_reset(cl, 0);
        atole_mh::track::on_cmd_set_root_signature(cl, true, 0x1111);
        // Not dirty (host owns the stage) -> not skipped.
        assert!(!atole_mh::track::root_signature_unchanged_while_active(
            cl, true, 0x1111
        ));
        // Emulation-only (graphics) dirty: same RS is skip-eligible.
        atole_mh::track::mark_emu_graphics_dirty(cl);
        assert!(atole_mh::track::root_signature_unchanged_while_active(
            cl, true, 0x1111
        ));
        assert!(!atole_mh::track::root_signature_unchanged_while_active(
            cl, true, 0x2222
        ));
        // Compute is untouched (no dirty flag), so compute RS is not skipped.
        assert!(!atole_mh::track::root_signature_unchanged_while_active(
            cl, false, 0
        ));
        atole_mh::track::on_cmd_destroyed(cl);
    }

    #[test]
    fn buffer_view_within_backing_allows_raw_xmem_and_checks_placed_bounds() {
        assert!(buffer_view_within_backing(Some(1024), 0x1000, 1024));
        assert!(buffer_view_within_backing(Some(1024), 0x1000, 512));
        assert!(!buffer_view_within_backing(Some(1024), 0x1000, 1025));
        assert!(buffer_view_within_backing(None, 0x000d_04a0_2400, 1_179_648));
        assert!(!buffer_view_within_backing(None, u64::MAX - 8, 16));
        assert!(!buffer_view_within_backing(Some(64), u64::MAX - 8, 16));
    }
}
