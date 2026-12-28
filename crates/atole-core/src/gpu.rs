//! Host GPU / Agility adapter probe.
//!
//! Dynamically loads `System32\dxgi.dll` and `System32\d3d12.dll` through
//! [`RealDxgi`] and [`RealD3D12`] (zero static imports), enumerates DXGI
//! adapters and queries the host D3D12 feature level, MeshShader tier and
//! raytracing tier from the first D3D12-capable adapter.

use core::ffi::c_void;
use core::mem::size_of;
use core::ptr;
use std::fmt;
use std::path::Path;
use std::time::UNIX_EPOCH;

use mh_d3d12_raw::com::ComPtr;
use mh_d3d12_raw::guids::{IID_ID3D12_DEVICE, IID_IDXGI_FACTORY1, IID_IDXGI_FACTORY4};
use mh_d3d12_raw::loader::{PfnD3D12CreateDevice, RealD3D12, RealDxgi};
use mh_d3d12_raw::types::{
    D3D12FeatureDataD3D12Options7, D3DFeatureLevel, DxgiAdapterDesc, D3D12_FEATURE_D3D12_OPTIONS7,
    D3D12_MESH_SHADER_TIER_1, D3D12_MESH_SHADER_TIER_NOT_SUPPORTED, D3D_FEATURE_LEVEL_12_0,
    D3D_FEATURE_LEVEL_12_1, D3D_FEATURE_LEVEL_12_2,
};
use mh_d3d12_raw::vtables::{
    ID3D12Device, IDXGIAdapter, IDXGIAdapter1, IDXGIFactory1, IDXGIFactory4, IUnknown, OpaqueSlot,
};
use mh_d3d12_raw::{GUID, HRESULT};

/// `{645967A4-1392-4310-A798-8053CE3E93FD}` (`IDXGIAdapter3`, `dxgi1_4.h`).
const IID_IDXGI_ADAPTER3: GUID = GUID::from_u128(0x645967a4_1392_4310_a798_8053ce3e93fd);
/// `DXGI_MEMORY_SEGMENT_GROUP` (`dxgi1_4.h`).
const DXGI_MEMORY_SEGMENT_GROUP_LOCAL: u32 = 0;
const DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL: u32 = 1;
/// `IDXGIAdapter3::QueryVideoMemoryInfo` vtable slot (`dxgi1_4.h`).
const SLOT_DXGI_ADAPTER3_QUERY_VIDEO_MEMORY_INFO: usize = 14;

/// `DXGI_QUERY_VIDEO_MEMORY_INFO` (`dxgi1_4.h`, 32 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct DxgiQueryVideoMemoryInfo {
    budget: u64,
    current_usage: u64,
    available_for_reservation: u64,
    current_reservation: u64,
}

/// Snapshot of DXGI video memory budgets and current usage (in MiB) for both
/// `LOCAL` (dedicated VRAM / carve-out) and `NON_LOCAL` (shared system RAM).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DxgiVideoMemoryInfo {
    pub local_budget_mb: u64,
    pub local_usage_mb: u64,
    pub non_local_budget_mb: u64,
    pub non_local_usage_mb: u64,
}

type QueryVideoMemoryInfoFn =
    unsafe extern "system" fn(*mut c_void, u32, u32, *mut DxgiQueryVideoMemoryInfo) -> HRESULT;

/// `D3D12_FEATURE_D3D12_OPTIONS` (`d3d12.h`, Windows SDK 10.0.26100.0).
const D3D12_FEATURE_D3D12_OPTIONS: u32 = 0;
/// `D3D12_FEATURE_SHADER_MODEL` (`d3d12.h`).
const D3D12_FEATURE_SHADER_MODEL: u32 = 7;
/// `D3D12_FEATURE_D3D12_OPTIONS1` (`d3d12.h`).
const D3D12_FEATURE_D3D12_OPTIONS1: u32 = 8;
/// `D3D12_FEATURE_D3D12_OPTIONS5` (`d3d12.h`).
const D3D12_FEATURE_D3D12_OPTIONS5: u32 = 27;

/// `D3D_SHADER_MODEL` raw values (`d3d12.h`).
const D3D_SHADER_MODEL_6_0: u32 = 0x60;
const D3D_SHADER_MODEL_6_5: u32 = 0x65;
const D3D_SHADER_MODEL_6_6: u32 = 0x66;
const D3D_SHADER_MODEL_6_7: u32 = 0x67;
const D3D_SHADER_MODEL_6_8: u32 = 0x68;
const D3D_SHADER_MODEL_6_9: u32 = 0x69;

