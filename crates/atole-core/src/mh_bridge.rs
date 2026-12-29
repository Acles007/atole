//! In-process bridge between `atole-core` D3D12 host hooks and `atole-mh`.
//!
//! Host hooks installed on the real PC `ID3D12Device` / command-list COM
//! objects forward into the in-process `atole-mh` v0.10.16 emulation engine
//! without an external `d3d12.dll` proxy. Every original (unhooked) device
//! method is captured once in [`DeviceSlots`] so bridge callbacks never
//! re-enter a patched vtable slot.
//!
//! Call sequencing mirrors `refs/mesh-hybrid-rs/crates/mh-proxy/src/hooks.rs`:
//! - device slot 16 (`CreateRootSignature`): forward original, retry once
//!   with `build_host_root_signature_blob` on failure, create auxiliary
//!   `space 999` variants and register with `register_root_signature_ext`.
//! - device slot 41 (`CreateCommandSignature`): detect `DISPATCH_MESH`
//!   argument descriptors and retry with a `DISPATCH` stand-in on failure.
//! - device slot 47 (`CreatePipelineState` stream): route streams containing
//!   an `MS` subobject through `handle_create_mesh_pipeline_state`.
//! - command-list lifecycle, `DispatchMesh`, `ExecuteIndirect` and
//!   `ExecuteCommandLists` wrappers plus the lazy restore/deferral helpers.

#![allow(clippy::not_unsafe_ptr_arg_deref)]

use core::ffi::c_void;
use core::mem::size_of;
use core::ptr;
use std::cell::Cell;
use std::collections::HashMap;
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{OnceLock, RwLock};

use atole_mh::{EmuClOps, EmuDeviceOps, ExecuteIndirectOutcome};
use mh_d3d12_raw::guids::{IID_ID3D12_DEVICE, IID_ID3D12_RESOURCE, IID_ID3D12_ROOT_SIGNATURE};
use mh_d3d12_raw::loader::RealD3D12;
use mh_d3d12_raw::types::{
    DxgiSampleDesc, D3D12CommandSignatureDesc, D3D12ComputePipelineStateDesc, D3D12Feature,
    D3D12FeatureDataD3D12Options4, D3D12HeapFlags, D3D12HeapProperties, D3D12HeapType,
    D3D12IndirectArgumentDesc, D3D12PipelineStateStreamDesc, D3D12ResourceBarrier,
    D3D12ResourceDesc, D3D12ResourceFlags, D3D12ResourceStates, DXGI_FORMAT_UNKNOWN,
    D3D12_HEAP_FLAG_NONE, D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH,
    D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH_MESH, D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_MS,
    D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PRIMITIVE_TOPOLOGY, D3D12_RESOURCE_DIMENSION_BUFFER,
    D3D12_TEXTURE_LAYOUT_ROW_MAJOR, E_FAIL, E_INVALIDARG, E_NOTIMPL, E_OUTOFMEMORY,
};
use mh_d3d12_raw::vtables::{
    ID3D12CommandList, ID3D12CommandQueue, ID3D12Device, ID3D12Device2,
    ID3D12GraphicsCommandList, ID3D12GraphicsCommandListVtbl, ID3D12GraphicsCommandList6,
    ID3D12Resource, ID3D12RootSignature, IUnknown, IUnknownVtbl,
};
use windows_sys::core::{GUID, HRESULT};

use crate::logging;

// ---------------------------------------------------------------------------
// Raw (unhooked) PC device method signatures stored in `DeviceSlots`
// ---------------------------------------------------------------------------
type FnCreateRootSignatureRaw = unsafe extern "system" fn(
    *mut c_void,
    u32,
    *const c_void,
    usize,
    *const GUID,
    *mut *mut c_void,
) -> HRESULT;
type FnCreateCommandSignatureRaw = unsafe extern "system" fn(
    *mut c_void,
    *const D3D12CommandSignatureDesc,
    *mut c_void,
    *const GUID,
    *mut *mut c_void,
) -> HRESULT;
type FnCreatePipelineStateRaw = unsafe extern "system" fn(
    *mut c_void,
    *const D3D12PipelineStateStreamDesc,
    *const GUID,
    *mut *mut c_void,
) -> HRESULT;
type FnCreateCommittedResourceRaw = unsafe extern "system" fn(
    *mut c_void,
    *const D3D12HeapProperties,
    D3D12HeapFlags,
    *const D3D12ResourceDesc,
    D3D12ResourceStates,
    *const c_void,
    *const GUID,
    *mut *mut c_void,
) -> HRESULT;
type FnCreateComputePsoRaw = unsafe extern "system" fn(
    *mut c_void,
    *const c_void,
    *const GUID,
    *mut *mut c_void,
) -> HRESULT;
type FnCheckFeatureSupport = unsafe extern "system" fn(
    *mut c_void,
    D3D12Feature,
    *mut c_void,
    u32,
) -> HRESULT;
type FnResourceBarrier = unsafe extern "system" fn(
    *mut ID3D12GraphicsCommandList,
    u32,
    *const D3D12ResourceBarrier,
);

// ---------------------------------------------------------------------------
// Public device registry
// ---------------------------------------------------------------------------

/// Stores original unhooked code addresses captured from the real PC device
/// vtable before any hook is installed.
#[derive(Clone, Copy, Debug, Default)]
pub struct DeviceSlots {
    /// PC slot 10 (`ID3D12Device::CreateGraphicsPipelineState`).
    pub create_graphics_pso: usize,
    /// PC slot 11 (`ID3D12Device::CreateComputePipelineState`).
    pub create_compute_pso: usize,
    /// PC slot 16 (`ID3D12Device::CreateRootSignature`).
    pub create_root_signature: usize,
    /// PC slot 27 (`ID3D12Device::CreateCommittedResource`).
    pub create_committed_resource: usize,
    /// PC slot 29 (`ID3D12Device::CreatePlacedResource`).
    pub create_placed_resource: usize,
    /// PC slot 41 (`ID3D12Device::CreateCommandSignature`).
    pub create_command_signature: usize,
    /// PC slot 13 (`ID3D12Device::CheckFeatureSupport`), used for the
    /// `D3D12_FEATURE_D3D12_OPTIONS4` native16 probe.
    pub check_feature_support: usize,
    /// PC slot 47 (`ID3D12Device2::CreatePipelineState` stream). Added by the
    /// bridge: used by `EmuDeviceOps::create_gfx_pso` and for forwarding
    /// non-mesh pipeline-state streams unchanged.
    pub create_pipeline_state: usize,
    /// PC slot 12 (`ID3D12Device::CreateCommandList`). Captured by the host
    /// device layer for console list creation/reference; not used by the
    /// bridge callbacks directly.
    pub create_command_list: usize,
}

#[derive(Clone, Copy)]
struct RegisteredDevice {
    slots: DeviceSlots,
    ops: EmuDeviceOps,
}

fn devices() -> &'static RwLock<HashMap<usize, RegisteredDevice>> {
    static DEVICES: OnceLock<RwLock<HashMap<usize, RegisteredDevice>>> = OnceLock::new();
    DEVICES.get_or_init(|| RwLock::new(HashMap::new()))
}

fn list_devices() -> &'static RwLock<HashMap<usize, usize>> {
    static LISTS: OnceLock<RwLock<HashMap<usize, usize>>> = OnceLock::new();
    LISTS.get_or_init(|| RwLock::new(HashMap::new()))
}

thread_local! {
    /// Depth of in-process calls into the `mh-emu` engine. The engine creates
    /// its internal submission/TopologyCache fences through the device vtable
    /// slot 36 and expects real PC `ID3D12Fence*` objects; the device hook
    /// returns raw PC fences while this counter is non-zero.
    static ENGINE_CALL_DEPTH: Cell<u32> = const { Cell::new(0) };
}

struct EngineCallGuard;

impl EngineCallGuard {
    fn enter() -> Self {
        ENGINE_CALL_DEPTH.with(|depth| depth.set(depth.get().saturating_add(1)));
        Self
    }
}

impl Drop for EngineCallGuard {
    fn drop(&mut self) {
        ENGINE_CALL_DEPTH.with(|depth| depth.set(depth.get().saturating_sub(1)));
    }
}

fn with_engine<T>(f: impl FnOnce() -> T) -> T {
    let _guard = EngineCallGuard::enter();
    f()
}

/// True while the current thread is inside an `mh-emu` engine call (its
/// internal `CreateFence` calls must receive real PC fence objects).
pub(crate) fn engine_fence_creation_active() -> bool {
    ENGINE_CALL_DEPTH.with(|depth| depth.get() > 0)
}

fn slots_for(dev: *mut c_void) -> Option<DeviceSlots> {
    if dev.is_null() {
        return None;
    }
    let g = devices().read().ok()?;
    g.get(&(dev as usize)).map(|r| r.slots)
}

#[inline]
unsafe fn fn_from_addr<T: Copy>(addr: usize) -> Option<T> {
    if addr == 0 {
        return None;
    }
    debug_assert_eq!(size_of::<T>(), size_of::<usize>());
    // SAFETY: Caller guarantees `addr` is a valid function pointer for `T`;
    // every COM method pointer has the size of `usize` on this target.
    Some(unsafe { core::mem::transmute_copy::<usize, T>(&addr) })
}

/// Releases one owning COM reference through `IUnknown::Release`.
unsafe fn release_raw(ptr: *mut c_void) {
    if ptr.is_null() {
        return;
    }
    // SAFETY: `ptr` is a live COM object whose first word is its vtable.
    let vtbl = unsafe { *(ptr as *const *const IUnknownVtbl) };
    if !vtbl.is_null() {
        // SAFETY: `vtbl` starts with `IUnknownVtbl`; Release is slot 2.
        unsafe { ((*vtbl).release)(ptr as *mut IUnknown) };
    }
}

/// Adds one owning COM reference through `IUnknown::AddRef`.
// SAFETY: `ptr` is null or a live COM object whose first word is its vtable.
unsafe fn add_ref_raw(ptr: *mut c_void) {
    if ptr.is_null() {
        return;
    }
    // SAFETY: `ptr` is a live COM object whose first word is its vtable.
    let vtbl = unsafe { *(ptr as *const *const IUnknownVtbl) };
    if !vtbl.is_null() {
        // SAFETY: `vtbl` starts with `IUnknownVtbl`; AddRef is slot 1.
        unsafe { ((*vtbl).add_ref)(ptr as *mut IUnknown) };
    }
}

/// One-time API registration for `atole-mh` root signature helpers (call at
/// host init once the real `d3d12.dll` exports have been resolved).
pub fn init_api(real: &RealD3D12) {
    atole_mh::set_root_sig_api(
        real.serialize_versioned_root_signature,
        real.create_versioned_rs_deserializer,
    );
    logging::info(format_args!(
        "stage=mesh_bridge_api_init serialize={} deserialize={}",
        u8::from(real.serialize_versioned_root_signature.is_some()),
        u8::from(real.create_versioned_rs_deserializer.is_some())
    ));
}

/// `D3D12_FEATURE_D3D12_OPTIONS4` per Windows SDK 10.0.26100. The ported
/// `mh-d3d12-raw` constant says 18 (`D3D12_OPTIONS2`), so query the SDK value
/// with the matching 12-byte `D3D12FeatureDataD3D12Options4` struct.
const FEATURE_D3D12_OPTIONS4: u32 = 23;

fn probe_native16(dev: *mut c_void, slots: &DeviceSlots) -> bool {
    // SAFETY: `slots.check_feature_support` is a captured PC device slot
    // address (or zero, handled by `fn_from_addr`).
    let Some(check) = (unsafe { fn_from_addr::<FnCheckFeatureSupport>(slots.check_feature_support) })
    else {
        return false;
    };
    let mut o4 = D3D12FeatureDataD3D12Options4::default();
    // SAFETY: `dev` is a live `ID3D12Device*` and `o4` is a writable
    // `D3D12_FEATURE_DATA_D3D12_OPTIONS4` buffer of the stated size.
    let hr = unsafe {
        check(
            dev,
            FEATURE_D3D12_OPTIONS4,
            &mut o4 as *mut D3D12FeatureDataD3D12Options4 as *mut c_void,
            size_of::<D3D12FeatureDataD3D12Options4>() as u32,
        )
    };
    hr >= 0 && o4.native_16bit_shader_ops_supported != 0
}

fn ops_from_slots(slots: &DeviceSlots) -> EmuDeviceOps {
    EmuDeviceOps {
        create_compute_pso: if slots.create_compute_pso != 0 {
            Some(emu_create_compute_pso)
        } else {
            None
        },
        create_gfx_pso: if slots.create_pipeline_state != 0 {
            Some(emu_create_gfx_pso)
        } else {
            None
        },
        create_buffer: if slots.create_committed_resource != 0 {
            Some(emu_create_buffer)
        } else {
            None
        },
        create_root_signature: if slots.create_root_signature != 0 {
            Some(emu_create_root_signature)
        } else {
            None
        },
        create_command_signature: if slots.create_command_signature != 0 {
            Some(emu_create_command_signature)
        } else {
            None
        },
    }
}