/// `D3D12_FEATURE_DATA_D3D12_OPTIONS` (MSVC x64: 15 x 32-bit fields = 60 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)]
struct D3D12FeatureDataD3D12Options {
    double_precision_float_shader_ops: i32,
    output_merger_logic_op: i32,
    min_precision_support: u32,
    tiled_resources_tier: u32,
    resource_binding_tier: u32,
    ps_specified_stencil_ref_supported: i32,
    typed_uav_load_additional_formats: i32,
    rovs_supported: i32,
    conservative_rasterization_tier: u32,
    max_gpu_virtual_address_bits_per_resource: u32,
    standard_swizzle_64kb_supported: i32,
    cross_node_sharing_tier: u32,
    cross_adapter_row_major_texture_supported: i32,
    vp_and_rt_array_index_from_any_shader_feeding_rasterizer_supported_without_gs_emulation: i32,
    resource_heap_tier: u32,
}

/// `D3D12_FEATURE_DATA_D3D12_OPTIONS1` (MSVC x64: 6 x 32-bit fields = 24 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)]
struct D3D12FeatureDataD3D12Options1 {
    wave_ops: i32,
    wave_lane_count_min: u32,
    wave_lane_count_max: u32,
    total_lane_count: u32,
    expanded_compute_resource_states: i32,
    int64_shader_ops: i32,
}

/// `D3D12_FEATURE_DATA_SHADER_MODEL` (MSVC x64: size 4).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct D3D12FeatureDataShaderModel {
    highest_shader_model: u32,
}

/// `D3D12_RAYTRACING_TIER` raw enum values (`d3d12.h`).
const D3D12_RAYTRACING_TIER_NOT_SUPPORTED: u32 = 0;
const D3D12_RAYTRACING_TIER_1_0: u32 = 10;
const D3D12_RAYTRACING_TIER_1_1: u32 = 11;
const D3D12_RAYTRACING_TIER_1_2: u32 = 12;

/// `D3D12_FEATURE_DATA_D3D12_OPTIONS5` (MSVC x64: size 12).
///
/// Mirrors `d3d12.h` verbatim; the tiled-resource and render-pass tier fields
/// are required to keep the ABI layout up to `RaytracingTier`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)]
struct D3D12FeatureDataD3D12Options5 {
    srv_only_tiled_resource_tier3: i32,
    render_passes_tier: u32,
    raytracing_tier: u32,
}

type EnumAdapters1Fn =
    unsafe extern "system" fn(*mut IDXGIFactory1, u32, *mut *mut IDXGIAdapter1) -> HRESULT;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostAdapterInfo {
    pub name: String,
    pub vendor_id: u32,
    pub device_id: u32,
    pub adapter_index: u32,
    pub adapter_luid: u64,
    pub dedicated_vram_mb: u64,
    pub shared_system_memory_mb: u64,
    /// DXGI `QueryVideoMemoryInfo` snapshot for `LOCAL` and `NON_LOCAL` segments.
    pub video_memory: Option<DxgiVideoMemoryInfo>,
    /// Deterministic cache-key digest; see [`driver_fingerprint`].
    pub driver_fingerprint: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostGpuProbe {
    pub adapter: HostAdapterInfo,
    pub feature_level: u32,
    pub mesh_shader_tier: u32,
    pub raytracing_tier: u32,
    pub resource_binding_tier: u32,
    pub wave_lane_count_min: u32,
    pub wave_lane_count_max: u32,
    pub wave64_required: bool,
    pub highest_shader_model: u32,
    pub supports_sm66: bool,
    pub device_created: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GpuProbeError {
    Unavailable(String),
}

impl fmt::Display for GpuProbeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable(msg) => write!(f, "host GPU probe unavailable: {msg}"),
        }
    }
}

impl std::error::Error for GpuProbeError {}

pub fn mesh_tier_label(tier: u32) -> String {
    match tier {
        D3D12_MESH_SHADER_TIER_NOT_SUPPORTED => "not_supported".to_owned(),
        D3D12_MESH_SHADER_TIER_1 => "tier_1".to_owned(),
        other => format!("raw_{other}"),
    }
}