/// Registers a real PC device: stores its original slots and emulation ops,
/// initializes `atole-mh` per-device caches and probes OPTIONS4 native16.
///
/// # Safety
/// `dev` must be a live `ID3D12Device*`; every non-zero address in `slots`
/// must be the original (unhooked) PC method implementation for that device.
pub unsafe fn register_device(dev: *mut c_void, slots: DeviceSlots) {
    if dev.is_null() {
        return;
    }
    let ops = ops_from_slots(&slots);
    if let Ok(mut g) = devices().write() {
        g.insert(dev as usize, RegisteredDevice { slots, ops });
    }
    LAST_DEVICE.store(dev as usize, Ordering::Release);
    // SAFETY: Caller guarantees `dev` is a live `ID3D12Device*`.
    with_engine(|| unsafe { atole_mh::on_device_created(dev as *mut ID3D12Device) });
    let native16 = probe_native16(dev, &slots);
    with_engine(|| atole_mh::set_device_native16(dev as *mut ID3D12Device, native16));
    logging::info(format_args!(
        "stage=mesh_bridge_device_register dev=0x{:x} native16={} create_root_sig=0x{:x} create_cmd_sig=0x{:x} create_pso_stream=0x{:x} create_committed=0x{:x} check_features=0x{:x}",
        dev as usize,
        u8::from(native16),
        slots.create_root_signature,
        slots.create_command_signature,
        slots.create_pipeline_state,
        slots.create_committed_resource,
        slots.check_feature_support
    ));
}

/// Unregisters a device and clears all per-device bridge and `atole-mh` state.
///
/// # Safety
/// `dev` must be the same live pointer (or stale key) previously passed to
/// [`register_device`]; it is only used as a map key.
pub unsafe fn unregister_device(dev: *mut c_void) {
    if dev.is_null() {
        return;
    }
    let key = dev as usize;
    if let Ok(mut g) = devices().write() {
        g.remove(&key);
    }
    if let Ok(mut l) = list_devices().write() {
        l.retain(|_, &mut v| v != key);
    }
    let _ = LAST_DEVICE.compare_exchange(key, 0, Ordering::AcqRel, Ordering::Acquire);
    with_engine(|| atole_mh::on_device_destroyed(dev));
}

/// Returns the [`EmuDeviceOps`] callbacks for a registered device. Unregistered
/// devices receive an all-`None` table (fail-closed).
pub fn device_ops_for(dev: *mut c_void) -> EmuDeviceOps {
    if dev.is_null() {
        return EmuDeviceOps::default();
    }
    devices()
        .read()
        .ok()
        .and_then(|g| g.get(&(dev as usize)).map(|r| r.ops))
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// EmuDeviceOps callbacks (forward to captured original PC slots)
// ---------------------------------------------------------------------------

// SAFETY: `dev` is a live `ID3D12Device*`; `desc`/`riid`/`out` obey the
// D3D12 `CreateComputePipelineState` contract; the slot is unhooked.
unsafe extern "system" fn emu_create_compute_pso(
    dev: *mut ID3D12Device,
    desc: *const D3D12ComputePipelineStateDesc,
    riid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    let Some(slots) = slots_for(dev as *mut c_void) else {
        return E_FAIL;
    };
    // SAFETY: Stored slot is the original `CreateComputePipelineState` code.
    let Some(orig) = (unsafe { fn_from_addr::<FnCreateComputePsoRaw>(slots.create_compute_pso) })
    else {
        return E_FAIL;
    };
    // SAFETY: Forward exact caller arguments to the unhooked original.
    unsafe { orig(dev as *mut c_void, desc as *const c_void, riid, out) }
}

// SAFETY: `dev` is a live `ID3D12Device2*`; `desc`/`riid`/`out` obey the
// D3D12 `CreatePipelineState` contract; the slot is unhooked.
unsafe extern "system" fn emu_create_gfx_pso(
    dev: *mut ID3D12Device2,
    desc: *const D3D12PipelineStateStreamDesc,
    riid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    let Some(slots) = slots_for(dev as *mut c_void) else {
        return E_FAIL;
    };
    // SAFETY: Stored slot 47 is the original `CreatePipelineState` code.
    let Some(orig) = (unsafe { fn_from_addr::<FnCreatePipelineStateRaw>(slots.create_pipeline_state) })
    else {
        return E_FAIL;
    };
    // SAFETY: Forward exact caller arguments to the unhooked original.
    unsafe { orig(dev as *mut c_void, desc, riid, out) }
}

// SAFETY: `dev` is a live `ID3D12Device*`; the arguments follow the
// `FnCreateBuffer` contract; the slot is unhooked.
unsafe extern "system" fn emu_create_buffer(
    dev: *mut ID3D12Device,
    heap_type: D3D12HeapType,
    size: u64,
    flags: D3D12ResourceFlags,
    initial_state: D3D12ResourceStates,
    out: *mut *mut ID3D12Resource,
) -> HRESULT {
    let Some(slots) = slots_for(dev as *mut c_void) else {
        return E_FAIL;
    };
    // SAFETY: Stored slot 27 is the original `CreateCommittedResource` code.
    let Some(orig) =
        (unsafe { fn_from_addr::<FnCreateCommittedResourceRaw>(slots.create_committed_resource) })
    else {
        return E_FAIL;
    };
    let hp = D3D12HeapProperties {
        typ: heap_type,
        ..Default::default()
    };
    let rd = D3D12ResourceDesc {
        dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        alignment: 64 * 1024,
        width: size,
        height: 1,
        depth_or_array_size: 1,
        mip_levels: 1,
        format: DXGI_FORMAT_UNKNOWN,
        sample_desc: DxgiSampleDesc {
            count: 1,
            quality: 0,
        },
        layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        flags,
    };
    // SAFETY: `hp` and `rd` are initialized stack structs alive across the
    // synchronous call; forwards to the unhooked original slot.
    unsafe {
        orig(
            dev as *mut c_void,
            &hp,
            D3D12_HEAP_FLAG_NONE,
            &rd,
            initial_state,
            ptr::null(),
            &IID_ID3D12_RESOURCE,
            out as *mut *mut c_void,
        )
    }
}

// SAFETY: `dev` is a live `ID3D12Device*`; `blob`/`blob_len`/`riid`/`out`
// obey the `CreateRootSignature` contract; the slot is unhooked.
unsafe extern "system" fn emu_create_root_signature(
    dev: *mut ID3D12Device,
    node_mask: u32,
    blob: *const c_void,
    blob_len: usize,
    riid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    let Some(slots) = slots_for(dev as *mut c_void) else {
        return E_FAIL;
    };
    // SAFETY: Stored slot 16 is the original `CreateRootSignature` code.
    let Some(orig) = (unsafe { fn_from_addr::<FnCreateRootSignatureRaw>(slots.create_root_signature) })
    else {
        return E_FAIL;
    };
    // SAFETY: Forward exact caller arguments to the unhooked original.
    unsafe { orig(dev as *mut c_void, node_mask, blob, blob_len, riid, out) }
}

// SAFETY: `dev` is a live `ID3D12Device*`; `desc`/`root_sig`/`riid`/`out`
// obey the `CreateCommandSignature` contract; the slot is unhooked.
unsafe extern "system" fn emu_create_command_signature(
    dev: *mut ID3D12Device,
    desc: *const D3D12CommandSignatureDesc,
    root_sig: *mut ID3D12RootSignature,
    riid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    let Some(slots) = slots_for(dev as *mut c_void) else {
        return E_FAIL;
    };
    // SAFETY: Stored slot 41 is the original `CreateCommandSignature` code.
    let Some(orig) =
        (unsafe { fn_from_addr::<FnCreateCommandSignatureRaw>(slots.create_command_signature) })
    else {
        return E_FAIL;
    };
    // SAFETY: Forward exact caller arguments to the unhooked original.
    unsafe { orig(dev as *mut c_void, desc, root_sig as *mut c_void, riid, out) }
}

// ---------------------------------------------------------------------------
// Root signature hook
// ---------------------------------------------------------------------------

/// PC device slot 16 hook: forwards `CreateRootSignature`, retries with
/// `build_host_root_signature_blob` on failure, creates the auxiliary
/// `space 999` gfx/compute variants and registers everything with
/// `atole-mh`.
///
/// # Safety
/// `dev` must be a live `ID3D12Device*`; `blob`, `blob_len`, `riid` and `out`
/// must follow the D3D12 `CreateRootSignature` contract.
pub unsafe fn handle_create_root_signature(
    dev: *mut c_void,
    node_mask: u32,
    blob: *const c_void,
    blob_len: usize,
    riid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    let Some(slots) = slots_for(dev) else {
        return E_FAIL;
    };
    // SAFETY: `dev` is a live device and slot 16 is the unhooked original.
    let Some(orig) = (unsafe { fn_from_addr::<FnCreateRootSignatureRaw>(slots.create_root_signature) })
    else {
        return E_FAIL;
    };
    // SAFETY: Caller guarantees the `CreateRootSignature` pointer contract;
    // `orig` is the unhooked original slot 16 implementation.
    let orig_hr = unsafe { orig(dev, node_mask, blob, blob_len, riid, out) };
    let slice: &[u8] = if !blob.is_null() && blob_len > 0 {
        // SAFETY: Caller guarantees `blob` is readable for `blob_len` bytes.
        unsafe { core::slice::from_raw_parts(blob as *const u8, blob_len) }
    } else {
        &[]
    };

    let mut hr = orig_hr;
    let mut rs_host: *mut c_void = ptr::null_mut();
    let mut host_retry = false;
    if orig_hr >= 0 {
        if !out.is_null() {
            // SAFETY: Original succeeded and `out` is a writable output cell.
            rs_host = unsafe { *out };
        }
        if rs_host.is_null() {
            return hr;
        }
    } else {
        if slice.is_empty() {
            return orig_hr;
        }
        let Some(host_blob) = atole_mh::build_host_root_signature_blob(slice) else {
            return orig_hr;
        };
        if host_blob.is_empty() {
            return orig_hr;
        }
        // SAFETY: `host_blob` is alive across the synchronous call and `orig`
        // is the unhooked original; exact caller args except the blob.
        let retry_hr = unsafe {
            orig(
                dev,
                node_mask,
                host_blob.as_ptr() as *const c_void,
                host_blob.len(),
                riid,
                out,
            )
        };
        if retry_hr < 0 || out.is_null() {
            return orig_hr;
        }
        // SAFETY: Retry succeeded and `out` is a non-null output cell.
        rs_host = unsafe { *out };
        if rs_host.is_null() {
            return orig_hr;
        }
        hr = retry_hr;
        host_retry = true;
    }

    let Some(info) = (unsafe {
        register_root_signature_impl(dev, orig, rs_host, node_mask, slice)
    }) else {
        logging::info(format_args!(
            "stage=mesh_root_sig registered=0 node_mask={} hr=0x{:08x} cause=no_variants host_retry={}",
            node_mask,
            hr as u32,
            u8::from(host_retry)
        ));
        return hr;
    };
    let registered = ROOT_SIGS_REGISTERED.fetch_add(1, Ordering::Relaxed) + 1;
    if registered <= 8 || registered.is_multiple_of(256) {
        logging::info(format_args!(
            "stage=mesh_root_sig registered=1 node_mask={} params={} gfx_aux={} compute_aux={} host_retry={} source=title hr=0x{:08x} count={registered}",
            node_mask,
            info.num_params,
            u8::from(info.gfx_aux),
            u8::from(info.compute_aux),
            u8::from(host_retry),
            hr as u32
        ));
    }
    hr
}

/// Builds the auxiliary `space 999` variants and registers `host_rs` with
/// `atole-mh`. Mirrors `mh-proxy`: even when no rewrite is possible, the
/// original root signature is registered with variants disabled so emulated
/// Mesh PSOs still resolve `get_rs_info`.
///
/// # Safety
/// `dev` must be a live device, `orig` the unhooked `CreateRootSignature`
/// slot, `host_rs` a live root signature, and `blob` readable for its length.
unsafe fn register_root_signature_impl(
    dev: *mut c_void,
    orig: FnCreateRootSignatureRaw,
    host_rs: *mut c_void,
    node_mask: u32,
    blob: &[u8],
) -> Option<RegisteredRootSigInfo> {
    if host_rs.is_null() || blob.len() < 16 {
        return None;
    }
    let rw = std::panic::catch_unwind(AssertUnwindSafe(|| {
        atole_mh::build_root_signature_variants(blob, false)
    }))
    .ok()
    .flatten();
    let plan = rw.as_ref().map(aux_variant_plan).unwrap_or_default();
    let default_rw = atole_mh::RootSigRewrite::default();
    let rw_used = if plan.gfx {
        rw.as_ref().unwrap_or(&default_rw)
    } else {
        &default_rw
    };
    let mut gfx_aux: *mut c_void = ptr::null_mut();
    let mut compute_aux: *mut c_void = ptr::null_mut();
    if plan.gfx {
        // SAFETY: `orig` is the unhooked original and the rewrite blobs are
        // alive across the synchronous auxiliary creations.
        gfx_aux = unsafe { create_aux_root_signature(orig, dev, node_mask, &rw_used.gfx_blob) };
        if plan.compute {
            // SAFETY: same as above for the compute variant blob.
            compute_aux =
                unsafe { create_aux_root_signature(orig, dev, node_mask, &rw_used.compute_blob) };
        }
    }
    let mut transferred = false;
    let _ = std::panic::catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `host_rs` is a live root signature; `blob` is the original
        // game blob; aux pointers own one reference each (or are null) and
        // ownership transfers to the registry.
        unsafe {
            atole_mh::register_root_signature_ext(
                host_rs as *mut ID3D12RootSignature,
                node_mask,
                blob,
                rw_used,
                gfx_aux as *mut ID3D12RootSignature,
                compute_aux as *mut ID3D12RootSignature,
            );
        }
        transferred = true;
    }));
    if !transferred {
        // SAFETY: Each non-null pointer is an owning root-signature reference
        // created above and not yet transferred.
        unsafe {
            release_raw(gfx_aux);
            release_raw(compute_aux);
        }
        return None;
    }
    Some(RegisteredRootSigInfo {
        num_params: rw.as_ref().map_or(0, |r| r.num_params),
        gfx_aux: !gfx_aux.is_null(),
        compute_aux: !compute_aux.is_null(),
    })
}

#[derive(Clone, Copy, Default)]
struct RegisteredRootSigInfo {
    num_params: u32,
    gfx_aux: bool,
    compute_aux: bool,
}

/// Registers a host root signature created by `atole-core` (`d3d12_host`
/// serialized stage plan) with `atole-mh`, including the `space 999` GFX and
/// compute auxiliary variants, without altering the title-facing console
/// contract.
///
/// # Safety
/// `dev` must be a registered live device and `host_rs` a live
/// `ID3D12RootSignature*` for it.
pub unsafe fn register_host_root_signature(
    dev: *mut c_void,
    host_rs: *mut c_void,
    blob: &[u8],
) -> bool {
    let Some(slots) = slots_for(dev) else {
        return false;
    };
    let Some(orig) = (unsafe { fn_from_addr::<FnCreateRootSignatureRaw>(slots.create_root_signature) })
    else {
        return false;
    };
    // SAFETY: Caller guarantees `dev`/`host_rs` are live and `blob` readable.
    let Some(info) = (unsafe { register_root_signature_impl(dev, orig, host_rs, 0, blob) }) else {
        return false;
    };
    let registered = ROOT_SIGS_REGISTERED.fetch_add(1, Ordering::Relaxed) + 1;
    if registered <= 8 || registered.is_multiple_of(256) {
        logging::info(format_args!(
            "stage=mesh_root_sig registered=1 node_mask=0 params={} gfx_aux={} compute_aux={} host_retry=false source=host_plan count={registered}",
            info.num_params,
            u8::from(info.gfx_aux),
            u8::from(info.compute_aux)
        ));
    }
    true
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct AuxVariantPlan {
    gfx: bool,
    compute: bool,
}

fn aux_variant_plan(rw: &atole_mh::RootSigRewrite) -> AuxVariantPlan {
    if rw.rewrite_gfx && !rw.gfx_blob.is_empty() {
        AuxVariantPlan {
            gfx: true,
            compute: !rw.compute_blob.is_empty(),
        }
    } else {
        AuxVariantPlan::default()
    }
}

// SAFETY: `orig` is the unhooked slot 16 implementation and `blob` is readable.
unsafe fn create_aux_root_signature(
    orig: FnCreateRootSignatureRaw,
    dev: *mut c_void,
    node_mask: u32,
    blob: &[u8],
) -> *mut c_void {
    let mut aux: *mut c_void = ptr::null_mut();
    // SAFETY: `blob` is alive across the call; aux must use the root
    // signature IID, never the caller's `riid`.
    let hr = unsafe {
        orig(
            dev,
            node_mask,
            blob.as_ptr() as *const c_void,
            blob.len(),
            &IID_ID3D12_ROOT_SIGNATURE,
            &mut aux,
        )
    };
    if hr < 0 || aux.is_null() {
        if !aux.is_null() {
            // SAFETY: Failed creation still returned an owning COM reference.
            unsafe { release_raw(aux) };
        }
        return ptr::null_mut();
    }
    if aux.is_null() {
        return ptr::null_mut();
    }
    aux
}

// ---------------------------------------------------------------------------
// Command signature hook
// ---------------------------------------------------------------------------

// SAFETY: Caller guarantees `desc` is readable for `num_argument_descs` <= 64
// entries when non-null.
unsafe fn desc_has_dispatch_mesh(desc: *const D3D12CommandSignatureDesc) -> bool {
    if desc.is_null() {
        return false;
    }
    // SAFETY: Caller passes a readable `D3D12CommandSignatureDesc*`.
    let d = unsafe { &*desc };
    if d.p_argument_descs.is_null()
        || d.num_argument_descs == 0
        || d.num_argument_descs > atole_mh::scratch::MAX_COMMAND_SIGNATURE_ARGS
    {
        return false;
    }
    // SAFETY: `num_argument_descs` is bounded to 1..=64 and the array is
    // readable per the CreateCommandSignature contract.
    let args = unsafe { core::slice::from_raw_parts(d.p_argument_descs, d.num_argument_descs as usize) };
    args.iter()
        .any(|a| a.typ == D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH_MESH)
}

/// PC device slot 41 hook: detects `DISPATCH_MESH` argument descriptors,
/// forwards the original `CreateCommandSignature`, retries with
/// `DISPATCH_MESH` rewritten to `DISPATCH` on failure (stand-in key), and
/// registers the signature with `atole-mh`.
///
/// # Safety
/// `dev` must be a live `ID3D12Device*`; `desc`, `root_sig`, `riid` and `out`
/// must follow the D3D12 `CreateCommandSignature` contract.
pub unsafe fn handle_create_command_signature(
    dev: *mut c_void,
    desc: *const D3D12CommandSignatureDesc,
    root_sig: *mut c_void,
    riid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    let Some(slots) = slots_for(dev) else {
        return E_FAIL;
    };
    // SAFETY: Stored slot 41 is the original `CreateCommandSignature` code.
    let Some(orig) =
        (unsafe { fn_from_addr::<FnCreateCommandSignatureRaw>(slots.create_command_signature) })
    else {
        return E_FAIL;
    };
    // SAFETY: Caller guarantees `desc` validity per the COM contract.
    let has_mesh = unsafe { desc_has_dispatch_mesh(desc) };
    let trace = std::env::var_os("ATOLE_TRACE_MESH_HOOKS").is_some_and(|v| v != "0" && !v.is_empty());
    // Console-only "single dispatch" argument type (105) has the same 12-byte
    // record as a plain DISPATCH (three group counts) and is not a PC type.
    const CONSOLE_INDIRECT_DISPATCH_SINGLE: u32 = 105;
    let mut call_desc = unsafe { desc.as_ref() }.copied();
    let mut normalized: Vec<D3D12IndirectArgumentDesc> = Vec::new();
    if let Some(d) = call_desc.as_mut() {
        if !d.p_argument_descs.is_null()
            && d.num_argument_descs > 0
            && d.num_argument_descs <= atole_mh::scratch::MAX_COMMAND_SIGNATURE_ARGS
        {
            // SAFETY: bounded count and readable array per the COM contract.
            let args = unsafe {
                core::slice::from_raw_parts(d.p_argument_descs, d.num_argument_descs as usize)
            };
            if args
                .iter()
                .any(|a| a.typ == CONSOLE_INDIRECT_DISPATCH_SINGLE)
            {
                normalized.extend(args.iter().copied().map(|mut a| {
                    if a.typ == CONSOLE_INDIRECT_DISPATCH_SINGLE {
                        a.typ = D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH;
                    }
                    a
                }));
                d.p_argument_descs = normalized.as_ptr();
            }
        }
    }
    let call_ptr = call_desc
        .as_ref()
        .map_or(desc, std::ptr::from_ref);
    if has_mesh || trace {
        let words = call_desc.as_ref().map(|d| {
            let first = if d.p_argument_descs.is_null() || d.num_argument_descs == 0 {
                None
            } else {
                // SAFETY: each PC indirect argument description is 16 bytes
                // (type + union); log its four raw dwords.
                Some(unsafe { (d.p_argument_descs as *const [u32; 4]).read() })
            };
            (d.byte_stride, d.num_argument_descs, d.node_mask, first)
        });
        logging::info(format_args!(
            "stage=command_signature_call has_mesh={has_mesh} desc={words:?}"
        ));
    }
    // SAFETY: Forward sanitized/exact caller arguments to the unhooked original.
    let mut hr = unsafe { orig(dev, call_ptr, root_sig, riid, out) };
    if has_mesh && hr < 0 {
        // Mirror mh-proxy v0.10.9: the runtime may reject `DISPATCH_MESH` on
        // GPUs without mesh shaders. Retry with the same stride/layout/root
        // signature but `DISPATCH_MESH` replaced by `DISPATCH` (stand-in key).
        if let Some(d) = call_desc.as_ref() {
            let count = d.num_argument_descs as usize;
            // SAFETY: `num_argument_descs` entries are readable per contract.
            let args = unsafe { core::slice::from_raw_parts(d.p_argument_descs, count) };
            let mut standin: Vec<D3D12IndirectArgumentDesc> = args.to_vec();
            for a in &mut standin {
                if a.typ == D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH_MESH {
                    a.typ = D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH;
                }
            }
            let d2 = D3D12CommandSignatureDesc {
                p_argument_descs: standin.as_ptr(),
                ..*d
            };
            // SAFETY: `standin`/`d2` stay alive across the synchronous call.
            let hr2 = unsafe { orig(dev, &d2, root_sig, riid, out) };
            logging::warn(format_args!(
                "stage=mesh_command_signature_retry hr=0x{:08x} retry_hr=0x{:08x}",
                hr as u32, hr2 as u32
            ));
            if hr2 >= 0 {
                hr = hr2;
            }
        }
    }
    let succeeded = hr >= 0;
    if !succeeded || trace {
        logging::info(format_args!(
            "stage=command_signature_result hr=0x{:08x} has_mesh={has_mesh} out=0x{:x}",
            hr as u32,
            if out.is_null() { 0 } else { (unsafe { *out }) as usize }
        ));
    }
    let sig: *mut c_void = if succeeded && !out.is_null() {
        // SAFETY: Succeeded and `out` is a non-null writable output cell.
        unsafe { *out }
    } else {
        ptr::null_mut()
    };
    let mesh_registered = has_mesh && succeeded;
    // SAFETY: `sig` is null or the successfully created signature; `call_ptr`
    // (the console-normalized description) and `root_sig` obey the contract.
    unsafe {
        atole_mh::register_command_signature(sig, call_ptr, root_sig, mesh_registered);
    }
    if mesh_registered && !sig.is_null() {
        COMMAND_SIGNATURES_REGISTERED.fetch_add(1, Ordering::Relaxed);
    }
    if has_mesh {
        logging::info(format_args!(
            "stage=mesh_command_signature mesh=1 registered={} hr=0x{:08x} sig=0x{:x}",
            u8::from(mesh_registered && !sig.is_null()),
            hr as u32,
            sig as usize
        ));
    }
    hr
}

// ---------------------------------------------------------------------------
// Pipeline state hook
// ---------------------------------------------------------------------------

fn stream_view_has_ms(sv: &atole_mh::StreamView) -> bool {
    sv.ok && sv.find(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_MS).is_some()
}

/// Copies a parsed PC pipeline stream when its primitive-topology subobject
/// carries a console-only value (19 rectangles / 32 quads) so every forwarding
/// path (mesh and non-mesh) sees a PC topology type. Returns `None` when the
/// stream is malformed or already PC-valid.
fn sanitize_stream_topology(desc: *const D3D12PipelineStateStreamDesc) -> Option<Vec<u64>> {
    if desc.is_null() {
        return None;
    }
    // SAFETY: `desc` is non-null and the bridge contract guarantees its stream
    // bytes are readable for `size_in_bytes`.
    let sv = unsafe { atole_mh::StreamView::parse(desc) };
    if !sv.ok {
        return None;
    }
    let mut changed = false;
    let mut words: Vec<u64> = Vec::new();
    for it in &sv.items {
        // SAFETY: `StreamView` validated `it.ptr..it.ptr+it.size` lies inside
        // the live caller stream.
        let raw = unsafe { std::slice::from_raw_parts(it.ptr, it.size) };
        if it.typ == D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PRIMITIVE_TOPOLOGY {
            let mut sub = raw.to_vec();
            if crate::d3d12_host::rewrite_console_topology_subobject(&mut sub) {
                for chunk in sub.as_chunks::<8>().0 {
                    words.push(u64::from_le_bytes(*chunk));
                }
                changed = true;
                continue;
            }
        }
        let (chunks, rest) = raw.as_chunks::<8>();
        if !rest.is_empty() {
            return None;
        }
        for chunk in chunks {
            words.push(u64::from_le_bytes(*chunk));
        }
    }
    changed.then_some(words)
}

/// Console stream subobject size table (`refs/vodka/crates/larp-gpu/src/pipeline.rs`
/// `subobject`): identical to PC for kinds 0..=22, with amplification/mesh at
/// console kinds 23/24 (PC 24/25).
fn console_subobj_size(kind: u32) -> usize {
    match kind {
        0 => 16,
        1..=6 => 24,
        7 | 15 => 40,
        8 => 336,
        9 | 13 | 14 | 16 | 18 | 20 => 8,
        10 => 48,
        11 => 56,
        12 | 19 => 24,
        17 => 16,
        21 => 64,
        22 => 32,
        23 | 24 => 24,
        _ => 0,
    }
}

fn describe_console_stream(desc: *const D3D12PipelineStateStreamDesc) -> String {
    let Some(d) = (unsafe { desc.as_ref() }) else {
        return "desc=null".to_owned();
    };
    if d.p_pipeline_state_subobject_stream.is_null() || d.size_in_bytes == 0 {
        return format!("size=0x{:x} stream=null", d.size_in_bytes);
    }
    let base = d.p_pipeline_state_subobject_stream as *const u8;
    let mut off = 0usize;
    let mut parts = Vec::new();
    while off + 4 <= d.size_in_bytes && parts.len() < 64 {
        let kind = unsafe { base.add(off).cast::<u32>().read_unaligned() };
        let size = console_subobj_size(kind);
        if size == 0 || off + size > d.size_in_bytes {
            parts.push(format!("{kind}?@0x{off:x}"));
            break;
        }
        if matches!(kind, 1..=6 | 23 | 24) && size >= 24 {
            let ptr = unsafe { base.add(off + 8).cast::<*const u8>().read_unaligned() };
            let len = unsafe { base.add(off + 16).cast::<usize>().read_unaligned() };
            parts.push(format!("{kind}(0x{size:x},bc={len}@0x{:x})", ptr as usize));
        } else {
            parts.push(format!("{kind}(0x{size:x})"));
        }
        off += size;
    }
    format!("size=0x{:x} off=0x{off:x} items=[{}]", d.size_in_bytes, parts.join(","))
}

fn hr_cause(hr: HRESULT) -> &'static str {
    if hr >= 0 {
        "ok"
    } else if hr == E_INVALIDARG {
        "invalidarg"
    } else if hr == E_OUTOFMEMORY {
        "outofmemory"
    } else if hr == E_NOTIMPL {
        "notimpl"
    } else if hr == E_FAIL {
        "fail"
    } else {
        "hresult"
    }
}