pub fn raytracing_tier_label(tier: u32) -> String {
    match tier {
        D3D12_RAYTRACING_TIER_NOT_SUPPORTED => "not_supported".to_owned(),
        D3D12_RAYTRACING_TIER_1_0 => "1.0".to_owned(),
        D3D12_RAYTRACING_TIER_1_1 => "1.1".to_owned(),
        D3D12_RAYTRACING_TIER_1_2 => "1.2".to_owned(),
        other => format!("raw_{other}"),
    }
}

fn bytes_to_mib(bytes: u64) -> u64 {
    bytes / (1024 * 1024)
}

fn enum_adapters1_fn(factory: &ComPtr<IDXGIFactory1>) -> EnumAdapters1Fn {
    // SAFETY: `factory` owns a live `IDXGIFactory1`, so its vtable pointer is
    // valid and slot 12 is `IDXGIFactory1::EnumAdapters1`.
    let slot = unsafe { (*(*factory.as_ptr()).vtbl).enum_adapters1 };
    // SAFETY: `OpaqueSlot` and `EnumAdapters1Fn` are both `extern "system"`
    // function pointers; slot 12 has the `EnumAdapters1` ABI.
    unsafe { core::mem::transmute::<OpaqueSlot, EnumAdapters1Fn>(slot) }
}

fn adapter_desc(adapter: &ComPtr<IDXGIAdapter1>) -> Option<DxgiAdapterDesc> {
    let mut desc = DxgiAdapterDesc::default();
    // SAFETY: `adapter` owns a live `IDXGIAdapter1`; `IDXGIAdapter1` inherits
    // `IDXGIAdapter` whose slot 8 `GetDesc` writes `DXGI_ADAPTER_DESC`.
    let hr = unsafe {
        ((*(*adapter.as_ptr()).vtbl).base.get_desc)(
            adapter.as_ptr() as *mut IDXGIAdapter,
            &mut desc as *mut DxgiAdapterDesc,
        )
    };
    if hr >= 0 {
        Some(desc)
    } else {
        None
    }
}

fn query_adapter_video_memory(adapter: &ComPtr<IDXGIAdapter1>) -> Option<DxgiVideoMemoryInfo> {
    let mut adapter3: *mut c_void = ptr::null_mut();
    // SAFETY: `adapter` owns a live `IDXGIAdapter1` (inheriting `IUnknown`).
    // `IID_IDXGI_ADAPTER3` matches `IDXGIAdapter3`; `adapter3` is writable.
    let hr = unsafe {
        ((*(*adapter.as_ptr()).vtbl).base.base.base.query_interface)(
            adapter.as_ptr() as *mut IUnknown,
            &IID_IDXGI_ADAPTER3,
            &mut adapter3,
        )
    };
    if hr < 0 || adapter3.is_null() {
        return None;
    }
    // SAFETY: `QueryInterface` succeeded with `IID_IDXGI_ADAPTER3` and returned
    // one owning COM reference. Release it on all exit paths via `ComPtr`.
    let adapter3 = unsafe { ComPtr::<IUnknown>::from_raw(adapter3 as *mut IUnknown) }?;
    // SAFETY: `adapter3` is a live `IDXGIAdapter3`; slot 14 is
    // `IDXGIAdapter3::QueryVideoMemoryInfo`.
    let query_fn: QueryVideoMemoryInfoFn = unsafe {
        let vtbl = *(adapter3.as_ptr() as *const *const usize);
        let slot = *vtbl.add(SLOT_DXGI_ADAPTER3_QUERY_VIDEO_MEMORY_INFO);
        core::mem::transmute::<usize, QueryVideoMemoryInfoFn>(slot)
    };
    let mut local = DxgiQueryVideoMemoryInfo::default();
    let mut non_local = DxgiQueryVideoMemoryInfo::default();
    // SAFETY: `adapter3` is live, node index is 0, segment groups match
    // `dxgi1_4.h`, and both output structs are valid and writable.
    let hr_local = unsafe {
        query_fn(
            adapter3.as_ptr() as *mut c_void,
            0,
            DXGI_MEMORY_SEGMENT_GROUP_LOCAL,
            &mut local,
        )
    };
    // SAFETY: same live `IDXGIAdapter3` contract as above.
    let hr_non_local = unsafe {
        query_fn(
            adapter3.as_ptr() as *mut c_void,
            0,
            DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL,
            &mut non_local,
        )
    };
    if hr_local < 0 && hr_non_local < 0 {
        return None;
    }
    Some(DxgiVideoMemoryInfo {
        local_budget_mb: if hr_local >= 0 {
            bytes_to_mib(local.budget)
        } else {
            0
        },
        local_usage_mb: if hr_local >= 0 {
            bytes_to_mib(local.current_usage)
        } else {
            0
        },
        non_local_budget_mb: if hr_non_local >= 0 {
            bytes_to_mib(non_local.budget)
        } else {
            0
        },
        non_local_usage_mb: if hr_non_local >= 0 {
            bytes_to_mib(non_local.current_usage)
        } else {
            0
        },
    })
}