/// PC device slot 47 (and console slot 86) hook: parses the pipeline-state
/// stream, routes `MS` subobject streams to
/// `atole_mh::handle_create_mesh_pipeline_state` and forwards everything else
/// to the original PC `CreatePipelineState`.
///
/// # Safety
/// `dev` must be a live `ID3D12Device2*`; `desc`, `riid` and `out` must
/// follow the D3D12 `CreatePipelineState` contract.
pub unsafe fn handle_create_pipeline_state(
    dev: *mut c_void,
    desc: *const D3D12PipelineStateStreamDesc,
    riid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    if dev.is_null() {
        return E_INVALIDARG;
    }
    let sanitized_words = sanitize_stream_topology(desc);
    let stream_desc = sanitized_words
        .as_ref()
        .map(|words| D3D12PipelineStateStreamDesc {
            size_in_bytes: words.len() * 8,
            p_pipeline_state_subobject_stream: words.as_ptr() as *mut c_void,
        });
    let effective_desc: *const D3D12PipelineStateStreamDesc =
        stream_desc.as_ref().map_or(desc, std::ptr::from_ref);
    let trace = std::env::var_os("ATOLE_TRACE_MESH_HOOKS").is_some_and(|v| v != "0" && !v.is_empty());
    if trace {
        logging::info(format_args!(
            "stage=pso_stream_in {}",
            describe_console_stream(effective_desc)
        ));
    }
    // SAFETY: Caller guarantees `effective_desc` is readable when non-null;
    // `parse` handles a null or malformed stream by returning `ok == false`.
    let sv = unsafe { atole_mh::StreamView::parse(effective_desc) };
    if stream_view_has_ms(&sv) {
        let ops = device_ops_for(dev);
        // SAFETY: `dev` is a live device, `sv` keeps the caller stream alive,
        // and `ops` holds unhooked originals for the registered device.
        let hr = with_engine(|| unsafe {
            atole_mh::handle_create_mesh_pipeline_state(
                dev as *mut ID3D12Device2,
                &sv,
                riid,
                out,
                &ops,
            )
        });
        if hr >= 0 {
            let created = MESH_PSO_CREATED.fetch_add(1, Ordering::Relaxed) + 1;
            if created <= 4 || created.is_multiple_of(1024) {
                logging::info(format_args!(
                    "stage=mesh_pso_created hr=0x{:08x} cause={} subobjects={} count={created}",
                    hr as u32,
                    hr_cause(hr),
                    sv.describe_subobjects()
                ));
            }
        } else {
            MESH_PSO_FAILED.fetch_add(1, Ordering::Relaxed);
            logging::warn(format_args!(
                "stage=mesh_pso_failed hr=0x{:08x} cause={} subobjects={}",
                hr as u32,
                hr_cause(hr),
                sv.describe_subobjects()
            ));
        }
        return hr;
    }
    let Some(slots) = slots_for(dev) else {
        logging::warn(format_args!(
            "stage=mesh_pso_forward_unavailable dev=0x{:x} reason=unregistered",
            dev as usize
        ));
        return E_FAIL;
    };
    // SAFETY: Stored slot 47 is the original `CreatePipelineState` code.
    let Some(orig) = (unsafe { fn_from_addr::<FnCreatePipelineStateRaw>(slots.create_pipeline_state) })
    else {
        return E_FAIL;
    };
    // SAFETY: Non-mesh stream forwarded unchanged to the unhooked original.
    let hr = unsafe { orig(dev, effective_desc, riid, out) };
    let trace = std::env::var_os("ATOLE_TRACE_MESH_HOOKS").is_some_and(|v| v != "0" && !v.is_empty());
    if hr < 0 || trace {
        logging::warn(format_args!(
            "stage=mesh_pso_stream_forward hr=0x{:08x} stream_ok={} subobjects={}",
            hr as u32,
            sv.ok,
            sv.describe_subobjects()
        ));
    }
    hr
}

// ---------------------------------------------------------------------------
// Command-list lifecycle
// ---------------------------------------------------------------------------

/// Command-list `Reset` lifecycle event (`identity` is the real PC list ptr).
///
/// # Safety
/// `pc_list` must be a live PC `ID3D12GraphicsCommandList*` (or null).
pub unsafe fn on_cl_reset(pc_list: *mut c_void, initial_pso: usize) {
    if pc_list.is_null() {
        return;
    }
    atole_mh::on_cl_reset(pc_list);
    atole_mh::track::on_cmd_reset(pc_list as usize, initial_pso);
}

/// Command-list `Close` lifecycle event (state reset without touching upload
/// slot reservations).
///
/// # Safety
/// `pc_list` must be a live PC `ID3D12GraphicsCommandList*` (or null).
pub unsafe fn on_cl_close(pc_list: *mut c_void) {
    if pc_list.is_null() {
        return;
    }
    atole_mh::track::on_cmd_close(pc_list as usize);
}

/// Command-list `ClearState` lifecycle event.
///
/// # Safety
/// `pc_list` must be a live PC `ID3D12GraphicsCommandList*` (or null).
pub unsafe fn on_cl_clear_state(pc_list: *mut c_void, initial_pso: usize) {
    if pc_list.is_null() {
        return;
    }
    atole_mh::track::on_cmd_clear_state(pc_list as usize, initial_pso);
}

/// Command-list `Release`-to-zero lifecycle event: final cleanup, removal
/// from the tracking maps and list→device mapping removal.
///
/// # Safety
/// `pc_list` must have been a live PC `ID3D12GraphicsCommandList*` that is
/// now destroyed (only used as an identity key).
pub unsafe fn on_cl_destroyed(pc_list: *mut c_void) {
    if pc_list.is_null() {
        return;
    }
    atole_mh::on_cl_destroyed(pc_list);
    unregister_list_device(pc_list);
    crate::d3d12_host::forget_list_root_context(pc_list);
}

// ---------------------------------------------------------------------------
// DispatchMesh / ExecuteIndirect / ExecuteCommandLists
// ---------------------------------------------------------------------------

/// Emulates `DispatchMesh` on the real PC list. Returns `true` when the mesh
/// dispatch was emulated.
///
/// # Safety
/// `pc_list` must be a live PC `ID3D12GraphicsCommandList*`.
pub unsafe fn handle_dispatch_mesh(pc_list: *mut c_void, x: u32, y: u32, z: u32) -> bool {
    DISPATCH_MESH_TOTAL.fetch_add(1, Ordering::Relaxed);
    if pc_list.is_null() {
        DISPATCH_SKIPPED.fetch_add(1, Ordering::Relaxed);
        EMULATED_FALSE.fetch_add(1, Ordering::Relaxed);
        return false;
    }
    let ops = make_cl_ops(pc_list);
    let pso = atole_mh::track::tracked_pso(pc_list as usize);
    let pending_before = atole_mh::pending_dispatch_count(pc_list as usize);
    // SAFETY: `pc_list` is a live command list and `ops` holds its unhooked
    // originals for the duration of the synchronous emulation call.
    let (emulated, reason) = with_engine(|| unsafe {
        atole_mh::handle_dispatch_mesh_reason(
            pc_list as *mut ID3D12GraphicsCommandList6,
            x,
            y,
            z,
            &ops,
        )
    });
    let pending_after = atole_mh::pending_dispatch_count(pc_list as usize);
    if emulated {
        crate::console_list::enable_root_call_detail();
        let n = DISPATCH_EMULATED.fetch_add(1, Ordering::Relaxed) + 1;
        if atole_mh::variant::is_fast_eligible(pso) == Some(true) {
            FAST_COUNT.fetch_add(1, Ordering::Relaxed);
        } else {
            FALLBACK_COUNT.fetch_add(1, Ordering::Relaxed);
        }
        if pending_before > 0 && pending_after == 0 {
            FUSED_BATCHES.fetch_add(1, Ordering::Relaxed);
        }
        if n <= 10 || n.is_multiple_of(1024) {
            logging::info(format_args!(
                "stage=mesh_dispatch_emulated count={n} x={x} y={y} z={z}"
            ));
            if crate::d3d12_host::trace_device_removal_enabled() && n <= 10 {
                logging::warn(format_args!(
                    "stage=mesh_dispatch_state count={n} pso=0x{pso:x} fast_eligible={:?} cl_gfx={} cl_cmp={}",
                    atole_mh::variant::is_fast_eligible(pso),
                    atole_mh::track::describe_root_state(pc_list as usize, true),
                    atole_mh::track::describe_root_state(pc_list as usize, false),
                ));
            }
        }
    } else {
        let n = DISPATCH_SKIPPED.fetch_add(1, Ordering::Relaxed) + 1;
        EMULATED_FALSE.fetch_add(1, Ordering::Relaxed);
        if reason == "scratch_alloc_failed" {
            SCRATCH_ALLOC_FAILED.fetch_add(1, Ordering::Relaxed);
        }
        if n <= 10 || n.is_multiple_of(1024) {
            let game_rs = atole_mh::variant::game_rs(pso).unwrap_or(0);
            let cl_gfx_rs = atole_mh::track::tracked_root_signature(pc_list as usize, true);
            let cl_cmp_rs = atole_mh::track::tracked_root_signature(pc_list as usize, false);
            let rs_registered = game_rs != 0 && atole_mh::root_sig::get_rs_info(game_rs).is_some();
            logging::warn(format_args!(
                "stage=mesh_dispatch_skipped count={n} x={x} y={y} z={z} reason={reason} pso=0x{pso:x} emu_pso={} game_rs=0x{game_rs:x} cl_gfx_rs=0x{cl_gfx_rs:x} cl_cmp_rs=0x{cl_cmp_rs:x} rs_registered={} fast_eligible={:?}",
                atole_mh::engine::is_emu_pso(pso as *mut c_void),
                u8::from(rs_registered),
                atole_mh::variant::is_fast_eligible(pso),
            ));
        }
    }
    emulated
}

/// Runs the emulated `ExecuteIndirect` under a panic boundary. A mesh
/// signature must never degrade to `NotMesh` (which would forward to native
/// `ExecuteIndirect`), so any panic on a mesh signature becomes `Failed`.
#[cfg(test)]
fn resolve_indirect_outcome(
    is_mesh: bool,
    run: impl FnOnce() -> ExecuteIndirectOutcome,
) -> ExecuteIndirectOutcome {
    resolve_indirect_outcome_reason(is_mesh, || (run(), "none")).0
}

fn resolve_indirect_outcome_reason(
    is_mesh: bool,
    run: impl FnOnce() -> (ExecuteIndirectOutcome, &'static str),
) -> (ExecuteIndirectOutcome, &'static str) {
    match std::panic::catch_unwind(AssertUnwindSafe(run)) {
        Ok(pair) => pair,
        Err(_) => {
            let outcome = if is_mesh {
                ExecuteIndirectOutcome::Failed
            } else {
                ExecuteIndirectOutcome::NotMesh
            };
            logging::warn(format_args!(
                "stage=mesh_indirect_panic is_mesh={} outcome={:?}",
                is_mesh, outcome
            ));
            (outcome, "panic")
        }
    }
}

/// Emulates `ExecuteIndirect` when the command signature contains
/// `DISPATCH_MESH`.
///
/// # Safety
/// All COM pointers must be valid per the D3D12 `ExecuteIndirect` contract.
pub unsafe fn handle_execute_indirect(
    pc_list: *mut c_void,
    sig: *mut c_void,
    max_count: u32,
    args: *mut c_void,
    args_off: u64,
    count_buf: *mut c_void,
    count_off: u64,
) -> ExecuteIndirectOutcome {
    let is_mesh = atole_mh::is_mesh_command_signature(sig);
    if is_mesh {
        INDIRECT_MESH_TOTAL.fetch_add(1, Ordering::Relaxed);
    }
    let pso = if pc_list.is_null() {
        0
    } else {
        atole_mh::track::tracked_pso(pc_list as usize)
    };
    let pending_before = if pc_list.is_null() {
        0
    } else {
        atole_mh::pending_dispatch_count(pc_list as usize)
    };
    let (outcome, reason) = resolve_indirect_outcome_reason(is_mesh, || {
        // SAFETY: Caller guarantees all COM pointers are valid per contract;
        // the closure resolves the command list's unhooked ops lazily.
        with_engine(|| unsafe {
            atole_mh::try_handle_execute_indirect_mesh_reason(
                pc_list as *mut ID3D12GraphicsCommandList,
                sig,
                max_count,
                args as *mut ID3D12Resource,
                args_off,
                count_buf as *mut ID3D12Resource,
                count_off,
                || make_cl_ops(pc_list),
            )
        })
    });
    let pending_after = if pc_list.is_null() {
        0
    } else {
        atole_mh::pending_dispatch_count(pc_list as usize)
    };
    match outcome {
        ExecuteIndirectOutcome::Emulated => {
            INDIRECT_EMULATED.fetch_add(1, Ordering::Relaxed);
            if atole_mh::variant::is_fast_eligible(pso) == Some(true) {
                FAST_COUNT.fetch_add(1, Ordering::Relaxed);
            } else {
                FALLBACK_COUNT.fetch_add(1, Ordering::Relaxed);
            }
            if pending_before > 0 && pending_after == 0 {
                FUSED_BATCHES.fetch_add(1, Ordering::Relaxed);
            }
        }
        ExecuteIndirectOutcome::Failed => {
            INDIRECT_FAILED.fetch_add(1, Ordering::Relaxed);
            EMULATED_FALSE.fetch_add(1, Ordering::Relaxed);
            if reason == "scratch_alloc_failed" {
                SCRATCH_ALLOC_FAILED.fetch_add(1, Ordering::Relaxed);
            }
        }
        ExecuteIndirectOutcome::NotMesh => {
            INDIRECT_NOT_MESH.fetch_add(1, Ordering::Relaxed);
        }
    }
    outcome
}

// ---------------------------------------------------------------------------
// ExecuteCommandLists panic-safe TLS trampoline
// ---------------------------------------------------------------------------

type RawExecuteCommandLists =
    unsafe extern "system" fn(*mut c_void, u32, *const *mut c_void);

thread_local! {
    /// Active unhooked `ExecuteCommandLists` original for this thread.
    static EXECUTE_LISTS_ORIG: Cell<Option<usize>> = const { Cell::new(None) };
    /// Whether the real original was already invoked for this call.
    static EXECUTE_LISTS_ORIG_CALLED: Cell<bool> = const { Cell::new(false) };
}

// SAFETY: invoked only as the `orig` callback passed to atole-mh on the thread
// that armed `EXECUTE_LISTS_ORIG`; arguments obey the D3D12 contract.
unsafe extern "system" fn execute_command_lists_trampoline(
    queue: *mut ID3D12CommandQueue,
    num_lists: u32,
    lists: *const *mut ID3D12CommandList,
) {
    let Some(orig_addr) = EXECUTE_LISTS_ORIG.with(|cell| cell.get()) else {
        return;
    };
    EXECUTE_LISTS_ORIG_CALLED.with(|cell| cell.set(true));
    // SAFETY: `orig_addr` is the caller-provided unhooked original function
    // with the same ABI shape as `RawExecuteCommandLists`.
    let orig: RawExecuteCommandLists = unsafe { core::mem::transmute(orig_addr) };
    // SAFETY: arguments forwarded verbatim from the caller through atole-mh.
    unsafe { orig(queue as *mut c_void, num_lists, lists as *const *mut c_void) };
}

/// Runs `body` with the TLS trampoline armed, catching panics so a failed
/// emulation never crosses FFI. If the original was not yet invoked, the
/// unhooked method is called directly exactly once; if it already ran, it is
/// never called again (never double-submit the same lists).
unsafe fn run_execute_command_lists_guarded(
    queue: *mut c_void,
    num_lists: u32,
    lists: *const *mut c_void,
    orig: RawExecuteCommandLists,
    body: impl FnOnce(atole_mh::PfnQueueExecuteCommandLists),
) {
    let orig_addr = orig as usize;
    let prev_orig = EXECUTE_LISTS_ORIG.with(|cell| cell.replace(Some(orig_addr)));
    let prev_called = EXECUTE_LISTS_ORIG_CALLED.with(|cell| cell.replace(false));
    let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
        body(execute_command_lists_trampoline)
    }));
    let orig_called = EXECUTE_LISTS_ORIG_CALLED.with(|cell| cell.replace(prev_called));
    EXECUTE_LISTS_ORIG.with(|cell| cell.set(prev_orig));
    if result.is_err() {
        if orig_called {
            logging::warn(format_args!(
                "stage=mesh_execute_command_lists_panic original_called=true status=not_resubmitted"
            ));
        } else {
            logging::warn(format_args!(
                "stage=mesh_execute_command_lists_panic original_called=false status=fallback_forward"
            ));
            // SAFETY: same D3D12 ExecuteCommandLists contract as the caller.
            unsafe { orig(queue, num_lists, lists) };
        }
    }
    crate::d3d12_host::check_device_removed("execute_command_lists", || {
        format!(
            "queue=0x{:x} num_lists={num_lists} orig_called={orig_called}",
            queue as usize
        )
    });
}

/// Queue `ExecuteCommandLists` wrapper: forwards through
/// `atole_mh::handle_execute_command_lists`, using the original PC queue
/// method pointer for the final GPU submission.
///
/// # Safety
/// `queue` and `lists` must obey the D3D12 `ExecuteCommandLists` contract;
/// `orig` must be the unhooked original `ExecuteCommandLists` function.
pub unsafe fn handle_execute_command_lists(
    queue: *mut c_void,
    num_lists: u32,
    lists: *const *mut c_void,
    orig: unsafe extern "system" fn(*mut c_void, u32, *const *mut c_void),
) {
    // SAFETY: Caller guarantees queue/list pointers and the D3D12 contract.
    unsafe {
        run_execute_command_lists_guarded(queue, num_lists, lists, orig, |trampoline| {
            with_engine(|| {
                atole_mh::handle_execute_command_lists(
                    queue as *mut ID3D12CommandQueue,
                    num_lists,
                    lists as *const *mut ID3D12CommandList,
                    trampoline,
                );
            });
        });
    }
}

// ---------------------------------------------------------------------------
// Command-list ops resolution
// ---------------------------------------------------------------------------

/// Tracks the owning device of a PC command list at creation time so
/// [`make_cl_ops`] avoids an extra `GetDevice` call.
pub fn register_list_device(pc_list: *mut c_void, dev: *mut c_void) {
    if pc_list.is_null() {
        return;
    }
    if let Ok(mut g) = list_devices().write() {
        if dev.is_null() {
            g.remove(&(pc_list as usize));
        } else {
            g.insert(pc_list as usize, dev as usize);
        }
    }
}

/// Removes a list→device mapping (safe to call for unknown lists).
pub fn unregister_list_device(pc_list: *mut c_void) {
    if pc_list.is_null() {
        return;
    }
    if let Ok(mut g) = list_devices().write() {
        g.remove(&(pc_list as usize));
    }
}

fn registered_list_device(pc_list: *mut c_void) -> usize {
    if pc_list.is_null() {
        return 0;
    }
    list_devices()
        .read()
        .ok()
        .and_then(|g| g.get(&(pc_list as usize)).copied())
        .unwrap_or(0)
}

fn device_ops_for_list(pc_list: *mut c_void) -> EmuDeviceOps {
    if pc_list.is_null() {
        return EmuDeviceOps::default();
    }
    let registered = registered_list_device(pc_list);
    if registered != 0 {
        return device_ops_for(registered as *mut c_void);
    }
    // Fallback: `ID3D12DeviceChild::GetDevice` (vtable slot 7) through the
    // live PC list vtable.
    // SAFETY: `pc_list` is a live COM object whose first word is its vtable.
    let vtbl = unsafe { *(pc_list as *const *const usize) };
    if vtbl.is_null() {
        return EmuDeviceOps::default();
    }
    // SAFETY: `vtbl` points to an `ID3D12GraphicsCommandList` vtable.
    let v = unsafe { &*(vtbl as *const ID3D12GraphicsCommandListVtbl) };
    let mut dev: *mut c_void = ptr::null_mut();
    // SAFETY: `pc_list` is live and `dev` is a writable out-pointer.
    let hr = unsafe { (v.base.base.get_device)(pc_list, &IID_ID3D12_DEVICE, &mut dev) };
    if hr < 0 || dev.is_null() {
        return EmuDeviceOps::default();
    }
    let ops = device_ops_for(dev);
    // SAFETY: `GetDevice` returned one owning reference to the device.
    unsafe { release_raw(dev) };
    ops
}

/// Builds an [`EmuClOps`] for a real PC command list by reading its live PC
/// vtable slots and transmuting them to the exact signatures expected by
/// `atole-mh`. Device callbacks come from `device_ops_for(device of list)`.
pub fn make_cl_ops(pc_list: *mut c_void) -> EmuClOps {
    let dops = device_ops_for_list(pc_list);
    let mut ops = EmuClOps {
        create_buffer: dops.create_buffer,
        create_command_signature: dops.create_command_signature,
        create_compute_pso: dops.create_compute_pso,
        create_gfx_pso: dops.create_gfx_pso,
        create_root_signature: dops.create_root_signature,
        ..Default::default()
    };
    if pc_list.is_null() {
        return ops;
    }
    // SAFETY: `pc_list` is a live COM object whose first word is its vtable.
    let vtbl = unsafe { *(pc_list as *const *const usize) };
    if vtbl.is_null() {
        return ops;
    }
    // SAFETY: `vtbl` points to a live PC `ID3D12GraphicsCommandList` vtable.
    let v = unsafe { &*(vtbl as *const ID3D12GraphicsCommandListVtbl) };
    // Only `resource_barrier` differs in pointee type (`*const c_void` in the
    // raw vtable vs `*const D3D12ResourceBarrier`); ABI-identical.
    // SAFETY: Function pointer transmute only changes pointee pointer type.
    ops.resource_barrier = Some(unsafe {
        core::mem::transmute::<
            unsafe extern "system" fn(*mut ID3D12GraphicsCommandList, u32, *const c_void),
            FnResourceBarrier,
        >(v.resource_barrier)
    });
    ops.set_pipeline_state = Some(v.set_pipeline_state);
    ops.set_compute_rs = Some(v.set_compute_root_signature);
    ops.set_graphics_rs = Some(v.set_graphics_root_signature);
    ops.set_compute_table = Some(v.set_compute_root_descriptor_table);
    ops.set_graphics_table = Some(v.set_graphics_root_descriptor_table);
    ops.set_compute_consts = Some(v.set_compute_root_32bit_constants);
    ops.set_graphics_consts = Some(v.set_graphics_root_32bit_constants);
    ops.set_compute_cbv = Some(v.set_compute_root_constant_buffer_view);
    ops.set_graphics_cbv = Some(v.set_graphics_root_constant_buffer_view);
    ops.set_compute_srv = Some(v.set_compute_root_shader_resource_view);
    ops.set_graphics_srv = Some(v.set_graphics_root_shader_resource_view);
    ops.set_compute_uav = Some(v.set_compute_root_unordered_access_view);
    ops.set_graphics_uav = Some(v.set_graphics_root_unordered_access_view);
    ops.ia_set_index_buffer = Some(v.ia_set_index_buffer);
    ops.ia_set_primitive_topology = Some(v.ia_set_primitive_topology);
    ops.dispatch = Some(v.dispatch);
    ops.draw_indexed_instanced = Some(v.draw_indexed_instanced);
    ops.draw_instanced = Some(v.draw_instanced);
    ops.execute_indirect = Some(v.execute_indirect);
    ops.copy_buffer_region = Some(v.copy_buffer_region);
    ops.end_query = Some(v.end_query);
    ops.resolve_query_data = Some(v.resolve_query_data);
    ops
}

// ---------------------------------------------------------------------------
// Stage deferral / restore helpers (mh-proxy v0.10.9 semantics)
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Title virtual-address backing registry (console CreateResourceAtAddress)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
struct TitleVaBacking {
    host_gpu_va: u64,
    size: u64,
    /// Host PC `ID3D12Resource*` stored as `usize` so the registry stays
    /// `Send + Sync` for the process-global map.
    resource: usize,
    desc: D3D12ResourceDesc,
}

/// Read-only snapshot of a title virtual-address backing for descriptor
/// translation. `resource` is the live host PC `ID3D12Resource*` (retained by
/// the runtime without wrappers for now); `title_va` is the base address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TitleVaBackingInfo {
    pub title_va: u64,
    pub size: u64,
    pub resource: *mut c_void,
    pub host_gpu_va: u64,
    pub dimension: u32,
    pub width: u64,
    pub height: u32,
    pub depth_or_array_size: u16,
    pub mip_levels: u16,
    pub format: u32,
    pub layout: u32,
    pub flags: u32,
}

fn title_va_map() -> &'static std::sync::RwLock<std::collections::BTreeMap<u64, TitleVaBacking>> {
    static M: std::sync::OnceLock<
        std::sync::RwLock<std::collections::BTreeMap<u64, TitleVaBacking>>,
    > = std::sync::OnceLock::new();
    M.get_or_init(|| std::sync::RwLock::new(std::collections::BTreeMap::new()))
}

/// Pure registry insertion shared by `register_title_va_backing` and tests.
fn insert_title_va_backing_into(
    map: &mut std::collections::BTreeMap<u64, TitleVaBacking>,
    title_va: u64,
    size: u64,
    resource: *mut c_void,
    host_gpu_va: u64,
    desc: &D3D12ResourceDesc,
) {
    if title_va == 0 || resource.is_null() {
        return;
    }
    map.insert(
        title_va,
        TitleVaBacking {
            host_gpu_va,
            size,
            resource: resource as usize,
            desc: *desc,
        },
    );
}