/// Queries live DXGI `LOCAL` and `NON_LOCAL` video memory usage for the adapter
/// matching `adapter_luid`. Uses only dynamic `dxgi.dll` loading.
pub fn query_host_video_memory_by_luid(adapter_luid: u64) -> Option<DxgiVideoMemoryInfo> {
    let dxgi = RealDxgi::load().ok()?;
    let create_factory1 = dxgi.create_factory1?;
    let mut factory_raw: *mut c_void = ptr::null_mut();
    // SAFETY: `create_factory1` was resolved from `System32\dxgi.dll`;
    // `IID_IDXGI_FACTORY4` matches `IDXGIFactory4`; `factory_raw` is writable.
    let hr = unsafe { create_factory1(&IID_IDXGI_FACTORY4, &mut factory_raw) };
    if hr < 0 || factory_raw.is_null() {
        return None;
    }
    // SAFETY: `CreateDXGIFactory1` returned one owning reference to `IDXGIFactory4`.
    let factory4 = unsafe { ComPtr::<IDXGIFactory4>::from_raw(factory_raw as *mut IDXGIFactory4) }?;
    let luid = mh_d3d12_raw::types::Luid {
        low_part: adapter_luid as u32,
        high_part: (adapter_luid >> 32) as i32,
    };
    let mut adapter_raw: *mut c_void = ptr::null_mut();
    // SAFETY: `factory4` owns a live `IDXGIFactory4`; `EnumAdapterByLuid` writes
    // one owning `IDXGIAdapter1` reference when it succeeds.
    let hr = unsafe {
        ((*(*factory4.as_ptr()).vtbl).enum_adapter_by_luid)(
            factory4.as_ptr(),
            luid,
            &mh_d3d12_raw::guids::IID_IDXGI_ADAPTER1,
            &mut adapter_raw,
        )
    };
    if hr < 0 || adapter_raw.is_null() {
        return None;
    }
    // SAFETY: `EnumAdapterByLuid` succeeded with `IID_IDXGI_ADAPTER1`.
    let adapter = unsafe { ComPtr::<IDXGIAdapter1>::from_raw(adapter_raw as *mut IDXGIAdapter1) }?;
    query_adapter_video_memory(&adapter)
}

fn create_device_for_adapter(
    create_device: PfnD3D12CreateDevice,
    adapter: &ComPtr<IDXGIAdapter1>,
) -> Option<(ComPtr<ID3D12Device>, D3DFeatureLevel)> {
    for level in [
        D3D_FEATURE_LEVEL_12_2,
        D3D_FEATURE_LEVEL_12_1,
        D3D_FEATURE_LEVEL_12_0,
    ] {
        let mut raw: *mut c_void = ptr::null_mut();
        // SAFETY: `create_device` was resolved from `System32\d3d12.dll`;
        // `adapter` is a live `IDXGIAdapter1` passed as `IUnknown`;
        // `IID_ID3D12_DEVICE` matches `ID3D12Device`; `raw` is writable.
        let hr = unsafe {
            create_device(
                adapter.as_ptr() as *mut IUnknown,
                level,
                &IID_ID3D12_DEVICE,
                &mut raw,
            )
        };
        if hr >= 0 && !raw.is_null() {
            // SAFETY: `D3D12CreateDevice` succeeded with `IID_ID3D12_DEVICE`
            // and returned one owning reference to an `ID3D12Device`.
            let device = unsafe { ComPtr::<ID3D12Device>::from_raw(raw as *mut ID3D12Device) };
            if let Some(device) = device {
                return Some((device, level));
            }
        }
    }
    None
}

fn check_feature_support(
    device: &ComPtr<ID3D12Device>,
    feature: u32,
    data: *mut c_void,
    data_size: u32,
) -> HRESULT {
    // SAFETY: `device` owns a live `ID3D12Device`; `data` points to a writable
    // feature-support struct of `data_size` bytes matching `feature`.
    unsafe {
        ((*(*device.as_ptr()).vtbl).check_feature_support)(
            device.as_ptr(),
            feature,
            data,
            data_size,
        )
    }
}

/// FNV-1a 64-bit offset basis and prime.
const FNV1A64_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
const FNV1A64_PRIME: u64 = 0x0000_0100_0000_01b3;
const FINGERPRINT_DOMAIN: &[u8] = b"atole-gpu-fingerprint-v1";

fn fnv1a64_update(mut hash: u64, bytes: &[u8]) -> u64 {
    for &byte in bytes {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(FNV1A64_PRIME);
    }
    hash
}

/// Deterministic shader-cache fingerprint.
///
/// Hashes (FNV-1a 64) a fixed domain tag, `vendor_id`, `device_id`,
/// `adapter_index`, the pinned Agility SDK release
/// ([`crate::agility::AGILITY_SDK_RELEASE`]) and, when available, the
/// `D3D12Core.dll` file identity as `(length, mtime_nanos_since_epoch)`.
/// No filesystem path is hashed or exposed, so the digest is stable across
/// runs and machines with the same inputs and changes if the adapter identity,
/// Agility release or runtime DLL bytes/timestamp change. Missing metadata is
/// encoded as an explicit `0` tag so the probe never fails on a missing DLL.
pub fn driver_fingerprint(
    vendor_id: u32,
    device_id: u32,
    adapter_index: u32,
    core_dll_identity: Option<(u64, u64)>,
) -> u64 {
    let mut hash = FNV1A64_OFFSET_BASIS;
    hash = fnv1a64_update(hash, FINGERPRINT_DOMAIN);
    hash = fnv1a64_update(hash, &vendor_id.to_le_bytes());
    hash = fnv1a64_update(hash, &device_id.to_le_bytes());
    hash = fnv1a64_update(hash, &adapter_index.to_le_bytes());
    hash = fnv1a64_update(hash, crate::agility::AGILITY_SDK_RELEASE.as_bytes());
    match core_dll_identity {
        Some((len, mtime_nanos)) => {
            hash = fnv1a64_update(hash, &[1]);
            hash = fnv1a64_update(hash, &len.to_le_bytes());
            hash = fnv1a64_update(hash, &mtime_nanos.to_le_bytes());
        }
        None => {
            hash = fnv1a64_update(hash, &[0]);
        }
    }
    hash
}

fn core_dll_identity_at(core_dll: &Path) -> Option<(u64, u64)> {
    let meta = std::fs::metadata(core_dll).ok()?;
    if !meta.is_file() {
        return None;
    }
    let mtime_nanos = meta
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|dur| dur.as_nanos() as u64)
        .unwrap_or(0);
    Some((meta.len(), mtime_nanos))
}