/// Pure registry lookup for the backing covering `va`, shared with tests.
fn title_va_backing_info_from(
    map: &std::collections::BTreeMap<u64, TitleVaBacking>,
    va: u64,
) -> Option<TitleVaBackingInfo> {
    if va == 0 {
        return None;
    }
    let (&base, entry) = map.range(..=va).next_back()?;
    let offset = va.checked_sub(base)?;
    if offset >= entry.size {
        return None;
    }
    Some(TitleVaBackingInfo {
        title_va: base,
        size: entry.size,
        resource: entry.resource as *mut c_void,
        host_gpu_va: entry.host_gpu_va,
        dimension: entry.desc.dimension,
        width: entry.desc.width,
        height: entry.desc.height,
        depth_or_array_size: entry.desc.depth_or_array_size,
        mip_levels: entry.desc.mip_levels,
        format: entry.desc.format,
        layout: entry.desc.layout,
        flags: entry.desc.flags,
    })
}

/// Records that `resource` backs the title virtual range starting at
/// `title_va` with `size` bytes. Used to translate title GPU addresses in
/// root views to the host resource's GPU virtual address and, for descriptor
/// translation, to recover the host resource and its description even when
/// `gpu_va == 0` (textures). The registry keeps its own owning COM reference
/// so later placed-view creation cannot observe a released resource.
/// # Safety
/// `resource` must be null or a live `ID3D12Resource*`.
pub unsafe fn register_title_va_backing(
    title_va: u64,
    size: u64,
    resource: *mut c_void,
    desc: &mh_d3d12_raw::types::D3D12ResourceDesc,
) {
    if title_va == 0 || resource.is_null() {
        return;
    }
    let gpu_va = if desc.dimension == mh_d3d12_raw::types::D3D12_RESOURCE_DIMENSION_BUFFER {
        // SAFETY: caller guarantees `resource` is a live ID3D12Resource.
        unsafe {
            let vtbl = *(resource as *const *const usize);
            if vtbl.is_null() {
                return;
            }
            let get_va: unsafe extern "system" fn(*mut c_void) -> u64 =
                std::mem::transmute(*vtbl.add(11));
            get_va(resource)
        }
    } else {
        0
    };
    let previous = {
        let Ok(mut map) = title_va_map().write() else {
            return;
        };
        let previous = map.get(&title_va).map(|entry| entry.resource);
        if previous == Some(resource as usize) {
            // Re-registering the same resource under the same title VA keeps
            // the existing registry reference; only the metadata changes.
            insert_title_va_backing_into(&mut map, title_va, size, resource, gpu_va, desc);
            return;
        }
        // SAFETY: keeps one owning reference for the registry entry. AddRef
        // does not call back into atole while the map lock is held.
        unsafe { add_ref_raw(resource) };
        insert_title_va_backing_into(&mut map, title_va, size, resource, gpu_va, desc);
        previous
    };
    if let Some(old) = previous {
        // The replaced entry owned one reference from registration; releasing
        // it also balances the re-registration of the same resource pointer.
        // SAFETY: `old` was a live resource registered earlier.
        unsafe { release_raw(old as *mut c_void) };
    }
}

/// Looks up the host resource backing a title virtual address. The returned
/// `resource` carries one owning reference that the caller must release (for
/// example with `IUnknown::Release`) after using it.
pub fn title_va_backing(va: u64) -> Option<TitleVaBackingInfo> {
    let map = title_va_map().read().ok()?;
    let info = title_va_backing_info_from(&map, va)?;
    // SAFETY: the entry owns a live resource reference while the read lock is
    // held; add_ref keeps it alive after the lock is released.
    unsafe { add_ref_raw(info.resource) };
    Some(info)
}

/// Translates a title GPU virtual address to the host resource GPU VA when a
/// matching `CreateResourceAtAddress` backing was registered.
pub fn translate_title_va(va: u64) -> Option<u64> {
    if va == 0 {
        return None;
    }
    let map = title_va_map().read().ok()?;
    let (&base, entry) = map.range(..=va).next_back()?;
    let offset = va.checked_sub(base)?;
    if offset < entry.size && entry.host_gpu_va != 0 {
        Some(entry.host_gpu_va.saturating_add(offset))
    } else {
        None
    }
}

/// Remaining bytes in the title-VA backing covering `va` (without AddRef).
/// Returns `None` when `va == 0` or no registered backing covers it.
pub fn title_va_backing_remaining(va: u64) -> Option<u64> {
    if va == 0 {
        return None;
    }
    let map = title_va_map().read().ok()?;
    title_va_backing_remaining_from(&map, va)
}

/// Pure registry lookup for the remaining bytes of the backing covering `va`,
/// shared with tests.
fn title_va_backing_remaining_from(
    map: &std::collections::BTreeMap<u64, TitleVaBacking>,
    va: u64,
) -> Option<u64> {
    if va == 0 {
        return None;
    }
    let (&base, entry) = map.range(..=va).next_back()?;
    let offset = va.checked_sub(base)?;
    if offset >= entry.size {
        return None;
    }
    entry.size.checked_sub(offset)
}

/// Title virtual-address base and backing size registered for `resource`
/// (without AddRef). Used to shadow buffer views over title-backed resources.
pub fn title_va_for_resource(resource: *mut c_void) -> Option<(u64, u64)> {
    if resource.is_null() {
        return None;
    }
    let map = title_va_map().read().ok()?;
    title_va_for_resource_from(&map, resource)
}

/// Pure registry lookup mapping a resource pointer to its title base/size,
/// shared with tests.
fn title_va_for_resource_from(
    map: &std::collections::BTreeMap<u64, TitleVaBacking>,
    resource: *mut c_void,
) -> Option<(u64, u64)> {
    if resource.is_null() {
        return None;
    }
    let ptr = resource as usize;
    map.iter()
        .find(|(_, entry)| entry.resource == ptr)
        .map(|(&base, entry)| (base, entry.size))
}

/// Pure registry lookup: number of title-VA entries owned by `resource`.
fn title_va_ref_count_for_resource_from(
    map: &std::collections::BTreeMap<u64, TitleVaBacking>,
    resource: usize,
) -> usize {
    if resource == 0 {
        return 0;
    }
    map.values()
        .filter(|entry| entry.resource == resource)
        .count()
}

/// Pure registry cleanup: removes every entry backed by `resource` and
/// returns the removed title virtual addresses.
fn remove_title_va_backings_for_resource_from(
    map: &mut std::collections::BTreeMap<u64, TitleVaBacking>,
    resource: usize,
) -> Vec<u64> {
    if resource == 0 {
        return Vec::new();
    }
    let removed: Vec<u64> = map
        .iter()
        .filter(|(_, entry)| entry.resource == resource)
        .map(|(&base, _)| base)
        .collect();
    for base in &removed {
        map.remove(base);
    }
    removed
}

/// Number of title-VA registry entries (and therefore registry-owned COM
/// references) attached to `resource`.
pub(crate) fn title_va_ref_count_for_resource(resource: *mut c_void) -> usize {
    if resource.is_null() {
        return 0;
    }
    title_va_map().read().map_or(0, |map| {
        title_va_ref_count_for_resource_from(&map, resource as usize)
    })
}

/// Removes every title-VA entry backed by `resource` and returns how many
/// owning references the caller must release through the resource's original
/// `Release`.
pub(crate) fn remove_title_va_backings_for_resource(resource: *mut c_void) -> usize {
    if resource.is_null() {
        return 0;
    }
    let mut map = match title_va_map().write() {
        Ok(map) => map,
        Err(poisoned) => poisoned.into_inner(),
    };
    remove_title_va_backings_for_resource_from(&mut map, resource as usize).len()
}

pub fn title_va_backing_count() -> usize {
    title_va_map().read().map_or(0, |m| m.len())
}

/// Per-stage emulation ownership flags `(graphics_dirty, compute_dirty)`.
pub fn cl_stage_flags(pc_list: *mut c_void) -> (bool, bool) {
    atole_mh::cl_stage_emu_flags(pc_list)
}

/// Flushes deferred Barrier Fusion dispatches when any are queued.
pub fn flush_pending_if_any(pc_list: *mut c_void) {
    if pc_list.is_null() || !atole_mh::track::any_pending_dispatches() {
        return;
    }
    let pending = atole_mh::pending_dispatch_count(pc_list as usize);
    let ops = make_cl_ops(pc_list);
    // SAFETY: `pc_list` is a live command list and `ops` holds unhooked
    // originals for the synchronous flush.
    with_engine(|| unsafe {
        atole_mh::flush_pending_dispatches(pc_list as *mut ID3D12GraphicsCommandList, &ops);
    });
    if pending > 1 {
        FUSED_BATCHES.fetch_add(1, Ordering::Relaxed);
    }
}

/// Flushes pending dispatches and restores host state when emulation is active.
pub fn flush_emu_state_if_active(pc_list: *mut c_void) {
    if pc_list.is_null() {
        return;
    }
    let ops = make_cl_ops(pc_list);
    // SAFETY: `pc_list` is a live command list and `ops` holds unhooked
    // originals for the synchronous restore.
    with_engine(|| unsafe {
        atole_mh::flush_emu_state_if_active(pc_list as *mut ID3D12GraphicsCommandList, &ops);
    });
}

/// Restores the selected host stage(s) (`graphics`, `compute`) when emulation
/// left either stage dirty. Mirrors `restore_host_state_if_emu_active`.
pub fn restore_host_state_if_active(pc_list: *mut c_void, graphics: bool, compute: bool) {
    if pc_list.is_null() || !atole_mh::track::any_emu_active() {
        return;
    }
    let ops = make_cl_ops(pc_list);
    let cl = pc_list as *mut ID3D12GraphicsCommandList;
    // SAFETY: `pc_list` is a live command list and `ops` holds unhooked
    // originals; each helper only restores its own stage when dirty.
    with_engine(|| unsafe {
        if compute {
            atole_mh::restore_host_compute_state_if_dirty(cl, &ops);
        }
        if graphics {
            atole_mh::restore_host_graphics_state_if_dirty(cl, &ops);
        }
    });
}

/// Restores the host compute state when emulation left compute dirty.
pub fn restore_host_compute_if_dirty(pc_list: *mut c_void) {
    if pc_list.is_null() {
        return;
    }
    let ops = make_cl_ops(pc_list);
    // SAFETY: `pc_list` is a live command list and `ops` holds unhooked originals.
    unsafe {
        atole_mh::restore_host_compute_state_if_dirty(
            pc_list as *mut ID3D12GraphicsCommandList,
            &ops,
        );
    }
}

/// Restores the host graphics state when emulation left graphics dirty.
pub fn restore_host_graphics_if_dirty(pc_list: *mut c_void) {
    if pc_list.is_null() {
        return;
    }
    let ops = make_cl_ops(pc_list);
    // SAFETY: `pc_list` is a live command list and `ops` holds unhooked originals.
    unsafe {
        atole_mh::restore_host_graphics_state_if_dirty(
            pc_list as *mut ID3D12GraphicsCommandList,
            &ops,
        );
    }
}

/// Prepares the command list before a host `SetGraphicsRootSignature`.
pub fn prepare_new_graphics_root_signature(pc_list: *mut c_void) {
    if pc_list.is_null() {
        return;
    }
    let ops = make_cl_ops(pc_list);
    // SAFETY: `pc_list` is a live command list and `ops` holds unhooked originals.
    unsafe {
        atole_mh::prepare_new_graphics_root_signature(
            pc_list as *mut ID3D12GraphicsCommandList,
            &ops,
        );
    }
}

/// Prepares the command list before a host `SetComputeRootSignature`.
pub fn prepare_new_compute_root_signature(pc_list: *mut c_void) {
    if pc_list.is_null() {
        return;
    }
    let ops = make_cl_ops(pc_list);
    // SAFETY: `pc_list` is a live command list and `ops` holds unhooked originals.
    unsafe {
        atole_mh::prepare_new_compute_root_signature(
            pc_list as *mut ID3D12GraphicsCommandList,
            &ops,
        );
    }
}

// ---------------------------------------------------------------------------
// Diagnostics counters
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MeshBridgeStats {
    pub mesh_pso_created: u64,
    pub mesh_pso_failed: u64,
    pub dispatch_emulated: u64,
    pub dispatch_skipped: u64,
    pub indirect_emulated: u64,
    pub indirect_failed: u64,
    pub indirect_not_mesh: u64,
    /// Root signatures registered through
    /// `register_root_signature_ext` (aux variants created or not).
    pub root_sigs_registered: u64,
    /// Successfully created `DISPATCH_MESH` command signatures registered
    /// with `atole-mh` (stand-in or native).
    pub command_signatures_registered: u64,
    /// Structured `mesh-hybrid-rs v0.10.16` session telemetry.
    pub dispatch_mesh_total: u64,
    pub indirect_mesh_total: u64,
    pub fast_count: u64,
    pub fallback_count: u64,
    pub emulated_false: u64,
    pub scratch_alloc_failed: u64,
    pub driver_pso_failure: u64,
    pub topo_cache_hits: u64,
    pub topo_cache_misses: u64,
    pub fused_batches: u64,
    pub codegen_rev: &'static str,
}

static MESH_PSO_CREATED: AtomicU64 = AtomicU64::new(0);
static MESH_PSO_FAILED: AtomicU64 = AtomicU64::new(0);
static DISPATCH_EMULATED: AtomicU64 = AtomicU64::new(0);
static DISPATCH_SKIPPED: AtomicU64 = AtomicU64::new(0);
static INDIRECT_EMULATED: AtomicU64 = AtomicU64::new(0);
static INDIRECT_FAILED: AtomicU64 = AtomicU64::new(0);
static INDIRECT_NOT_MESH: AtomicU64 = AtomicU64::new(0);
static ROOT_SIGS_REGISTERED: AtomicU64 = AtomicU64::new(0);
static COMMAND_SIGNATURES_REGISTERED: AtomicU64 = AtomicU64::new(0);
static DISPATCH_MESH_TOTAL: AtomicU64 = AtomicU64::new(0);
static INDIRECT_MESH_TOTAL: AtomicU64 = AtomicU64::new(0);
static FAST_COUNT: AtomicU64 = AtomicU64::new(0);
static FALLBACK_COUNT: AtomicU64 = AtomicU64::new(0);
static EMULATED_FALSE: AtomicU64 = AtomicU64::new(0);
static SCRATCH_ALLOC_FAILED: AtomicU64 = AtomicU64::new(0);
static FUSED_BATCHES: AtomicU64 = AtomicU64::new(0);
static LAST_DEVICE: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Snapshot of the bridge diagnostics counters.
pub fn stats() -> MeshBridgeStats {
    let dev = LAST_DEVICE.load(Ordering::Relaxed) as *mut c_void;
    let (topo_hits, topo_misses) = if dev.is_null() {
        (0, 0)
    } else {
        atole_mh::debug_topo_cache_stats(dev)
    };
    MeshBridgeStats {
        mesh_pso_created: MESH_PSO_CREATED.load(Ordering::Relaxed),
        mesh_pso_failed: MESH_PSO_FAILED.load(Ordering::Relaxed),
        dispatch_emulated: DISPATCH_EMULATED.load(Ordering::Relaxed),
        dispatch_skipped: DISPATCH_SKIPPED.load(Ordering::Relaxed),
        indirect_emulated: INDIRECT_EMULATED.load(Ordering::Relaxed),
        indirect_failed: INDIRECT_FAILED.load(Ordering::Relaxed),
        indirect_not_mesh: INDIRECT_NOT_MESH.load(Ordering::Relaxed),
        root_sigs_registered: ROOT_SIGS_REGISTERED.load(Ordering::Relaxed),
        command_signatures_registered: COMMAND_SIGNATURES_REGISTERED.load(Ordering::Relaxed),
        dispatch_mesh_total: DISPATCH_MESH_TOTAL.load(Ordering::Relaxed),
        indirect_mesh_total: INDIRECT_MESH_TOTAL.load(Ordering::Relaxed),
        fast_count: FAST_COUNT.load(Ordering::Relaxed),
        fallback_count: FALLBACK_COUNT.load(Ordering::Relaxed),
        emulated_false: EMULATED_FALSE.load(Ordering::Relaxed),
        scratch_alloc_failed: SCRATCH_ALLOC_FAILED.load(Ordering::Relaxed),
        // Mesh PSO creation failures are the in-process `driver_pso_failure`
        // signal (the engine reports stage details separately under capture).
        driver_pso_failure: MESH_PSO_FAILED.load(Ordering::Relaxed),
        topo_cache_hits: topo_hits,
        topo_cache_misses: topo_misses,
        fused_batches: FUSED_BATCHES.load(Ordering::Relaxed),
        codegen_rev: atole_mh::DXIL_CODEGEN_REV,
    }
}

/// Logs the structured `dispatch_mesh_summary` line at the session cadence.
pub fn log_dispatch_mesh_summary(frame: u64) {
    let s = stats();
    logging::info(format_args!(
        "stage=dispatch_mesh_summary frame={frame} dispatch_mesh_total={} indirect_mesh_total={} fast_count={} fallback_count={} emulated_false={} scratch_alloc_failed={} driver_pso_failure={} topo_cache_hits={} topo_cache_misses={} fused_batches={} codegen_rev={}",
        s.dispatch_mesh_total,
        s.indirect_mesh_total,
        s.fast_count,
        s.fallback_count,
        s.emulated_false,
        s.scratch_alloc_failed,
        s.driver_pso_failure,
        s.topo_cache_hits,
        s.topo_cache_misses,
        s.fused_batches,
        s.codegen_rev,
    ));
}

#[cfg(test)]
mod tests {
    use super::*;
    use mh_d3d12_raw::types::{
        D3D12IndirectArgIncrementingConstant, D3D12ShaderBytecode,
        D3D12_INDIRECT_ARGUMENT_TYPE_DRAW, D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_ROOT_SIGNATURE,
    };

    fn arg(typ: u32) -> D3D12IndirectArgumentDesc {
        D3D12IndirectArgumentDesc {
            typ,
            data: mh_d3d12_raw::types::D3D12IndirectArgumentDescUnion {
                incrementing_constant: D3D12IndirectArgIncrementingConstant::default(),
            },
        }
    }

    fn sig_desc(args: &[D3D12IndirectArgumentDesc]) -> D3D12CommandSignatureDesc {
        D3D12CommandSignatureDesc {
            byte_stride: 16,
            num_argument_descs: args.len() as u32,
            p_argument_descs: args.as_ptr(),
            node_mask: 0,
        }
    }

    #[test]
    fn device_slots_default_is_zeroed() {
        let s = DeviceSlots::default();
        assert_eq!(s.create_graphics_pso, 0);
        assert_eq!(s.create_compute_pso, 0);
        assert_eq!(s.create_root_signature, 0);
        assert_eq!(s.create_committed_resource, 0);
        assert_eq!(s.create_placed_resource, 0);
        assert_eq!(s.create_command_signature, 0);
        assert_eq!(s.check_feature_support, 0);
        assert_eq!(s.create_pipeline_state, 0);
        assert_eq!(s.create_command_list, 0);
    }

    #[test]
    fn command_signature_mesh_detection_uses_verified_constant() {
        assert_eq!(D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH_MESH, 10);
        assert_eq!(D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH, 2);

        let mesh_args = [
            arg(D3D12_INDIRECT_ARGUMENT_TYPE_DRAW),
            arg(D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH_MESH),
        ];
        let mesh_desc = sig_desc(&mesh_args);
        assert!(unsafe { desc_has_dispatch_mesh(&mesh_desc) });

        let non_mesh_args = [
            arg(D3D12_INDIRECT_ARGUMENT_TYPE_DRAW),
            arg(D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH),
        ];
        let non_mesh_desc = sig_desc(&non_mesh_args);
        assert!(!unsafe { desc_has_dispatch_mesh(&non_mesh_desc) });

        // Invalid / null inputs fail closed without reading memory.
        assert!(!unsafe { desc_has_dispatch_mesh(ptr::null()) });
        let null_args = D3D12CommandSignatureDesc {
            p_argument_descs: ptr::null(),
            num_argument_descs: 1,
            ..mesh_desc
        };
        assert!(!unsafe { desc_has_dispatch_mesh(&null_args) });
        let zero_args = D3D12CommandSignatureDesc {
            num_argument_descs: 0,
            ..mesh_desc
        };
        assert!(!unsafe { desc_has_dispatch_mesh(&zero_args) });
        let too_many = D3D12CommandSignatureDesc {
            num_argument_descs: atole_mh::scratch::MAX_COMMAND_SIGNATURE_ARGS + 1,
            ..mesh_desc
        };
        assert!(!unsafe { desc_has_dispatch_mesh(&too_many) });
    }

    #[test]
    fn stream_ms_detection_matches_subobject_presence() {
        let fake_ms = [0x11u8; 16];
        let mut with_ms = atole_mh::AlignedStreamBuf::new();
        with_ms.append_subobj(
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_ROOT_SIGNATURE,
            ptr::null_mut::<ID3D12RootSignature>(),
        );
        with_ms.append_subobj(
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_MS,
            D3D12ShaderBytecode {
                p_shader_bytecode: fake_ms.as_ptr() as *const c_void,
                bytecode_length: fake_ms.len(),
            },
        );
        let desc = with_ms.as_mut_stream_desc();
        let sv = unsafe { atole_mh::StreamView::parse(&desc) };
        assert!(stream_view_has_ms(&sv));

        let mut without_ms = atole_mh::AlignedStreamBuf::new();
        without_ms.append_subobj(
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_ROOT_SIGNATURE,
            ptr::null_mut::<ID3D12RootSignature>(),
        );
        let desc2 = without_ms.as_mut_stream_desc();
        let sv2 = unsafe { atole_mh::StreamView::parse(&desc2) };
        assert!(sv2.ok);
        assert!(!stream_view_has_ms(&sv2));

        // Null / malformed descriptors yield `ok == false` and no MS.
        assert!(!stream_view_has_ms(&unsafe {
            atole_mh::StreamView::parse(ptr::null())
        }));
    }

    #[test]
    fn aux_variant_plan_follows_rewrite_gfx_and_blob_presence() {
        let mut rw = atole_mh::RootSigRewrite::default();
        assert_eq!(aux_variant_plan(&rw), AuxVariantPlan::default());
        rw.gfx_blob = vec![1, 2, 3];
        assert_eq!(aux_variant_plan(&rw), AuxVariantPlan::default());
        rw.rewrite_gfx = true;
        assert_eq!(
            aux_variant_plan(&rw),
            AuxVariantPlan {
                gfx: true,
                compute: false
            }
        );
        rw.compute_blob = vec![4, 5];
        assert_eq!(
            aux_variant_plan(&rw),
            AuxVariantPlan {
                gfx: true,
                compute: true
            }
        );
    }

    #[test]
    fn hr_cause_maps_known_codes() {
        assert_eq!(hr_cause(0), "ok");
        assert_eq!(hr_cause(E_INVALIDARG), "invalidarg");
        assert_eq!(hr_cause(E_OUTOFMEMORY), "outofmemory");
        assert_eq!(hr_cause(E_NOTIMPL), "notimpl");
        assert_eq!(hr_cause(E_FAIL), "fail");
        assert_eq!(hr_cause(0x8000_4003u32 as i32), "hresult");
    }

    #[test]
    fn options4_probe_reads_native16_and_tolerates_failure() {
        // SAFETY: Test callback receives the exact buffer/size requested by
        // `probe_native16`; it never dereferences `_dev`.
        unsafe extern "system" fn fake_ok(
            _dev: *mut c_void,
            feature: D3D12Feature,
            data: *mut c_void,
            size: u32,
        ) -> HRESULT {
            assert_eq!(feature, FEATURE_D3D12_OPTIONS4);
            assert_eq!(size as usize, size_of::<D3D12FeatureDataD3D12Options4>());
            // SAFETY: `probe_native16` passes a writable Options4 struct.
            unsafe {
                *(data as *mut D3D12FeatureDataD3D12Options4) =
                    D3D12FeatureDataD3D12Options4 {
                        native_16bit_shader_ops_supported: 1,
                        ..Default::default()
                    };
            }
            0
        }
        // SAFETY: Same contract; returns a failure HRESULT without writing.
        unsafe extern "system" fn fake_fail(
            _dev: *mut c_void,
            _feature: D3D12Feature,
            _data: *mut c_void,
            _size: u32,
        ) -> HRESULT {
            E_FAIL
        }

        let slots_ok = DeviceSlots {
            check_feature_support: fake_ok as *const () as usize,
            ..Default::default()
        };
        assert!(probe_native16(0x1234usize as *mut c_void, &slots_ok));

        let slots_fail = DeviceSlots {
            check_feature_support: fake_fail as *const () as usize,
            ..Default::default()
        };
        assert!(!probe_native16(0x1234usize as *mut c_void, &slots_fail));

        // Missing slot and null slot both report unsupported.
        assert!(!probe_native16(
            0x1234usize as *mut c_void,
            &DeviceSlots::default()
        ));
    }

    #[test]
    fn unregistered_device_and_null_inputs_fail_closed() {
        let dev = 0x00DE_0001usize as *mut c_void;
        let ops = device_ops_for(dev);
        assert!(ops.create_compute_pso.is_none());
        assert!(ops.create_gfx_pso.is_none());
        assert!(ops.create_buffer.is_none());
        assert!(ops.create_root_signature.is_none());
        assert!(ops.create_command_signature.is_none());

        let mut out = ptr::null_mut();
        // SAFETY: Unregistered device slots are never dereferenced.
        assert_eq!(
            unsafe {
                handle_create_root_signature(dev, 0, ptr::null(), 0, ptr::null(), &mut out)
            },
            E_FAIL
        );
        // SAFETY: Unregistered device slots are never dereferenced.
        assert_eq!(
            unsafe {
                handle_create_command_signature(
                    dev,
                    ptr::null(),
                    ptr::null_mut(),
                    ptr::null(),
                    &mut out,
                )
            },
            E_FAIL
        );
        // Null stream parses as invalid and forwarding finds no slots.
        // SAFETY: `desc` is null (handled by `StreamView::parse`).
        assert_eq!(
            unsafe { handle_create_pipeline_state(dev, ptr::null(), ptr::null(), &mut out) },
            E_FAIL
        );
        // SAFETY: Null device is rejected before any dereference.
        assert_eq!(
            unsafe { handle_create_pipeline_state(ptr::null_mut(), ptr::null(), ptr::null(), &mut out) },
            E_INVALIDARG
        );
    }