fn resolved_core_dll_identity() -> Option<(u64, u64)> {
    let dir = crate::agility::resolve_runtime_dir();
    core_dll_identity_at(&dir.join("D3D12Core.dll"))
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct DeviceCaps {
    mesh_shader_tier: u32,
    raytracing_tier: u32,
    resource_binding_tier: u32,
    wave_lane_count_min: u32,
    wave_lane_count_max: u32,
    highest_shader_model: u32,
}

fn query_highest_shader_model(device: &ComPtr<ID3D12Device>) -> u32 {
    // `CheckFeatureSupport(D3D12_FEATURE_SHADER_MODEL)` clamps the requested
    // model down to the highest supported one. Probe from the SDK ceiling and
    // fall back to lower requests if an older runtime rejects a newer value.
    for requested in [
        D3D_SHADER_MODEL_6_9,
        D3D_SHADER_MODEL_6_8,
        D3D_SHADER_MODEL_6_7,
        D3D_SHADER_MODEL_6_6,
        D3D_SHADER_MODEL_6_5,
        D3D_SHADER_MODEL_6_0,
    ] {
        let mut data = D3D12FeatureDataShaderModel {
            highest_shader_model: requested,
        };
        let hr = check_feature_support(
            device,
            D3D12_FEATURE_SHADER_MODEL,
            (&mut data as *mut D3D12FeatureDataShaderModel).cast::<c_void>(),
            size_of::<D3D12FeatureDataShaderModel>() as u32,
        );
        if hr >= 0 {
            return data.highest_shader_model;
        }
    }
    0
}

fn query_device_caps(device: &ComPtr<ID3D12Device>) -> DeviceCaps {
    let mut caps = DeviceCaps::default();

    let mut options7 = D3D12FeatureDataD3D12Options7::default();
    let hr7 = check_feature_support(
        device,
        D3D12_FEATURE_D3D12_OPTIONS7,
        (&mut options7 as *mut D3D12FeatureDataD3D12Options7).cast::<c_void>(),
        size_of::<D3D12FeatureDataD3D12Options7>() as u32,
    );
    if hr7 >= 0 {
        caps.mesh_shader_tier = options7.mesh_shader_tier;
    }

    let mut options5 = D3D12FeatureDataD3D12Options5::default();
    let hr5 = check_feature_support(
        device,
        D3D12_FEATURE_D3D12_OPTIONS5,
        (&mut options5 as *mut D3D12FeatureDataD3D12Options5).cast::<c_void>(),
        size_of::<D3D12FeatureDataD3D12Options5>() as u32,
    );
    if hr5 >= 0 {
        caps.raytracing_tier = options5.raytracing_tier;
    }

    let mut options = D3D12FeatureDataD3D12Options::default();
    let hr_options = check_feature_support(
        device,
        D3D12_FEATURE_D3D12_OPTIONS,
        (&mut options as *mut D3D12FeatureDataD3D12Options).cast::<c_void>(),
        size_of::<D3D12FeatureDataD3D12Options>() as u32,
    );
    if hr_options >= 0 {
        caps.resource_binding_tier = options.resource_binding_tier;
    }

    let mut options1 = D3D12FeatureDataD3D12Options1::default();
    let hr1 = check_feature_support(
        device,
        D3D12_FEATURE_D3D12_OPTIONS1,
        (&mut options1 as *mut D3D12FeatureDataD3D12Options1).cast::<c_void>(),
        size_of::<D3D12FeatureDataD3D12Options1>() as u32,
    );
    if hr1 >= 0 {
        caps.wave_lane_count_min = options1.wave_lane_count_min;
        caps.wave_lane_count_max = options1.wave_lane_count_max;
    }

    caps.highest_shader_model = query_highest_shader_model(device);
    caps
}

pub fn probe_host() -> Result<HostGpuProbe, GpuProbeError> {
    probe_host_with_device().map(|(_, probe)| probe)
}

/// Probes the first D3D12-capable adapter and keeps the owning
/// `ID3D12Device` alive for the host D3D12 layer (Hito 3).
pub(crate) fn probe_host_with_device(
) -> Result<(ComPtr<ID3D12Device>, HostGpuProbe), GpuProbeError> {
    let dxgi =
        RealDxgi::load().map_err(|err| GpuProbeError::Unavailable(format!("dxgi: {err}")))?;
    let d3d = RealD3D12::load(ptr::null_mut())
        .map_err(|err| GpuProbeError::Unavailable(format!("d3d12: {err}")))?;
    let debug_enabled =
        cfg!(test) || std::env::var_os("ATOLE_D3D12_DEBUG").is_some();
    if debug_enabled {
        let _ = crate::dxil_validation::enable_debug_layer(&d3d);
    }
    let create_factory1 = dxgi
        .create_factory1
        .ok_or_else(|| GpuProbeError::Unavailable("CreateDXGIFactory1 missing".to_owned()))?;
    let create_device = d3d
        .create_device
        .ok_or_else(|| GpuProbeError::Unavailable("D3D12CreateDevice missing".to_owned()))?;

    let mut factory_raw: *mut c_void = ptr::null_mut();
    // SAFETY: `create_factory1` was resolved from `System32\dxgi.dll`;
    // `IID_IDXGI_FACTORY1` matches `IDXGIFactory1`; `factory_raw` is writable.
    let hr = unsafe { create_factory1(&IID_IDXGI_FACTORY1, &mut factory_raw) };
    if hr < 0 || factory_raw.is_null() {
        return Err(GpuProbeError::Unavailable(format!(
            "CreateDXGIFactory1 failed (0x{:08x})",
            hr as u32
        )));
    }
    // SAFETY: `CreateDXGIFactory1` succeeded with `IID_IDXGI_FACTORY1` and
    // returned one owning reference to an `IDXGIFactory1`.
    let factory = unsafe { ComPtr::<IDXGIFactory1>::from_raw(factory_raw as *mut IDXGIFactory1) }
        .ok_or_else(|| GpuProbeError::Unavailable("null IDXGIFactory1".to_owned()))?;

    let core_dll_identity = resolved_core_dll_identity();
    let enum_adapters1 = enum_adapters1_fn(&factory);
    let mut index: u32 = 0;
    loop {
        let mut adapter_raw: *mut IDXGIAdapter1 = ptr::null_mut();
        // SAFETY: `factory` owns a live `IDXGIFactory1`; `enum_adapters1` is
        // its slot 12 `EnumAdapters1`; `adapter_raw` is writable.
        let hr = unsafe { enum_adapters1(factory.as_ptr(), index, &mut adapter_raw) };
        if hr < 0 || adapter_raw.is_null() {
            break;
        }
        // SAFETY: `EnumAdapters1` returned one owning reference to an
        // `IDXGIAdapter1`.
        let adapter = unsafe { ComPtr::<IDXGIAdapter1>::from_raw(adapter_raw) };
        let Some(adapter) = adapter else {
            break;
        };
        let adapter_index = index;
        index = index.saturating_add(1);

        let Some((device, feature_level)) = create_device_for_adapter(create_device, &adapter)
        else {
            continue;
        };
        if debug_enabled {
            crate::dxil_validation::quiet_debug_layer(device.as_ptr().cast::<std::ffi::c_void>());
        }
        let desc = adapter_desc(&adapter).unwrap_or_default();
        let video_memory = query_adapter_video_memory(&adapter);
        let caps = query_device_caps(&device);
        let driver_fingerprint = driver_fingerprint(
            desc.vendor_id,
            desc.device_id,
            adapter_index,
            core_dll_identity,
        );

        return Ok((
            device,
            HostGpuProbe {
                adapter: HostAdapterInfo {
                    name: desc.description_string(),
                    vendor_id: desc.vendor_id,
                    device_id: desc.device_id,
                    adapter_index,
                    adapter_luid: desc.adapter_luid.pack_u64(),
                    dedicated_vram_mb: bytes_to_mib(desc.dedicated_video_memory as u64),
                    shared_system_memory_mb: bytes_to_mib(desc.shared_system_memory as u64),
                    video_memory,
                    driver_fingerprint,
                },
                feature_level,
                mesh_shader_tier: caps.mesh_shader_tier,
                raytracing_tier: caps.raytracing_tier,
                resource_binding_tier: caps.resource_binding_tier,
                wave_lane_count_min: caps.wave_lane_count_min,
                wave_lane_count_max: caps.wave_lane_count_max,
                wave64_required: caps.wave_lane_count_min >= 64,
                highest_shader_model: caps.highest_shader_model,
                supports_sm66: caps.highest_shader_model >= D3D_SHADER_MODEL_6_6,
                device_created: true,
            },
        ));
    }

    Err(GpuProbeError::Unavailable(
        "no D3D12-capable adapter".to_owned(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mesh_tier_labels() {
        assert_eq!(mesh_tier_label(0), "not_supported");
        assert_eq!(mesh_tier_label(10), "tier_1");
        assert_eq!(mesh_tier_label(7), "raw_7");
        assert_eq!(mesh_tier_label(u32::MAX), format!("raw_{}", u32::MAX));
    }

    #[test]
    fn raytracing_tier_labels() {
        assert_eq!(raytracing_tier_label(0), "not_supported");
        assert_eq!(raytracing_tier_label(10), "1.0");
        assert_eq!(raytracing_tier_label(11), "1.1");
        assert_eq!(raytracing_tier_label(12), "1.2");
        assert_eq!(raytracing_tier_label(9), "raw_9");
        assert_eq!(raytracing_tier_label(99), "raw_99");
    }

    #[test]
    fn options5_struct_layout_matches_sdk() {
        assert_eq!(size_of::<D3D12FeatureDataD3D12Options5>(), 12);
        assert_eq!(size_of::<D3D12FeatureDataD3D12Options7>(), 8);
    }

    #[test]
    fn options_and_shader_model_struct_layouts_match_sdk() {
        assert_eq!(size_of::<D3D12FeatureDataD3D12Options>(), 60);
        assert_eq!(size_of::<D3D12FeatureDataD3D12Options1>(), 24);
        assert_eq!(size_of::<D3D12FeatureDataShaderModel>(), 4);
        assert_eq!(size_of::<DxgiQueryVideoMemoryInfo>(), 32);
    }

    #[test]
    fn driver_fingerprint_is_deterministic_and_sensitive() {
        let base = driver_fingerprint(0x1002, 0x15e7, 0, Some((123_456, 42)));
        assert_eq!(
            base,
            driver_fingerprint(0x1002, 0x15e7, 0, Some((123_456, 42)))
        );
        assert_ne!(
            base,
            driver_fingerprint(0x1002, 0x15e7, 1, Some((123_456, 42)))
        );
        assert_ne!(
            base,
            driver_fingerprint(0x1002, 0x15e6, 0, Some((123_456, 42)))
        );
        assert_ne!(
            base,
            driver_fingerprint(0x10de, 0x15e7, 0, Some((123_456, 42)))
        );
        assert_ne!(
            base,
            driver_fingerprint(0x1002, 0x15e7, 0, Some((123_457, 42)))
        );
        assert_ne!(
            base,
            driver_fingerprint(0x1002, 0x15e7, 0, Some((123_456, 43)))
        );
        assert_ne!(base, driver_fingerprint(0x1002, 0x15e7, 0, None));

        let missing = driver_fingerprint(0x1002, 0x15e7, 0, None);
        assert_eq!(missing, driver_fingerprint(0x1002, 0x15e7, 0, None));
    }

    #[test]
    fn core_dll_identity_tracks_metadata_and_missing_file() {
        let dir =
            std::env::temp_dir().join(format!("atole-core-gpu-fingerprint-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let dll = dir.join("D3D12Core.dll");
        assert!(core_dll_identity_at(&dll).is_none());
        std::fs::write(&dll, b"one").unwrap();
        let first = core_dll_identity_at(&dll).expect("identity after write");
        assert_eq!(first.0, 3);
        std::fs::write(&dll, b"second-bytes").unwrap();
        let second = core_dll_identity_at(&dll).expect("identity after rewrite");
        assert_eq!(second.0, 12);
        let fp1 = driver_fingerprint(0x1002, 0x15e7, 0, Some(first));
        let fp2 = driver_fingerprint(0x1002, 0x15e7, 0, Some(second));
        assert_ne!(fp1, fp2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bytes_convert_to_mib() {
        assert_eq!(bytes_to_mib(0), 0);
        assert_eq!(bytes_to_mib(1024 * 1024 - 1), 0);
        assert_eq!(bytes_to_mib(1024 * 1024), 1);
        assert_eq!(bytes_to_mib(512 * 1024 * 1024), 512);
        assert_eq!(bytes_to_mib(8 * 1024 * 1024 * 1024), 8192);
    }

    #[test]
    fn probe_host_returns_result_without_panicking() {
        match probe_host() {
            Ok(probe) => {
                assert!(probe.device_created);
                eprintln!(
                    "probe ok: vendor=0x{:04x} device=0x{:04x} index={} luid=0x{:016x} fp=0x{:016x} vram_mb={} shared_mb={} fl=0x{:04x} mesh={} ({}) rt={} ({}) rbtier={} wave_min={} wave_max={} wave64={} sm=0x{:x} sm66={}",
                    probe.adapter.vendor_id,
                    probe.adapter.device_id,
                    probe.adapter.adapter_index,
                    probe.adapter.adapter_luid,
                    probe.adapter.driver_fingerprint,
                    probe.adapter.dedicated_vram_mb,
                    probe.adapter.shared_system_memory_mb,
                    probe.feature_level,
                    probe.mesh_shader_tier,
                    mesh_tier_label(probe.mesh_shader_tier),
                    probe.raytracing_tier,
                    raytracing_tier_label(probe.raytracing_tier),
                    probe.resource_binding_tier,
                    probe.wave_lane_count_min,
                    probe.wave_lane_count_max,
                    probe.wave64_required,
                    probe.highest_shader_model,
                    probe.supports_sm66,
                );
            }
            Err(err) => {
                assert!(!err.to_string().is_empty());
                eprintln!("probe unavailable: {err}");
            }
        }
    }
}