    #[test]
    fn make_cl_ops_and_stage_helpers_handle_null_and_null_vtable() {
        let ops = make_cl_ops(ptr::null_mut());
        assert!(ops.resource_barrier.is_none());
        assert!(ops.set_pipeline_state.is_none());
        assert!(ops.execute_indirect.is_none());
        assert!(ops.create_buffer.is_none());
        assert!(ops.create_root_signature.is_none());

        // Fake COM object whose first word (vtable) is null: no dereference of
        // a real vtable happens, all ops stay empty.
        let fake = [0usize; 1];
        let ops = make_cl_ops(fake.as_ptr() as *mut c_void);
        assert!(ops.resource_barrier.is_none());
        assert!(ops.create_root_signature.is_none());

        assert_eq!(cl_stage_flags(ptr::null_mut()), (false, false));
        // All helpers are no-ops on null lists.
        flush_pending_if_any(ptr::null_mut());
        flush_emu_state_if_active(ptr::null_mut());
        restore_host_state_if_active(ptr::null_mut(), true, true);
        restore_host_compute_if_dirty(ptr::null_mut());
        restore_host_graphics_if_dirty(ptr::null_mut());
        prepare_new_graphics_root_signature(ptr::null_mut());
        prepare_new_compute_root_signature(ptr::null_mut());
    }

    #[test]
    fn list_device_mapping_round_trips() {
        let list = 0x00A7_0010usize as *mut c_void;
        let dev = 0x00A7_0020usize as *mut c_void;
        assert_eq!(registered_list_device(list), 0);
        register_list_device(list, dev);
        assert_eq!(registered_list_device(list), dev as usize);
        // Unregistering an unknown list is a no-op.
        unregister_list_device(0x00A7_0099usize as *mut c_void);
        unregister_list_device(list);
        assert_eq!(registered_list_device(list), 0);
        // Null dev clears an existing mapping.
        register_list_device(list, dev);
        register_list_device(list, ptr::null_mut());
        assert_eq!(registered_list_device(list), 0);
    }

    #[test]
    fn dispatch_and_indirect_null_calls_update_counters() {
        let before = stats();
        // SAFETY: Null list is handled fail-closed.
        assert!(!unsafe { handle_dispatch_mesh(ptr::null_mut(), 1, 1, 1) });
        let after_dispatch = stats();
        assert_eq!(
            after_dispatch.dispatch_skipped,
            before.dispatch_skipped.saturating_add(1)
        );

        // SAFETY: Null signature/list are handled by the registry lookup.
        let outcome = unsafe {
            handle_execute_indirect(
                ptr::null_mut(),
                ptr::null_mut(),
                0,
                ptr::null_mut(),
                0,
                ptr::null_mut(),
                0,
            )
        };
        assert_eq!(outcome, ExecuteIndirectOutcome::NotMesh);
        let after_indirect = stats();
        assert_eq!(
            after_indirect.indirect_not_mesh,
            after_dispatch.indirect_not_mesh.saturating_add(1)
        );
    }

    /// v0.10.9 stage deferral contract: a Tier-0 Indexed TopologyCache HIT marks
    /// only graphics dirty (`compute_state_dirty=false`), so compute host state
    /// is never restored and `SetGraphicsRoot*`/`DispatchMesh` do not ping-pong
    /// the host graphics root signature.
    #[test]
    fn tier0_cache_hit_marks_graphics_only_dirty() {
        let cl = 0xC105_F00Dusize as *mut c_void;
        atole_mh::track::on_cmd_reset(cl as usize, 0);
        assert_eq!(cl_stage_flags(cl), (false, false));
        atole_mh::mark_emu_graphics_dirty(cl as usize);
        assert_eq!(
            cl_stage_flags(cl),
            (true, false),
            "graphics-only dirty; compute_state_dirty must stay false"
        );
        atole_mh::mark_emu_compute_dirty(cl as usize);
        assert_eq!(cl_stage_flags(cl), (true, true));
        atole_mh::track::on_cmd_destroyed(cl as usize);
        assert_eq!(cl_stage_flags(cl), (false, false));
    }

    #[test]
    fn title_va_backing_registry_keeps_texture_without_gpu_va() {
        let mut map = std::collections::BTreeMap::new();
        let desc = D3D12ResourceDesc {
            dimension: 3,
            width: 2048,
            height: 2048,
            depth_or_array_size: 1,
            mip_levels: 1,
            format: 65,
            layout: 1,
            flags: 0,
            ..Default::default()
        };
        let resource = 0x1234_5678usize as *mut c_void;
        insert_title_va_backing_into(&mut map, 0x1_0000_0000, 2048, resource, 0, &desc);
        let info = title_va_backing_info_from(&map, 0x1_0000_0010).expect("covering backing");
        assert_eq!(info.title_va, 0x1_0000_0000);
        assert_eq!(info.resource, resource);
        assert_eq!(info.host_gpu_va, 0);
        assert_eq!(info.size, 2048);
        assert_eq!((info.dimension, info.width, info.height), (3, 2048, 2048));
        assert_eq!(
            (info.format, info.mip_levels, info.depth_or_array_size),
            (65, 1, 1)
        );
        assert!(title_va_backing_info_from(&map, 0x1_0000_0000 + 2048).is_none());
        assert!(title_va_backing_info_from(&map, 0).is_none());

        // Zero base and null resource are rejected; overwriting updates fields.
        insert_title_va_backing_into(&mut map, 0, 2048, resource, 0, &desc);
        insert_title_va_backing_into(&mut map, 0x1_0000_0000, 2048, ptr::null_mut(), 0, &desc);
        assert_eq!(map.len(), 1);
        let replacement = 0x9abc_usize as *mut c_void;
        insert_title_va_backing_into(&mut map, 0x1_0000_0000, 4096, replacement, 0, &desc);
        let updated = title_va_backing_info_from(&map, 0x1_0000_0f00).expect("updated backing");
        assert_eq!(updated.resource, replacement);
        assert_eq!(updated.size, 4096);
    }

    #[test]
    fn title_va_backing_remaining_and_resource_lookup() {
        let mut map = std::collections::BTreeMap::new();
        let desc = D3D12ResourceDesc::default();
        let first = 0x2000_0000usize as *mut c_void;
        let second = 0x2000_1000usize as *mut c_void;
        insert_title_va_backing_into(&mut map, 0x1_0000_0000, 4096, first, 0, &desc);
        insert_title_va_backing_into(&mut map, 0x2_0000_0000, 1024, second, 0, &desc);
        assert_eq!(
            title_va_backing_remaining_from(&map, 0x1_0000_0000),
            Some(4096)
        );
        assert_eq!(
            title_va_backing_remaining_from(&map, 0x1_0000_0f00),
            Some(256)
        );
        assert_eq!(
            title_va_backing_remaining_from(&map, 0x1_0000_0fff),
            Some(1)
        );
        assert_eq!(
            title_va_backing_remaining_from(&map, 0x1_0000_1000),
            None
        );
        assert_eq!(title_va_backing_remaining_from(&map, 0), None);
        assert_eq!(
            title_va_backing_remaining_from(&map, 0x1_ffff_ffff),
            None
        );
        assert_eq!(
            title_va_for_resource_from(&map, first),
            Some((0x1_0000_0000, 4096))
        );
        assert_eq!(
            title_va_for_resource_from(&map, second),
            Some((0x2_0000_0000, 1024))
        );
        assert_eq!(title_va_for_resource_from(&map, ptr::null_mut()), None);
        assert_eq!(
            title_va_for_resource_from(&map, 0xdead_usize as *mut c_void),
            None
        );
        assert!(title_va_for_resource(ptr::null_mut()).is_none());
        assert!(title_va_backing_remaining(0).is_none());
    }

    #[test]
    fn title_va_cleanup_removes_every_entry_for_a_resource() {
        let mut map = std::collections::BTreeMap::new();
        let desc = D3D12ResourceDesc::default();
        let first = 0x3000_0000usize as *mut c_void;
        let second = 0x3000_1000usize as *mut c_void;
        insert_title_va_backing_into(&mut map, 0x10_0000_0000, 4096, first, 0xAA, &desc);
        insert_title_va_backing_into(&mut map, 0x20_0000_0000, 4096, first, 0xBB, &desc);
        insert_title_va_backing_into(&mut map, 0x30_0000_0000, 4096, second, 0xCC, &desc);
        assert_eq!(title_va_ref_count_for_resource_from(&map, first as usize), 2);
        assert_eq!(
            title_va_ref_count_for_resource_from(&map, second as usize),
            1
        );
        assert_eq!(title_va_ref_count_for_resource_from(&map, 0), 0);

        let removed =
            remove_title_va_backings_for_resource_from(&mut map, first as usize);
        assert_eq!(removed, vec![0x10_0000_0000, 0x20_0000_0000]);
        assert_eq!(title_va_ref_count_for_resource_from(&map, first as usize), 0);
        assert_eq!(map.len(), 1);
        assert_eq!(
            title_va_ref_count_for_resource_from(&map, second as usize),
            1
        );
        assert!(remove_title_va_backings_for_resource_from(&mut map, first as usize).is_empty());
        assert!(remove_title_va_backings_for_resource_from(&mut map, 0).is_empty());
    }

    #[test]
    fn stream_topology_sanitizer_rewrites_console_subobject_14() {
        let console_word = u64::from_le_bytes([14, 0, 0, 0, 19, 0, 0, 0]);
        let mut words: Vec<u64> = vec![console_word, 0, 0];
        let desc = D3D12PipelineStateStreamDesc {
            size_in_bytes: words.len() * 8,
            p_pipeline_state_subobject_stream: words.as_mut_ptr().cast(),
        };
        let rewritten = sanitize_stream_topology(&desc).expect("rewritten stream");
        assert_eq!(rewritten.len(), 3);
        assert_eq!(rewritten[0], u64::from_le_bytes([14, 0, 0, 0, 3, 0, 0, 0]));
        assert_eq!(rewritten[1], 0);
        assert_eq!(rewritten[2], 0);

        let pc_word = u64::from_le_bytes([14, 0, 0, 0, 3, 0, 0, 0]);
        let mut pc_words: Vec<u64> = vec![pc_word, 0, 0];
        let pc_desc = D3D12PipelineStateStreamDesc {
            size_in_bytes: pc_words.len() * 8,
            p_pipeline_state_subobject_stream: pc_words.as_mut_ptr().cast(),
        };
        assert!(sanitize_stream_topology(&pc_desc).is_none());
        assert!(sanitize_stream_topology(ptr::null()).is_none());
    }

    static EXEC_GUARD_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    static EXEC_GUARD_TEST_CALLS: std::sync::atomic::AtomicUsize =
        std::sync::atomic::AtomicUsize::new(0);

    // SAFETY: test stub matching the `ExecuteCommandLists` contract; it only
    // counts invocations and never dereferences its arguments.
    unsafe extern "system" fn exec_guard_test_orig(
        _queue: *mut c_void,
        _num: u32,
        _lists: *const *mut c_void,
    ) {
        EXEC_GUARD_TEST_CALLS.fetch_add(1, Ordering::SeqCst);
    }

    #[test]
    fn execute_command_lists_trampoline_never_double_submits_on_panic() {
        let _g = EXEC_GUARD_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        // Normal path invokes the real original exactly once.
        EXEC_GUARD_TEST_CALLS.store(0, Ordering::SeqCst);
        // SAFETY: test stub contract; null queue/lists are never dereferenced.
        unsafe {
            run_execute_command_lists_guarded(
                ptr::null_mut(),
                0,
                ptr::null(),
                exec_guard_test_orig,
                |tramp| {
                    tramp(ptr::null_mut(), 0, ptr::null());
                },
            );
        }
        assert_eq!(EXEC_GUARD_TEST_CALLS.load(Ordering::SeqCst), 1);

        // Panic before the original ran: fallback forwards once.
        EXEC_GUARD_TEST_CALLS.store(0, Ordering::SeqCst);
        // SAFETY: test stub contract; closure panics before invoking trampoline.
        unsafe {
            run_execute_command_lists_guarded(
                ptr::null_mut(),
                0,
                ptr::null(),
                exec_guard_test_orig,
                |_| panic!("synthetic pre-original panic"),
            );
        }
        assert_eq!(EXEC_GUARD_TEST_CALLS.load(Ordering::SeqCst), 1);

        // Panic after the original ran: must not resubmit the same lists.
        EXEC_GUARD_TEST_CALLS.store(0, Ordering::SeqCst);
        // SAFETY: test stub contract; closure calls trampoline then panics.
        unsafe {
            run_execute_command_lists_guarded(
                ptr::null_mut(),
                0,
                ptr::null(),
                exec_guard_test_orig,
                |tramp| {
                    tramp(ptr::null_mut(), 0, ptr::null());
                    panic!("synthetic post-original panic");
                },
            );
        }
        assert_eq!(EXEC_GUARD_TEST_CALLS.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn execute_indirect_mesh_panic_maps_to_failed_never_not_mesh() {
        let mesh = resolve_indirect_outcome(true, || panic!("synthetic mesh panic"));
        assert_eq!(mesh, ExecuteIndirectOutcome::Failed);
        assert!(!matches!(
            mesh,
            ExecuteIndirectOutcome::NotMesh | ExecuteIndirectOutcome::Emulated
        ));
        let non_mesh = resolve_indirect_outcome(false, || panic!("synthetic non-mesh panic"));
        assert_eq!(non_mesh, ExecuteIndirectOutcome::NotMesh);
        assert_eq!(
            resolve_indirect_outcome(true, || ExecuteIndirectOutcome::Emulated),
            ExecuteIndirectOutcome::Emulated
        );
    }
}
