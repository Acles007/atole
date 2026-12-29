//! Host D3D12 device layer (Hito 3 + Hito 4 mesh hot path).
//!
//! * Creates one real Agility `1.620.2` `ID3D12Device` (via [`crate::gpu`])
//!   and exposes an extra owning reference to `D3D12XboxCreateDevice`.
//! * Patches the device object's vtable pointer in place with a private copy
//!   (PC slots 0..83 copied, console slots >=83 explicit) whose hooks cover:
//!   legacy PSO creation (10/11), root-signature registration (16),
//!   command-signature registration (41), stream/console pipeline creation
//!   (47/86), console command-list creation (73), console queue creation
//!   (8/48) and heap properties (26). Mesh/amplification pipelines and
//!   `DispatchMesh`/`ExecuteIndirect` are routed in-process to `atole-mh`
//!   (`crate::mh_bridge`), never through a `d3d12.dll` proxy DLL.
//! * Translates GFX10 console shaders per stage (`larp_shader`), applies
//!   `shaders/replace` replacements and persists final `HostShader`s
//!   (serialized with magic `HSH1`) in the versioned shader cache.
//! * Builds the combined host root signature (`D3D12_ROOT_SIGNATURE_DESC1`
//!   v1.1) for graphics or compute pipelines and creates it with the real
//!   device.
//!
//! The root-constants/heap scheme follows `refs/vodka`'s `pipeline/host.rs`
//! and `atole-shader`'s `emit/host.rs`:
//! * user data at `b0, space0` (one union root parameter, `Num32BitValues =
//!   max(user_data_dwords)` across stages, rounded to 4 dwords);
//! * root CBVs/SRVs/UAVs at `space1`, deduplicated by `(kind, slot)`; a root
//!   SRV at `SLOT_TABLES` and root UAVs below 64 become one-view descriptor
//!   tables exactly as upstream;
//! * promoted table SRVs/UAVs/samplers at `PROMOTED_TABLE_SRV_SPACE` (space2),
//!   preserving `promoted_bundle` grouping;
//! * union of immediate samplers by register index (`s<n> space0`) as static
//!   samplers; conflicting declarations between stages are rejected;
//! * heaps directly indexed plus `DENY_*_ROOT_ACCESS` for absent stages.
//!
//! `LARP_SHADER_OPT`, `larp_shader::SWITCHES`, the active replacement folder
//! identity, the translator version and the AMD/no-DXR policy are hashed into
//! the cache key flags digest, so changing any of them causes a cache miss
//! instead of reusing incompatible DXIL.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::c_void;
use std::fmt::Write as _;
use std::mem::{offset_of, size_of};
use std::panic::AssertUnwindSafe;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use atole_amd_fallback::{AmdPolicy, ShadowSkip};
use atole_shader_replace::{ApplyOptions, ApplyOutcome, Replacements, WAVE32_UNSUPPORTED_REASON};
use larp_shader::emit::{
    HostShader, StaticSampler, UserData, PROMOTED_CBV_BASE, PROMOTED_SRV_BASE,
    PROMOTED_TABLE_SRV_SPACE, ROOT_CBV_SPACE, SAMPLER_SPACE, SLOT_TABLES, USER_DATA_SPACE,
    USER_PROMOTED_SRV_SHIFTS,
};
use larp_shader::{HwStage, RootType};
use mh_d3d12_raw::com::ComPtr;
use mh_d3d12_raw::guids::{IID_ID3D12_DESCRIPTOR_HEAP, IID_ID3D12_ROOT_SIGNATURE};
use mh_d3d12_raw::loader::{RealD3D12, PfnD3D12SerializeVersionedRootSignature};
use mh_d3d12_raw::types::{
    D3D12CommandSignatureDesc, D3D12CpuDescriptorHandle, D3D12GpuDescriptorHandle,
    D3D12PipelineStateStreamDesc,
};
use mh_d3d12_raw::vtables::{ID3D12Device, ID3D12RootSignature, ID3DBlob};
use windows_sys::core::{GUID, HRESULT};
use windows_sys::Win32::Foundation::{E_FAIL, E_INVALIDARG, E_NOINTERFACE, E_NOTIMPL, E_OUTOFMEMORY};

use crate::console_list::{self, ConsoleListDesc};
use crate::console_heap::GpuHandleTranslation;
use crate::console_queue;
use crate::gpu::{self, HostGpuProbe};
use crate::logging;
use crate::mh_bridge::{self, DeviceSlots};
use crate::shader_cache::{
    compute_flags_digest, current_agility_version, ShaderCache, ShaderCacheKey, MAX_PAYLOAD_BYTES,
};

/// Version tag of the translator + no-DXR miss semantics; part of the cache
/// flags digest.
pub const TRANSLATOR_VERSION: &str = "atole-shader-v0.9.2+miss1+wave32cap1";

/// Leading `ID3D12Device` vtable slots in the private copy. Agility SDK
/// `1.620.2` exposes `ID3D12Device16` (104 real PC slots, 0..103); older
/// runtimes expose fewer (Device15: 94, Device14: 83). Slots beyond the
/// runtime's real PC table are console-only and default to a fail-closed
/// logging stub unless explicitly hooked.
const VTABLE_SLOTS: usize = 160;
const DEFAULT_PC_DEVICE_VTABLE_SLOTS: usize = 83;
const DEVICE15_PC_DEVICE_VTABLE_SLOTS: usize = 94;
const MAX_PC_DEVICE_VTABLE_SLOTS: usize = 104;
const IID_ID3D12_DEVICE14: GUID = GUID {
    data1: 0x5f6e_592d,
    data2: 0xd895,
    data3: 0x44c2,
    data4: [0x8e, 0x4a, 0x88, 0xad, 0x49, 0x26, 0xd3, 0x23],
};
const IID_ID3D12_DEVICE15: GUID = GUID {
    data1: 0x76cf_f76f,
    data2: 0x1e9b,
    data3: 0x4450,
    data4: [0x8c, 0xdc, 0x34, 0xf1, 0xaf, 0x78, 0x8e, 0x5b],
};
const IID_ID3D12_DEVICE16: GUID = GUID {
    data1: 0xb34a_50dd,
    data2: 0xe102,
    data3: 0x428f,
    data4: [0x82, 0xa0, 0x82, 0x29, 0x4a, 0x27, 0xbb, 0xe6],
};
const SLOT_ADD_REF: usize = 1;
const SLOT_CREATE_GRAPHICS_PSO: usize = 10;
const SLOT_CREATE_COMPUTE_PSO: usize = 11;
const SLOT_CREATE_COMMAND_LIST: usize = 12;
const SLOT_CHECK_FEATURE_SUPPORT: usize = 13;
const SLOT_CREATE_ROOT_SIGNATURE: usize = 16;
const SLOT_CREATE_COMMAND_QUEUE: usize = 8;
const SLOT_CREATE_COMMAND_ALLOCATOR: usize = 9;
const SLOT_CREATE_DESCRIPTOR_HEAP: usize = 14;
const SLOT_GET_DESCRIPTOR_INCREMENT_SIZE: usize = 15;
const SLOT_CREATE_CONSTANT_BUFFER_VIEW: usize = 17;
const SLOT_CREATE_SHADER_RESOURCE_VIEW: usize = 18;
const SLOT_CREATE_UNORDERED_ACCESS_VIEW: usize = 19;
const SLOT_CREATE_RENDER_TARGET_VIEW: usize = 20;
const SLOT_CREATE_DEPTH_STENCIL_VIEW: usize = 21;
const SLOT_CREATE_SAMPLER: usize = 22;
const SLOT_COPY_DESCRIPTORS: usize = 23;
const SLOT_COPY_DESCRIPTORS_SIMPLE: usize = 24;
const SLOT_GET_RESOURCE_ALLOCATION_INFO: usize = 25;
const SLOT_GET_CUSTOM_HEAP_PROPERTIES: usize = 26;
const SLOT_CREATE_COMMITTED_RESOURCE: usize = 27;
const SLOT_CREATE_HEAP: usize = 28;
const SLOT_CREATE_PLACED_RESOURCE: usize = 29;
const SLOT_CONSOLE_UNKNOWN_PIPELINE_57: usize = 57;
const SLOT_CONSOLE_CREATE_SAMPLER_X: usize = 61;
const SLOT_CONSOLE_CREATE_COMPUTE_X: usize = 62;
const SLOT_CONSOLE_UNKNOWN_PIPELINE_67: usize = 67;
const SLOT_CONSOLE_CREATE_PLACED_SRV: usize = 70;
const SLOT_CONSOLE_CREATE_PLACED_UAV: usize = 71;
const SLOT_CONSOLE_GET_RESOURCE_ALLOCATION_INFO2: usize = 108;
const SLOT_CONSOLE_REGISTER_PAGE_POOL: usize = 74;
const SLOT_CONSOLE_UNREGISTER_PAGE_POOL: usize = 75;
const SLOT_CREATE_FENCE: usize = 36;
const SLOT_CREATE_COMMAND_SIGNATURE: usize = 41;
const SLOT_CREATE_PIPELINE_STATE: usize = 47;
const SLOT_CREATE_COMMAND_QUEUE_X: usize = 48;
const SLOT_CREATE_COMMAND_LIST_X: usize = 73;
/// Console device table `pipeline::create_stream` (refs/vodka device.rs:415).
const SLOT_CREATE_PIPELINE_STATE_CONSOLE: usize = 86;
/// Console device slots beyond the PC table (refs/vodka device.rs).
const SLOT_CREATE_COMMITTED_RESOURCE_X: usize = 76;
const SLOT_FRAME_SET_INTERVAL: usize = 78;
const SLOT_FRAME_SCHEDULE: usize = 79;
const SLOT_FRAME_WAIT: usize = 80;
const SLOT_FRAME_STATISTICS: usize = 81;
const SLOT_CONSOLE_CREATE_COMMITTED3: usize = 127;
const SLOT_CONSOLE_CREATE_AT_ADDRESS: usize = 133;
const SLOT_CONSOLE_DEBUG_FILTER: usize = 69;

/// Opt-in diagnostic: replace every unowned vtable slot (3..95 except the
/// PSO/root-signature hooks) with a logging stub that returns `E_NOTIMPL`.
/// Keeps the real `IUnknown` slots 0..2 and the hooks at 10/11/47.
const TRACE_DEVICE_SLOTS_ENV: &str = "ATOLE_TRACE_DEVICE_SLOTS";

fn trace_mesh_hooks() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var_os("ATOLE_TRACE_MESH_HOOKS").is_some_and(|v| v != "0" && !v.is_empty())
    })
}

fn trace_device_slots_enabled() -> bool {
    match std::env::var_os(TRACE_DEVICE_SLOTS_ENV) {
        Some(value) => !value.is_empty() && value != "0",
        None => false,
    }
}

/// Describes a code address as `module=<name> offset=0x.. addr=0x..` without
/// exposing a full local path.
fn describe_slot_target(addr: usize) -> String {
    if addr == 0 {
        return "null".to_owned();
    }
    use windows_sys::Win32::System::LibraryLoader::{
        GetModuleFileNameW, GetModuleHandleExW,
    };
    const FROM_ADDRESS: u32 = 0x0000_0004;
    const UNCHANGED_REFCOUNT: u32 = 0x0000_0002;
    let mut module = ptr::null_mut();
    // SAFETY: FROM_ADDRESS treats `addr` as an address inside a loaded module;
    // with UNCHANGED_REFCOUNT no reference is taken and `module` is writable.
    let found = unsafe {
        GetModuleHandleExW(
            FROM_ADDRESS | UNCHANGED_REFCOUNT,
            addr as *const u16,
            &mut module,
        )
    };
    if found == 0 || module.is_null() {
        return format!("addr=0x{addr:x}");
    }
    let mut buf = [0u16; 260];
    // SAFETY: `module` is a live HMODULE and `buf` holds 260 writable WCHARs.
    let len = unsafe { GetModuleFileNameW(module, buf.as_mut_ptr(), buf.len() as u32) } as usize;
    let len = len.min(buf.len());
    let full = String::from_utf16_lossy(&buf[..len]);
    let name = full
        .rsplit(['\\', '/'])
        .next()
        .filter(|part| !part.is_empty())
        .unwrap_or("module");
    let offset = addr.wrapping_sub(module as usize);
    format!("module={name} offset=0x{offset:x} addr=0x{addr:x}")
}

macro_rules! fill_trace_stubs {
    ($table:ident, $($slot:literal),* $(,)?) => {
        $(
            {
                unsafe extern "system" fn trace_slot_stub(
                    _this: *mut c_void,
                    a1: usize,
                    a2: usize,
                    a3: usize,
                    a4: usize,
                ) -> isize {
                    static LOGGED: AtomicBool = AtomicBool::new(false);
                    if !LOGGED.swap(true, Ordering::Relaxed) {
                        logging::info(format_args!(
                            "stage=device_slot_call slot={} a1=0x{:x} a2=0x{:x} a3=0x{:x} a4=0x{:x}",
                            $slot, a1, a2, a3, a4
                        ));
                    }
                    E_NOTIMPL as isize
                }
                $table[$slot] = trace_slot_stub as *const () as usize;
            }
        )*
    };
}

/// Table of diagnostic stubs: non-zero entries replace original vtable slots.
fn trace_stub_table() -> &'static [usize; VTABLE_SLOTS] {
    static TABLE: OnceLock<[usize; VTABLE_SLOTS]> = OnceLock::new();
    TABLE.get_or_init(|| {
        let mut table = [0usize; VTABLE_SLOTS];
        fill_trace_stubs!(
            table, 3, 4, 5, 6, 7, 8, 9, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25,
            26, 27, 28, 29, 30, 31, 32, 33, 34, 35, 36, 37, 38, 39, 40, 41, 42, 43, 44, 45, 46, 48, 49,
            50, 51, 52, 53, 54, 55, 56, 57, 58, 59, 60, 61, 62, 63, 64, 65, 66, 67, 68, 69, 70, 71,
            72, 73, 74, 75, 76, 77, 78, 79, 80, 81, 82, 83, 84, 85, 86, 87, 88, 89, 90, 91, 92, 93,
            94, 95,
        );
        table
    })
}

/// Optional comma-separated allowlist of slots that keep their real/hooked
/// implementation while the rest of the trace stubs stay active. Used to walk
/// past slots the title genuinely needs to reach the next failure.
fn trace_allowlist() -> Vec<usize> {
    let Some(value) = std::env::var_os("ATOLE_TRACE_DEVICE_SLOTS_ALLOW") else {
        return Vec::new();
    };
    value
        .to_string_lossy()
        .split(',')
        .filter_map(|part| part.trim().parse::<usize>().ok())
        .filter(|slot| *slot < VTABLE_SLOTS)
        .collect()
}

// ---------------------------------------------------------------------------
// D3D12 ABI structs (Windows SDK 10.0.26100.0, MSVC x64)
// ---------------------------------------------------------------------------

const D3D_ROOT_SIGNATURE_VERSION_1_1: u32 = 2;

const D3D12_SHADER_VISIBILITY_ALL: u32 = 0;
const D3D12_SHADER_VISIBILITY_VERTEX: u32 = 1;
const D3D12_SHADER_VISIBILITY_HULL: u32 = 2;
const D3D12_SHADER_VISIBILITY_DOMAIN: u32 = 3;
const D3D12_SHADER_VISIBILITY_GEOMETRY: u32 = 4;
const D3D12_SHADER_VISIBILITY_PIXEL: u32 = 5;
const D3D12_SHADER_VISIBILITY_AMPLIFICATION: u32 = 6;
const D3D12_SHADER_VISIBILITY_MESH: u32 = 7;

const D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE: u32 = 0;
const D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS: u32 = 1;
const D3D12_ROOT_PARAMETER_TYPE_CBV: u32 = 2;
const D3D12_ROOT_PARAMETER_TYPE_SRV: u32 = 3;
const D3D12_ROOT_PARAMETER_TYPE_UAV: u32 = 4;

const D3D12_ROOT_DESCRIPTOR_FLAG_DATA_VOLATILE: u32 = 0x2;
const D3D12_ROOT_DESCRIPTOR_FLAG_DATA_STATIC_WHILE_SET_AT_EXECUTE: u32 = 0x4;

const D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT: u32 = 0x1;
const D3D12_ROOT_SIGNATURE_FLAG_DENY_VERTEX_SHADER_ROOT_ACCESS: u32 = 0x2;
const D3D12_ROOT_SIGNATURE_FLAG_DENY_HULL_SHADER_ROOT_ACCESS: u32 = 0x4;
const D3D12_ROOT_SIGNATURE_FLAG_DENY_DOMAIN_SHADER_ROOT_ACCESS: u32 = 0x8;
const D3D12_ROOT_SIGNATURE_FLAG_DENY_GEOMETRY_SHADER_ROOT_ACCESS: u32 = 0x10;
const D3D12_ROOT_SIGNATURE_FLAG_DENY_PIXEL_SHADER_ROOT_ACCESS: u32 = 0x20;
const D3D12_ROOT_SIGNATURE_FLAG_DENY_AMPLIFICATION_SHADER_ROOT_ACCESS: u32 = 0x100;
const D3D12_ROOT_SIGNATURE_FLAG_DENY_MESH_SHADER_ROOT_ACCESS: u32 = 0x200;
const D3D12_ROOT_SIGNATURE_FLAG_CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED: u32 = 0x400;
const D3D12_ROOT_SIGNATURE_FLAG_SAMPLER_HEAP_DIRECTLY_INDEXED: u32 = 0x800;

const D3D12_DESCRIPTOR_RANGE_TYPE_SRV: u32 = 0;
const D3D12_DESCRIPTOR_RANGE_TYPE_UAV: u32 = 1;
const D3D12_DESCRIPTOR_RANGE_TYPE_SAMPLER: u32 = 3;

const D3D12_DESCRIPTOR_RANGE_FLAG_DESCRIPTORS_VOLATILE: u32 = 0x1;
const D3D12_DESCRIPTOR_RANGE_FLAG_DATA_VOLATILE: u32 = 0x2;
const D3D12_DESCRIPTOR_RANGE_FLAG_DATA_STATIC_WHILE_SET_AT_EXECUTE: u32 = 0x4;
const D3D12_DESCRIPTOR_RANGE_FLAG_DESCRIPTORS_STATIC_KEEPING_BUFFER_BOUNDS_CHECKS: u32 = 0x10000;

const ROOT_SIGNATURE_DWORD_LIMIT: u32 = 64;

#[repr(C)]
#[derive(Clone, Copy)]
struct ShaderBytecode {
    p_shader_bytecode: *const c_void,
    bytecode_length: usize,
}

/// Strips console-only resource flags, converts console swizzle layout
/// encodings (`0x100 | mode`) into a PC `D3D12_TEXTURE_LAYOUT` value, and
/// remaps console-only/unsupported render-target/UAV formats to host stand-ins.
fn sanitize_resource_desc(d: &mut mh_d3d12_raw::types::D3D12ResourceDesc) {
    // Console-only DXGI format codes (118..120) must be translated before the
    // PC runtime sees the description, or allocation/resource calls fail.
    let mut fmt = pc_format(d.format);
    d.flags &= 0x3f;
    // PC rejects a resource that is both depth/stencil and UAV.
    if d.flags & 0x6 == 0x6 {
        d.flags &= !0x4;
    }
    if d.dimension != mh_d3d12_raw::types::D3D12_RESOURCE_DIMENSION_BUFFER
        && (d.flags
            & (D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET
                | D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS))
            != 0
    {
        fmt = target_format(fmt);
    }
    // PC only allows views of typeless depth resources (the console allows a
    // shader view of a typed depth resource, which removes the PC device with
    // DXGI_ERROR_INVALID_CALL). Mirror VODKA `resource::host_desc`.
    if d.dimension != mh_d3d12_raw::types::D3D12_RESOURCE_DIMENSION_BUFFER
        && (d.flags & D3D12_RESOURCE_FLAG_DENY_SHADER_RESOURCE) == 0
    {
        if let Some(typeless) = crate::hle::xg::depth_typeless(fmt) {
            fmt = typeless;
        }
    }
    // PC has no sRGB unordered access views: a UAV resource in an sRGB format
    // is made typeless in its family (mirrors VODKA `resource::host_desc`).
    if d.dimension != mh_d3d12_raw::types::D3D12_RESOURCE_DIMENSION_BUFFER
        && (d.flags & D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS) != 0
        && crate::hle::xg::srgb_linear(fmt).is_some()
    {
        fmt = crate::hle::xg::format_family(fmt);
    }
    d.format = fmt;
    if d.layout > 1 {
        d.layout = if d.dimension == 1 { 1 } else { 0 };
    }
}

// ---------------------------------------------------------------------------
// Console resource heap selection & VRAM telemetry
// ---------------------------------------------------------------------------

const RESOURCE_DIMENSION_TEXTURE2D: u32 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConsoleResourceOrigin {
    /// `CreateResourceAtAddress` resources backed by title CPU VA.
    /// `linear_texture` is true only for raw console linear layout
    /// (`0x100` or `1`), which the title may `Map()` directly on CPU.
    CreateAtAddress { linear_texture: bool },
    /// `CreateCommittedResource` / `X` / `3` resources.
    Committed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConsoleHeapChoice {
    /// Keep the requested (default) heap (`LOCAL` dedicated VRAM on APU).
    Default,
    /// Create a buffer on a PC upload heap so `Map` succeeds.
    Upload,
    /// Create a 2D texture on a CPU-visible UMA custom heap
    /// (`D3D12_HEAP_TYPE_CUSTOM`, WRITE_BACK, L0, row-major) so `Map`
    /// succeeds; PC forbids textures on UPLOAD/READBACK heaps.
    CustomUma,
}

static HEAP_DEFAULT_LOCAL_BYTES: AtomicU64 = AtomicU64::new(0);
static HEAP_DEFAULT_LOCAL_COUNT: AtomicU64 = AtomicU64::new(0);
static HEAP_CUSTOM_L0_BYTES: AtomicU64 = AtomicU64::new(0);
static HEAP_CUSTOM_L0_COUNT: AtomicU64 = AtomicU64::new(0);
static HEAP_UPLOAD_BYTES: AtomicU64 = AtomicU64::new(0);
static HEAP_UPLOAD_COUNT: AtomicU64 = AtomicU64::new(0);
static HEAP_OTHER_BYTES: AtomicU64 = AtomicU64::new(0);
static HEAP_OTHER_COUNT: AtomicU64 = AtomicU64::new(0);
static HEAP_TOTAL_ALLOC_COUNT: AtomicU64 = AtomicU64::new(0);

fn record_heap_allocation(heap_type: u32, bytes: u64) {
    match heap_type {
        mh_d3d12_raw::types::D3D12_HEAP_TYPE_DEFAULT => {
            HEAP_DEFAULT_LOCAL_BYTES.fetch_add(bytes, Ordering::Relaxed);
            HEAP_DEFAULT_LOCAL_COUNT.fetch_add(1, Ordering::Relaxed);
        }
        mh_d3d12_raw::types::D3D12_HEAP_TYPE_CUSTOM => {
            HEAP_CUSTOM_L0_BYTES.fetch_add(bytes, Ordering::Relaxed);
            HEAP_CUSTOM_L0_COUNT.fetch_add(1, Ordering::Relaxed);
        }
        mh_d3d12_raw::types::D3D12_HEAP_TYPE_UPLOAD => {
            HEAP_UPLOAD_BYTES.fetch_add(bytes, Ordering::Relaxed);
            HEAP_UPLOAD_COUNT.fetch_add(1, Ordering::Relaxed);
        }
        _ => {
            HEAP_OTHER_BYTES.fetch_add(bytes, Ordering::Relaxed);
            HEAP_OTHER_COUNT.fetch_add(1, Ordering::Relaxed);
        }
    }
    let total = HEAP_TOTAL_ALLOC_COUNT.fetch_add(1, Ordering::Relaxed) + 1;
    if total.is_multiple_of(1024) {
        if let Ok(h) = host() {
            log_heap_vram_summary(h.probe.adapter.adapter_luid);
        }
    }
}

fn final_heap_type_for_telemetry(requested_heap: u32, choice: ConsoleHeapChoice) -> u32 {
    match choice {
        ConsoleHeapChoice::Upload => mh_d3d12_raw::types::D3D12_HEAP_TYPE_UPLOAD,
        ConsoleHeapChoice::CustomUma => mh_d3d12_raw::types::D3D12_HEAP_TYPE_CUSTOM,
        ConsoleHeapChoice::Default => requested_heap,
    }
}

fn pct_of(part: u64, total: u64) -> f64 {
    if total == 0 {
        0.0
    } else {
        (part as f64 * 100.0) / total as f64
    }
}

fn log_heap_vram_summary(adapter_luid: u64) {
    static LAST_LOG: OnceLock<Mutex<Option<std::time::Instant>>> = OnceLock::new();
    let now = std::time::Instant::now();
    {
        let mut last = LAST_LOG
            .get_or_init(|| Mutex::new(None))
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(prev) = *last {
            if now.duration_since(prev) < std::time::Duration::from_secs(5) {
                return;
            }
        }
        *last = Some(now);
    }
    let default_bytes = HEAP_DEFAULT_LOCAL_BYTES.load(Ordering::Relaxed);
    let custom_bytes = HEAP_CUSTOM_L0_BYTES.load(Ordering::Relaxed);
    let upload_bytes = HEAP_UPLOAD_BYTES.load(Ordering::Relaxed);
    let other_bytes = HEAP_OTHER_BYTES.load(Ordering::Relaxed);
    let total_bytes = default_bytes
        .saturating_add(custom_bytes)
        .saturating_add(upload_bytes)
        .saturating_add(other_bytes);
    let default_count = HEAP_DEFAULT_LOCAL_COUNT.load(Ordering::Relaxed);
    let custom_count = HEAP_CUSTOM_L0_COUNT.load(Ordering::Relaxed);
    let upload_count = HEAP_UPLOAD_COUNT.load(Ordering::Relaxed);
    let other_count = HEAP_OTHER_COUNT.load(Ordering::Relaxed);
    if let Some(vm) = gpu::query_host_video_memory_by_luid(adapter_luid) {
        logging::info(format_args!(
            "stage=heap_vram_summary default_local_mb={} default_local_pct={:.1} default_count={} custom_l0_mb={} custom_l0_pct={:.1} custom_count={} upload_mb={} upload_pct={:.1} upload_count={} other_mb={} other_pct={:.1} other_count={} dxgi_local_usage_mb={} dxgi_local_budget_mb={} dxgi_non_local_usage_mb={} dxgi_non_local_budget_mb={}",
            default_bytes >> 20,
            pct_of(default_bytes, total_bytes),
            default_count,
            custom_bytes >> 20,
            pct_of(custom_bytes, total_bytes),
            custom_count,
            upload_bytes >> 20,
            pct_of(upload_bytes, total_bytes),
            upload_count,
            other_bytes >> 20,
            pct_of(other_bytes, total_bytes),
            other_count,
            vm.local_usage_mb,
            vm.local_budget_mb,
            vm.non_local_usage_mb,
            vm.non_local_budget_mb,
        ));
    } else {
        logging::info(format_args!(
            "stage=heap_vram_summary default_local_mb={} default_local_pct={:.1} default_count={} custom_l0_mb={} custom_l0_pct={:.1} custom_count={} upload_mb={} upload_pct={:.1} upload_count={} other_mb={} other_pct={:.1} other_count={} dxgi=unavailable",
            default_bytes >> 20,
            pct_of(default_bytes, total_bytes),
            default_count,
            custom_bytes >> 20,
            pct_of(custom_bytes, total_bytes),
            custom_count,
            upload_bytes >> 20,
            pct_of(upload_bytes, total_bytes),
            upload_count,
            other_bytes >> 20,
            pct_of(other_bytes, total_bytes),
            other_count,
        ));
    }
}

/// Decides whether a sanitized console resource on a default heap can be
/// moved to a PC CPU-visible heap. Only flag-free buffers and 2D textures
/// qualify; render-target, depth/stencil and UAV resources must stay on the
/// default heap. When a CPU-visible heap is chosen the description's layout is
/// set to row-major, which PC requires for CPU-mappable textures.
#[cfg(test)]
fn choose_console_resource_heap(
    desc: &mut mh_d3d12_raw::types::D3D12ResourceDesc,
    requested_heap: u32,
) -> ConsoleHeapChoice {
    choose_console_resource_heap_for_origin(
        desc,
        requested_heap,
        mh_d3d12_raw::types::D3D12_RESOURCE_STATE_COMMON,
        ConsoleResourceOrigin::Committed,
    )
}

fn choose_console_resource_heap_for_origin(
    desc: &mut mh_d3d12_raw::types::D3D12ResourceDesc,
    requested_heap: u32,
    initial_state: u32,
    origin: ConsoleResourceOrigin,
) -> ConsoleHeapChoice {
    // `CreateResourceAtAddress` resources stay on `DEFAULT` (`LOCAL`
    // dedicated VRAM on APU) except linear flag-free 2D textures (`0x100`/`1`),
    // which the title may `Map()` directly on CPU (`CustomUma` avoids
    // `MAP_INVALIDHEAP` / NULL-write crashes).
    if let ConsoleResourceOrigin::CreateAtAddress { linear_texture } = origin {
        if linear_texture
            && desc.flags == 0
            && desc.dimension == RESOURCE_DIMENSION_TEXTURE2D
            && mapped_texture_layout(desc).is_some()
        {
            return ConsoleHeapChoice::CustomUma;
        }
        return ConsoleHeapChoice::Default;
    }
    if requested_heap != mh_d3d12_raw::types::D3D12_HEAP_TYPE_DEFAULT {
        return ConsoleHeapChoice::Default;
    }
    if desc.flags != 0 {
        return ConsoleHeapChoice::Default;
    }
    if desc.dimension == mh_d3d12_raw::types::D3D12_RESOURCE_DIMENSION_BUFFER {
        // Upload heaps are fixed GENERIC_READ and cannot be copy destinations
        // or render targets; only convert buffers the title created as
        // COMMON/GENERIC_READ.
        if !matches!(
            initial_state,
            0 | mh_d3d12_raw::types::D3D12_RESOURCE_STATE_GENERIC_READ
        ) {
            return ConsoleHeapChoice::Default;
        }
        desc.layout = mh_d3d12_raw::types::D3D12_TEXTURE_LAYOUT_ROW_MAJOR;
        return ConsoleHeapChoice::Upload;
    }
    if desc.dimension == RESOURCE_DIMENSION_TEXTURE2D {
        if initial_state != 0 || mapped_texture_layout(desc).is_none() {
            return ConsoleHeapChoice::Default;
        }
        return ConsoleHeapChoice::CustomUma;
    }
    ConsoleHeapChoice::Default
}

fn default_heap_properties() -> mh_d3d12_raw::types::D3D12HeapProperties {
    mh_d3d12_raw::types::D3D12HeapProperties {
        typ: mh_d3d12_raw::types::D3D12_HEAP_TYPE_DEFAULT,
        cpu_page_property: 0,
        memory_pool_preference: 0,
        creation_node_mask: 1,
        visible_node_mask: 1,
    }
}

fn upload_heap_properties() -> mh_d3d12_raw::types::D3D12HeapProperties {
    mh_d3d12_raw::types::D3D12HeapProperties {
        typ: mh_d3d12_raw::types::D3D12_HEAP_TYPE_UPLOAD,
        cpu_page_property: 0,
        memory_pool_preference: 0,
        creation_node_mask: 1,
        visible_node_mask: 1,
    }
}

/// `D3D12_HEAP_TYPE_CUSTOM` CPU-visible UMA system-memory heap (L0,
/// WRITE_BACK) for CPU-mapped textures.
fn custom_uma_heap_properties() -> mh_d3d12_raw::types::D3D12HeapProperties {
    mh_d3d12_raw::types::D3D12HeapProperties {
        typ: mh_d3d12_raw::types::D3D12_HEAP_TYPE_CUSTOM,
        cpu_page_property: 3,      // D3D12_CPU_PAGE_PROPERTY_WRITE_BACK
        memory_pool_preference: 1, // D3D12_MEMORY_POOL_L0
        creation_node_mask: 1,
        visible_node_mask: 1,
    }
}

fn cpu_mappable_heap(
    choice: ConsoleHeapChoice,
) -> Option<(mh_d3d12_raw::types::D3D12HeapProperties, u32, &'static str)> {
    match choice {
        ConsoleHeapChoice::Upload => Some((
            upload_heap_properties(),
            mh_d3d12_raw::types::D3D12_RESOURCE_STATE_GENERIC_READ,
            "upload",
        )),
        ConsoleHeapChoice::CustomUma => Some((
            custom_uma_heap_properties(),
            mh_d3d12_raw::types::D3D12_RESOURCE_STATE_COMMON,
            "uma",
        )),
        ConsoleHeapChoice::Default => None,
    }
}

const RESOURCE_VTABLE_SLOTS: usize = 17; // ID3D12Resource2 (Agility 1.620.2)
#[allow(dead_code)] // exercised by unit tests only in non-test builds
const TEXTURE_LAYOUT_UNKNOWN: u32 = 0;

/// Bytes per block and block edge for a DXGI format (mirrors
/// `hle::xg_texture::format`; `None` for unsupported/missing formats).
fn texture_format_block(format: u32) -> Option<(u32, u32)> {
    Some(match format {
        1..=4 => (16, 4),
        9..=18 => (8, 4),
        19..=22 | 44..=47 => (4, 4),
        23..=43 | 67 | 87..=93 | 116 | 117 => (4, 1),
        48..=59 | 85 | 86 | 115 => (2, 1),
        118..=120 => (2, 1),
        60..=65 => (1, 1),
        70..=72 | 79..=81 => (8, 4),
        73..=78 | 82..=84 | 94..=99 => (16, 4),
        _ => return None,
    })
}

struct MappedTextureState {
    orig_release: usize,
    orig_map: usize,
    orig_unmap: usize,
    orig_get_gpu_va: usize,
    orig_write_to_subresource: usize,
    title_va: u64,
    desc: mh_d3d12_raw::types::D3D12ResourceDesc,
    shadow: Vec<u8>,
    active: bool,
    mapped_subresource: u32,
}

/// Per-texture and aggregate caps for the CPU-side shadow of mapped UMA
/// textures. `Map` returns this shadow, so it must never be smaller than the
/// full footprint the title can address.
const MAPPED_TEXTURE_SHADOW_LIMIT: usize = 256 * 1024 * 1024;
const MAPPED_TEXTURE_SHADOWS_TOTAL_LIMIT: usize = 256 * 1024 * 1024;

static MAPPED_SHADOW_BYTES: AtomicUsize = AtomicUsize::new(0);
static MAPPED_SHADOW_BUDGET_LOGGED: AtomicBool = AtomicBool::new(false);

fn mapped_textures() -> &'static Mutex<HashMap<usize, MappedTextureState>> {
    static MAP: OnceLock<Mutex<HashMap<usize, MappedTextureState>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

fn mapped_texture_vtables() -> &'static Mutex<HashMap<usize, usize>> {
    static TABLES: OnceLock<Mutex<HashMap<usize, usize>>> = OnceLock::new();
    TABLES.get_or_init(|| Mutex::new(HashMap::new()))
}

const D3D12_TEXTURE_DATA_PITCH_ALIGNMENT: u32 = 256;

fn mapped_texture_layout(
    desc: &mh_d3d12_raw::types::D3D12ResourceDesc,
) -> Option<(u32, u32, usize)> {
    let (bytes, block) = texture_format_block(desc.format)?;
    let width = u32::try_from(desc.width).ok()?;
    let height = desc.height;
    let raw_row_pitch = width.div_ceil(block).checked_mul(bytes)?.max(1);
    let align = D3D12_TEXTURE_DATA_PITCH_ALIGNMENT;
    let row_pitch = raw_row_pitch.checked_add(align - 1)? & !(align - 1);
    let rows = height.div_ceil(block).max(1);
    let depth_pitch = row_pitch.checked_mul(rows)?;
    let layers = u64::from(desc.depth_or_array_size.max(1))
        .checked_mul(u64::from(desc.mip_levels.max(1)))?;
    let raw_total = u64::from(depth_pitch).checked_mul(layers)?;
    let total = raw_total.checked_add(4095)? & !4095;
    if total == 0 || total > MAPPED_TEXTURE_SHADOW_LIMIT as u64 {
        return None;
    }
    Some((row_pitch, depth_pitch, total as usize))
}

fn ensure_mapped_texture_shadow(entry: &mut MappedTextureState) -> Result<*mut u8, HRESULT> {
    if entry.shadow.is_empty() {
        let Some((_, _, total)) = mapped_texture_layout(&entry.desc) else {
            return Err(E_INVALIDARG);
        };
        let reserved = MAPPED_SHADOW_BYTES.load(Ordering::Relaxed);
        if reserved.saturating_add(total) > MAPPED_TEXTURE_SHADOWS_TOTAL_LIMIT {
            if !MAPPED_SHADOW_BUDGET_LOGGED.swap(true, Ordering::Relaxed) {
                crate::logging::warn(format_args!(
                    "stage=mapped_texture_budget_exhausted requested={total} reserved={reserved} limit={MAPPED_TEXTURE_SHADOWS_TOTAL_LIMIT}"
                ));
            }
            return Err(E_OUTOFMEMORY);
        }
        entry.shadow = vec![0u8; total];
        MAPPED_SHADOW_BYTES.fetch_add(total, Ordering::Relaxed);
    }
    Ok(entry.shadow.as_mut_ptr())
}

// SAFETY: invoked through the patched COM vtable of a live wrapped texture;
// null `this` is rejected and the forwarded original Map call uses the saved
// slot with the caller's arguments.
unsafe extern "system" fn mapped_texture_map(
    this: *mut c_void,
    subresource: u32,
    read_range: *const c_void,
    pp_data: *mut *mut c_void,
) -> HRESULT {
    if this.is_null() {
        return E_INVALIDARG;
    }
    let key = this as usize;
    let orig_map = {
        let mut map = mapped_textures().lock().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = map.get_mut(&key) else {
            return E_FAIL;
        };
        let orig_map = entry.orig_map;
        if pp_data.is_null() {
            None
        } else {
            let shadow_ptr = match ensure_mapped_texture_shadow(entry) {
                Ok(ptr) => ptr,
                Err(hr) => return hr,
            };
            entry.active = true;
            entry.mapped_subresource = subresource;
            if trace_mesh_hooks() {
                static LOGGED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
                if LOGGED.fetch_add(1, Ordering::Relaxed) < 32 {
                    crate::logging::info(format_args!(
                            "stage=mapped_texture_map key=0x{key:x} sub={subresource} shadow={} fmt={} {}x{} mips={}",
                            entry.shadow.len(),
                            entry.desc.format,
                            entry.desc.width,
                            entry.desc.height,
                            entry.desc.mip_levels
                        ));
                }
            }
            // SAFETY: `pp_data` was checked non-null and is the caller's
            // writable out pointer; the shadow stays owned by the map entry.
            unsafe { *pp_data = shadow_ptr.cast::<c_void>() };
            Some(orig_map)
        }
    };
    let Some(orig_map) = orig_map else {
        // Map with ppData == NULL only caches CPU-copy state; forward it.
        let Some(orig_map) = ({
            let map = mapped_textures().lock().unwrap_or_else(|e| e.into_inner());
            map.get(&key).map(|entry| entry.orig_map)
        }) else {
            return E_FAIL;
        };
        // SAFETY: `orig_map` is the real Map vtable slot saved from this live
        // texture; the PC ID3D12Resource::Map signature matches `original`.
        let original: unsafe extern "system" fn(
            *mut c_void,
            u32,
            *const c_void,
            *mut *mut c_void,
        ) -> HRESULT = unsafe { std::mem::transmute(orig_map) };
        // SAFETY: original Map has the same ABI and arguments.
        let hr = unsafe { original(this, subresource, read_range, pp_data) };
        check_device_removed("mapped_texture_map", || {
            format!("key=0x{key:x} sub={subresource} hr=0x{:08x}", hr as u32)
        });
        return hr;
    };
    let _ = orig_map;
    windows_sys::Win32::Foundation::S_OK
}

// SAFETY: invoked through the patched COM vtable of a live wrapped texture;
// null `this` is rejected and shadow/forwarded Unmap calls use saved original
// slots with the caller's arguments.
unsafe extern "system" fn mapped_texture_unmap(
    this: *mut c_void,
    subresource: u32,
    written_range: *const c_void,
) {
    if this.is_null() {
        return;
    }
    let key = this as usize;
    let action = {
        let mut map = mapped_textures().lock().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = map.get_mut(&key) else {
            return;
        };
        if entry.active && entry.mapped_subresource == subresource {
            entry.active = false;
            if entry.shadow.is_empty() {
                None
            } else {
                match mapped_texture_layout(&entry.desc) {
                    Some((row_pitch, depth_pitch, total))
                        if entry.shadow.len() >= total =>
                    {
                        Some((
                            entry.orig_write_to_subresource,
                            entry.shadow.as_ptr() as usize,
                            row_pitch,
                            depth_pitch,
                        ))
                    }
                    _ => None,
                }
            }
        } else {
            None
        }
    };
    if let Some((orig_write, shadow, row_pitch, depth_pitch)) = action {
        if orig_write != 0 && shadow != 0 {
            if trace_mesh_hooks() {
                static LOGGED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
                if LOGGED.fetch_add(1, Ordering::Relaxed) < 32 {
                    crate::logging::info(format_args!(
                        "stage=mapped_texture_unmap key=0x{key:x} sub={subresource} shadow={shadow:x} row_pitch={row_pitch} depth_pitch={depth_pitch}"
                    ));
                }
            }
            // SAFETY: `orig_write` is the real `void WriteToSubresource` vtable
            // slot saved from this live texture; the six-argument ABI matches
            // (no return value) and the shadow is valid and sized for the
            // resource footprint.
            let orig_write_fn: unsafe extern "system" fn(
                *mut c_void,
                u32,
                *const c_void,
                *const c_void,
                u32,
                u32,
            ) = unsafe { std::mem::transmute(orig_write) };
            // SAFETY: `orig_write_fn` is the original WriteToSubresource on the
            // live resource; it returns void.
            unsafe {
                orig_write_fn(
                    this,
                    subresource,
                    ptr::null(),
                    shadow as *const c_void,
                    row_pitch,
                    depth_pitch,
                )
            };
            check_device_removed("mapped_texture_unmap_write", || {
                format!("key=0x{key:x} sub={subresource} row_pitch={row_pitch} depth_pitch={depth_pitch}")
            });
        }
        return;
    }
    // Map(ppData == NULL) was forwarded to the real resource Map; forward its
    // matching Unmap unchanged.
    let orig_unmap = {
        let map = mapped_textures().lock().unwrap_or_else(|e| e.into_inner());
        map.get(&key).map_or(0, |entry| entry.orig_unmap)
    };
    if orig_unmap != 0 {
        // SAFETY: `orig_unmap` is the real Unmap vtable slot saved from this live
        // texture and matches the three-argument ABI.
        let orig_unmap_fn: unsafe extern "system" fn(*mut c_void, u32, *const c_void) =
            unsafe { std::mem::transmute(orig_unmap) };
        // SAFETY: original Unmap with the caller's arguments.
        unsafe { orig_unmap_fn(this, subresource, written_range) };
        check_device_removed("mapped_texture_unmap", || {
            format!("key=0x{key:x} sub={subresource}")
        });
    }
}

// SAFETY: invoked through the patched COM vtable of a live wrapped texture;
// null `this` is rejected and the Release is forwarded to the saved original
// slot, dropping the per-resource state when the last reference is gone.
unsafe extern "system" fn mapped_texture_release(this: *mut c_void) -> u32 {
    if this.is_null() {
        return 0;
    }
    let key = this as usize;
    let orig_release = {
        let map = mapped_textures().lock().unwrap_or_else(|e| e.into_inner());
        map.get(&key).map_or(0, |entry| entry.orig_release)
    };
    if orig_release == 0 {
        return 0;
    }
    // SAFETY: `orig_release` is the real IUnknown::Release saved from this
    // live texture's original vtable.
    let release_fn: unsafe extern "system" fn(*mut c_void) -> u32 =
        unsafe { std::mem::transmute(orig_release) };
    // SAFETY: `this` is the live wrapped resource.
    let result = unsafe { release_fn(this) };
    if result == 0 {
        let removed = mapped_textures()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&key);
        if let Some(entry) = removed {
            MAPPED_SHADOW_BYTES.fetch_sub(entry.shadow.len(), Ordering::Relaxed);
        }
    }
    result
}

// SAFETY: invoked through the patched COM vtable of a live wrapped texture;
// null `this` is rejected. Non-buffers return their title VA or a bounded
// CPU-side shadow pointer (matching Xbox UMA `GetGPUVirtualAddress` semantics).
unsafe extern "system" fn mapped_texture_get_gpu_virtual_address(this: *mut c_void) -> u64 {
    if this.is_null() {
        return 0;
    }
    let key = this as usize;
    let orig_get_gpu_va = {
        let mut map = mapped_textures().lock().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = map.get_mut(&key) else {
            return 0;
        };
        if entry.title_va != 0 {
            return entry.title_va;
        }
        if entry.desc.dimension != mh_d3d12_raw::types::D3D12_RESOURCE_DIMENSION_BUFFER {
            return match ensure_mapped_texture_shadow(entry) {
                Ok(ptr) => ptr as u64,
                Err(_) => 0,
            };
        }
        entry.orig_get_gpu_va
    };
    if orig_get_gpu_va == 0 {
        return 0;
    }
    // SAFETY: `orig_get_gpu_va` is the real `ID3D12Resource::GetGPUVirtualAddress`
    // saved from this live resource's original vtable.
    let get_va_fn: unsafe extern "system" fn(*mut c_void) -> u64 =
        unsafe { std::mem::transmute(orig_get_gpu_va) };
    // SAFETY: lock is released before calling into the host runtime.
    unsafe { get_va_fn(this) }
}

/// Wraps a CPU-visible UMA texture whose `Map(ppData != NULL)` violates PC's
/// opaque-layout rule: Map returns a shadow buffer and Unmap writes it back
/// through `WriteToSubresource` (legal on a CPU-accessible custom heap).
/// `GetGPUVirtualAddress` returns `title_va` when non-zero, or the bounded
/// shadow pointer for non-buffers (Xbox UMA semantics).
// SAFETY: `resource` is a live COM resource (or null, rejected) whose first
// word is its vtable; the replacement table copies the original 17 slots and
// is cached once per original vtable for the process lifetime.
unsafe fn wrap_mapped_texture(
    resource: *mut c_void,
    desc: &mh_d3d12_raw::types::D3D12ResourceDesc,
    title_va: u64,
) {
    if resource.is_null() || mapped_texture_layout(desc).is_none() {
        return;
    }
    // SAFETY: a live COM resource whose first word is its vtable pointer.
    let vtbl = unsafe { *(resource as *const *const usize) };
    if vtbl.is_null() {
        return;
    }
    let key = resource as usize;
    {
        let map = mapped_textures().lock().unwrap_or_else(|e| e.into_inner());
        if map.contains_key(&key) {
            return;
        }
    }
    // SAFETY: `vtbl` is the live original resource vtable copied above; slots
    // 2/8/9/11/12 are IUnknown::Release, Map, Unmap, GetGPUVirtualAddress and
    // WriteToSubresource.
    let (orig_release, orig_map, orig_unmap, orig_get_gpu_va, orig_write) = unsafe {
        (
            *vtbl.add(2),
            *vtbl.add(8),
            *vtbl.add(9),
            *vtbl.add(11),
            *vtbl.add(12),
        )
    };
    let table_ptr = {
        let mut tables = mapped_texture_vtables()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(&cached) = tables.get(&(vtbl as usize)) {
            cached
        } else {
            // SAFETY: Agility 1.620.2 implements ID3D12Resource2 (17 vtable
            // slots); show the cached patched table once per original vtable.
            let mut table = [0usize; RESOURCE_VTABLE_SLOTS];
            unsafe { ptr::copy_nonoverlapping(vtbl, table.as_mut_ptr(), RESOURCE_VTABLE_SLOTS) };
            table[2] = mapped_texture_release as *const () as usize;
            table[8] = mapped_texture_map as *const () as usize;
            table[9] = mapped_texture_unmap as *const () as usize;
            table[11] = mapped_texture_get_gpu_virtual_address as *const () as usize;
            let leaked = Box::into_raw(Box::new(table)) as *const usize as usize;
            tables.insert(vtbl as usize, leaked);
            leaked
        }
    };
    {
        let mut map = mapped_textures().lock().unwrap_or_else(|e| e.into_inner());
        map.insert(
            key,
            MappedTextureState {
                orig_release,
                orig_map,
                orig_unmap,
                orig_get_gpu_va,
                orig_write_to_subresource: orig_write,
                title_va,
                desc: *desc,
                shadow: Vec::new(),
                active: false,
                mapped_subresource: 0,
            },
        );
    }
    // SAFETY: the object's first word is its vtable pointer; the cached table
    // keeps every original slot except Release/Map/Unmap/GetGPUVirtualAddress.
    unsafe { *(resource as *mut *const usize) = table_ptr as *const usize };
}

// ---------------------------------------------------------------------------
// Title-VA `Map`/`Unmap` wrapper for `DEFAULT` `CreateResourceAtAddress`
// ---------------------------------------------------------------------------

struct TitleVaMapState {
    orig_release: usize,
    orig_get_gpu_va: usize,
    address: usize,
    size: usize,
    dimension: u32,
    linear_texture: bool,
}

fn title_va_mapped_resources() -> &'static Mutex<HashMap<usize, TitleVaMapState>> {
    static MAP: OnceLock<Mutex<HashMap<usize, TitleVaMapState>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

fn title_va_mapped_vtables() -> &'static Mutex<HashMap<usize, usize>> {
    static TABLES: OnceLock<Mutex<HashMap<usize, usize>>> = OnceLock::new();
    TABLES.get_or_init(|| Mutex::new(HashMap::new()))
}

// SAFETY: invoked through the patched COM vtable of a live `DEFAULT`
// `CreateResourceAtAddress` resource. Returns the title's own backing virtual
// address (Xbox D3D12 UMA semantics) without tripping PC `MAP_INVALIDHEAP`.
unsafe extern "system" fn title_va_resource_map(
    this: *mut c_void,
    subresource: u32,
    _read_range: *const c_void,
    pp_data: *mut *mut c_void,
) -> HRESULT {
    if this.is_null() {
        return E_INVALIDARG;
    }
    let key = this as usize;
    let state = {
        let map = title_va_mapped_resources()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        map.get(&key).map(|s| (s.address, s.size, s.dimension))
    };
    let Some((address, size, dimension)) = state else {
        return E_FAIL;
    };
    if address == 0 {
        return E_INVALIDARG;
    }
    if let Some(pp) = (!pp_data.is_null()).then_some(pp_data) {
        if subresource != 0 {
            static SUB_LOGGED: AtomicBool = AtomicBool::new(false);
            if !SUB_LOGGED.swap(true, Ordering::Relaxed) {
                logging::warn(format_args!(
                    "stage=title_va_map_nonzero_sub sub={subresource} address=0x{address:x} size={size} dim={dimension}"
                ));
            }
        }
        // SAFETY: `pp` was checked non-null and is the caller's writable out
        // pointer; `address` is the title's backing VA validated at creation.
        unsafe { *pp = address as *mut c_void };
    }
    static LOGGED: AtomicU64 = AtomicU64::new(0);
    if trace_mesh_hooks() && LOGGED.fetch_add(1, Ordering::Relaxed) < 32 {
        logging::info(format_args!(
            "stage=title_va_map key=0x{key:x} sub={subresource} address=0x{address:x} size={size} dim={dimension}"
        ));
    }
    windows_sys::Win32::Foundation::S_OK
}

/// Temporary diagnostic: describe how a live `ID3D12Resource*` is wrapped.
pub(crate) fn describe_resource_wrapper(resource: usize) -> String {
    if resource == 0 {
        return "null".to_owned();
    }
    if let Ok(map) = mapped_textures().lock() {
        if let Some(entry) = map.get(&resource) {
            return format!(
                "mapped_texture title_va=0x{:x} dim={} w={} h={} fmt={} flags=0x{:x}",
                entry.title_va,
                entry.desc.dimension,
                entry.desc.width,
                entry.desc.height,
                entry.desc.format,
                entry.desc.flags
            );
        }
    }
    if let Ok(map) = title_va_mapped_resources().lock() {
        if let Some(state) = map.get(&resource) {
            return format!(
                "title_va_mapped address=0x{:x} size={} dim={} linear={}",
                state.address, state.size, state.dimension, state.linear_texture
            );
        }
    }
    "unwrapped".to_owned()
}

// SAFETY: invoked through the patched COM vtable of a live `DEFAULT`
// `CreateResourceAtAddress` resource. Backing memory is already title-owned.
unsafe extern "system" fn title_va_resource_unmap(
    _this: *mut c_void,
    _subresource: u32,
    _written_range: *const c_void,
) {
}

// SAFETY: invoked through the patched COM vtable of a live `DEFAULT`
// `CreateResourceAtAddress` resource. Forwards to the saved original Release
// and removes tracking state when refcount reaches zero.
unsafe extern "system" fn title_va_resource_release(this: *mut c_void) -> u32 {
    if this.is_null() {
        return 0;
    }
    let key = this as usize;
    let orig_release = {
        let map = title_va_mapped_resources()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        map.get(&key).map_or(0, |s| s.orig_release)
    };
    if orig_release == 0 {
        return 0;
    }
    // SAFETY: `orig_release` is the real `IUnknown::Release` saved from this
    // resource's incoming vtable.
    let release_fn: unsafe extern "system" fn(*mut c_void) -> u32 =
        unsafe { std::mem::transmute(orig_release) };
    // SAFETY: `this` is the live wrapped resource.
    let result = unsafe { release_fn(this) };
    if result == 0 {
        title_va_mapped_resources()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&key);
    }
    result
}

/// True when `address` lies in either of the title pager's two windows (the
/// CPU window A and GPU window B at `0x9E1DAC0/0x9E1DAC8/0x9E1DAD0`).
fn title_va_in_pager_window(address: u64) -> bool {
    if address == 0 {
        return false;
    }
    let Some(base) = crate::hle::runtime::main_image() else {
        return false;
    };
    // SAFETY: offsets lie inside the mapped title image; reading the window
    // globals does not dereference `address`.
    unsafe {
        let window_a = (base.wrapping_add(0x9E1_DAC0) as *const u64).read_unaligned();
        let size = (base.wrapping_add(0x9E1_DAC8) as *const u64).read_unaligned();
        let window_b = (base.wrapping_add(0x9E1_DAD0) as *const u64).read_unaligned();
        if size == 0 {
            return false;
        }
        [window_a, window_b].into_iter().any(|window| {
            window != 0
                && address >= window
                && address.checked_sub(window).is_some_and(|offset| offset < size)
        })
    }
}

/// PC's `GetGPUVirtualAddress` returns 0 for textures. The title's pager
/// expects a title VA for its streamed (window B) tiled textures so it can
/// convert window B back to window A.
fn wrapped_texture_gpu_va(
    address: u64,
    dimension: u32,
    linear_texture: bool,
    in_pager_window: bool,
    orig: u64,
) -> u64 {
    if address != 0
        && dimension != mh_d3d12_raw::types::D3D12_RESOURCE_DIMENSION_BUFFER
        && (linear_texture || in_pager_window)
    {
        address
    } else {
        orig
    }
}

// SAFETY: invoked through the patched COM vtable of a live `DEFAULT`
// `CreateResourceAtAddress` resource. Non-buffer textures return their title
// virtual address (Xbox UMA semantics) for linear maps and for the pager's
// streamed tiled textures; other buffers/tiled textures forward to the
// original host `GetGPUVirtualAddress` (buffers need the host VA recorded in
// the title-VA backing registry).
unsafe extern "system" fn title_va_resource_get_gpu_virtual_address(this: *mut c_void) -> u64 {
    if this.is_null() {
        return 0;
    }
    let key = this as usize;
    let orig_get_gpu_va = {
        let map = title_va_mapped_resources()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let Some(state) = map.get(&key) else {
            return 0;
        };
        let address = state.address as u64;
        let result = wrapped_texture_gpu_va(
            address,
            state.dimension,
            state.linear_texture,
            title_va_in_pager_window(address),
            state.orig_get_gpu_va as u64,
        );
        if result != state.orig_get_gpu_va as u64 {
            return result;
        }
        state.orig_get_gpu_va
    };
    if orig_get_gpu_va == 0 {
        return 0;
    }
    // SAFETY: `orig_get_gpu_va` is the real `ID3D12Resource::GetGPUVirtualAddress`
    // saved from this resource's incoming vtable.
    let get_va_fn: unsafe extern "system" fn(*mut c_void) -> u64 =
        unsafe { std::mem::transmute(orig_get_gpu_va) };
    // SAFETY: lock is released before forwarding to the host runtime.
    unsafe { get_va_fn(this) }
}

/// Wraps a `DEFAULT`-heap `CreateResourceAtAddress` resource so `Map`/`Unmap`
/// (and `GetGPUVirtualAddress` for non-buffer textures, linear or tiled) expose
/// its title virtual address (Xbox UMA semantics) while keeping the GPU
/// resource in `LOCAL` VRAM.
///
/// # Safety
/// `resource` must be null or a live `ID3D12Resource*` whose first word is its
/// vtable pointer.
unsafe fn wrap_title_va_mapped_resource(
    resource: *mut c_void,
    address: u64,
    size: u64,
    dimension: u32,
    linear_texture: bool,
) {
    if resource.is_null() || address == 0 {
        return;
    }
    // SAFETY: `resource` is a live COM object whose first word is its vtable.
    let vtbl = unsafe { *(resource as *const *const usize) };
    if vtbl.is_null() {
        return;
    }
    let key = resource as usize;
    {
        let map = title_va_mapped_resources()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if map.contains_key(&key) {
            return;
        }
    }
    // SAFETY: slot 2 is `IUnknown::Release` and slot 11 is
    // `ID3D12Resource::GetGPUVirtualAddress` on `ID3D12Resource2`.
    let (orig_release, orig_get_gpu_va) = unsafe { (*vtbl.add(2), *vtbl.add(11)) };
    let table_ptr = {
        let mut tables = title_va_mapped_vtables()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(&cached) = tables.get(&(vtbl as usize)) {
            cached
        } else {
            let mut table = [0usize; RESOURCE_VTABLE_SLOTS];
            // SAFETY: Agility 1.620.2 implements `ID3D12Resource2` (17 slots).
            unsafe { ptr::copy_nonoverlapping(vtbl, table.as_mut_ptr(), RESOURCE_VTABLE_SLOTS) };
            table[2] = title_va_resource_release as *const () as usize;
            table[8] = title_va_resource_map as *const () as usize;
            table[9] = title_va_resource_unmap as *const () as usize;
            table[11] = title_va_resource_get_gpu_virtual_address as *const () as usize;
            let leaked = Box::into_raw(Box::new(table)) as *const usize as usize;
            tables.insert(vtbl as usize, leaked);
            leaked
        }
    };
    {
        let mut map = title_va_mapped_resources()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        map.insert(
            key,
            TitleVaMapState {
                orig_release,
                orig_get_gpu_va,
                address: address as usize,
                size: size as usize,
                dimension,
                linear_texture,
            },
        );
    }
    // SAFETY: replaces the object's vtable pointer with our cached table that
    // preserves every slot except Release/Map/Unmap/GetGPUVirtualAddress.
    unsafe { *(resource as *mut *const usize) = table_ptr as *const usize };
}

#[derive(Clone, Copy)]
struct MapProbeState {
    orig_map: usize,
    orig_unmap: usize,
    desc: mh_d3d12_raw::types::D3D12ResourceDesc,
    source: &'static str,
}

fn map_probe_states() -> &'static Mutex<HashMap<usize, MapProbeState>> {
    static MAP: OnceLock<Mutex<HashMap<usize, MapProbeState>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

fn map_probe_vtables() -> &'static Mutex<HashMap<usize, usize>> {
    static TABLES: OnceLock<Mutex<HashMap<usize, usize>>> = OnceLock::new();
    TABLES.get_or_init(|| Mutex::new(HashMap::new()))
}

fn map_probe_detail(key: usize, state: &MapProbeState) -> String {
    format!(
        "source={} key=0x{key:x} dim={} w={} h={} depth={} mips={} fmt={} flags=0x{:x} layout={}",
        state.source,
        state.desc.dimension,
        state.desc.width,
        state.desc.height,
        state.desc.depth_or_array_size,
        state.desc.mip_levels,
        state.desc.format,
        state.desc.flags,
        state.desc.layout
    )
}

// SAFETY: invoked through the patched COM vtable of a live resource;
// `this` is null-checked and the saved original Map slot has the same ABI.
unsafe extern "system" fn map_probe_map(
    this: *mut c_void,
    subresource: u32,
    read_range: *const c_void,
    pp_data: *mut *mut c_void,
) -> HRESULT {
    if this.is_null() {
        return E_INVALIDARG;
    }
    let key = this as usize;
    let state = map_probe_states()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&key)
        .copied();
    let Some(state) = state else {
        return E_FAIL;
    };
    static LOGGED: AtomicU64 = AtomicU64::new(0);
    if trace_device_removal_enabled() && LOGGED.fetch_add(1, Ordering::Relaxed) < 64 {
        logging::info(format_args!(
            "stage=resource_map_probe context=pre sub={subresource} pp_null={} {}",
            pp_data.is_null(),
            map_probe_detail(key, &state)
        ));
    }
    check_device_removed("resource_map_pre", || {
        format!("sub={subresource} pp_null={} {}", pp_data.is_null(), map_probe_detail(key, &state))
    });
    if state.orig_map == 0 {
        return E_FAIL;
    }
    // SAFETY: `orig_map` is the real resource Map slot saved from this live
    // resource's incoming vtable (or a previously installed wrapper).
    let original: unsafe extern "system" fn(
        *mut c_void,
        u32,
        *const c_void,
        *mut *mut c_void,
    ) -> HRESULT = unsafe { std::mem::transmute(state.orig_map) };
    // SAFETY: original Map uses the same COM ABI.
    let hr = unsafe { original(this, subresource, read_range, pp_data) };
    check_device_removed("resource_map", || {
        format!(
            "sub={subresource} pp_null={} hr=0x{:08x} {}",
            pp_data.is_null(),
            hr as u32,
            map_probe_detail(key, &state)
        )
    });
    hr
}

// SAFETY: invoked through the patched COM vtable of a live resource;
// `this` is null-checked and the saved original Unmap slot has the same ABI.
unsafe extern "system" fn map_probe_unmap(
    this: *mut c_void,
    subresource: u32,
    written_range: *const c_void,
) {
    if this.is_null() {
        return;
    }
    let key = this as usize;
    let state = map_probe_states()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&key)
        .copied();
    let Some(state) = state else {
        return;
    };
    if state.orig_unmap != 0 {
        // SAFETY: `orig_unmap` has the same `void Unmap(u32, range)` ABI.
        let original: unsafe extern "system" fn(*mut c_void, u32, *const c_void) =
            unsafe { std::mem::transmute(state.orig_unmap) };
        // SAFETY: original Unmap call with the caller's arguments.
        unsafe { original(this, subresource, written_range) };
    }
    check_device_removed("resource_unmap", || {
        format!("sub={subresource} {}", map_probe_detail(key, &state))
    });
}

/// Diagnostic-only (`ATOLE_TRACE_DEVICE_REMOVAL`): wraps Map/Unmap on a live
/// resource to identify the resource and call that removes the host device.
///
/// # Safety
/// `resource` must be null or a live `ID3D12Resource*`.
unsafe fn wrap_map_probe_diag(
    resource: *mut c_void,
    desc: Option<&mh_d3d12_raw::types::D3D12ResourceDesc>,
    source: &'static str,
) {
    if resource.is_null() || !trace_device_removal_enabled() {
        return;
    }
    let Some(desc) = desc.copied() else {
        return;
    };
    // SAFETY: `resource` is a live COM resource whose first word is its vtable.
    let vtbl = unsafe { *(resource as *const *const usize) };
    if vtbl.is_null() {
        return;
    }
    let key = resource as usize;
    if map_probe_states()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains_key(&key)
    {
        return;
    }
    // SAFETY: live resource table slots 8/9 are Map/Unmap.
    let (orig_map, orig_unmap) = unsafe { (*vtbl.add(8), *vtbl.add(9)) };
    if orig_map == 0 {
        return;
    }
    let table_ptr = {
        let mut tables = map_probe_vtables()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(&cached) = tables.get(&(vtbl as usize)) {
            cached
        } else {
            let mut table = [0usize; RESOURCE_VTABLE_SLOTS];
            // SAFETY: Agility 1.620.2 implements ID3D12Resource2 (17 slots).
            unsafe { ptr::copy_nonoverlapping(vtbl, table.as_mut_ptr(), RESOURCE_VTABLE_SLOTS) };
            table[8] = map_probe_map as *const () as usize;
            table[9] = map_probe_unmap as *const () as usize;
            let leaked = Box::into_raw(Box::new(table)) as *const usize as usize;
            tables.insert(vtbl as usize, leaked);
            leaked
        }
    };
    map_probe_states()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(
            key,
            MapProbeState {
                orig_map,
                orig_unmap,
                desc,
                source,
            },
        );
    // SAFETY: replace the first word (vtable pointer) with our cached table.
    unsafe { *(resource as *mut *const usize) = table_ptr as *const usize };
}

// ---------------------------------------------------------------------------
// Tracked resource `Release` hook (TopologyCache tracking + future cleanup)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct TrackedResourceReleaseState {
    /// Release implementation that was installed before our hook (the real
    /// `IUnknown::Release`, or `mapped_texture_release` when the resource was
    /// already wrapped by [`wrap_mapped_texture`]).
    prev_release: usize,
}

fn tracked_resource_release_states() -> &'static Mutex<HashMap<usize, TrackedResourceReleaseState>> {
    static STATES: OnceLock<Mutex<HashMap<usize, TrackedResourceReleaseState>>> = OnceLock::new();
    STATES.get_or_init(|| Mutex::new(HashMap::new()))
}

fn tracked_resource_vtables() -> &'static Mutex<HashMap<usize, usize>> {
    static TABLES: OnceLock<Mutex<HashMap<usize, usize>>> = OnceLock::new();
    TABLES.get_or_init(|| Mutex::new(HashMap::new()))
}

#[cfg(test)]
static TEST_TRACKED_RELEASE_FINALIZATIONS: AtomicUsize = AtomicUsize::new(0);

/// Final cleanup for the exact `Release -> 0` transition of a tracked
/// resource: drops its TopologyCache buffer range, frees the title allocator
/// memory reserved for the resource and discards leftover title-VA entries.
pub(crate) fn on_tracked_resource_last_release(resource: usize) {
    atole_mh::unregister_tracked_buffer(resource);
    free_title_resource_allocations_for(resource);
    let stale = crate::mh_bridge::remove_title_va_backings_for_resource(resource as *mut c_void);
    debug_assert_eq!(
        stale, 0,
        "title-VA registry reference leaked for released resource"
    );
    #[cfg(test)]
    TEST_TRACKED_RELEASE_FINALIZATIONS.fetch_add(1, Ordering::Relaxed);
}

// SAFETY: invoked through the patched COM vtable of a live resource; null
// `this` is rejected, the saved previous Release runs exactly once per call,
// registry-owned references are balanced through that same original Release,
// and final cleanup (`on_tracked_resource_last_release`) runs once when the
// chained Release reports zero remaining references.
unsafe extern "system" fn tracked_resource_release(this: *mut c_void) -> u32 {
    if this.is_null() {
        return 0;
    }
    let key = this as usize;
    let prev_release = {
        let states = tracked_resource_release_states()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        states.get(&key).map(|state| state.prev_release)
    };
    let Some(prev_release) = prev_release else {
        // Already finalized (or not one of ours): never touch a destroyed object.
        return 0;
    };
    if prev_release == 0 {
        return 0;
    }
    // SAFETY: `prev_release` was read from this live resource's incoming
    // vtable slot 2 before patching and matches `IUnknown::Release`.
    let release: unsafe extern "system" fn(*mut c_void) -> u32 =
        unsafe { std::mem::transmute(prev_release) };
    // SAFETY: `this` is the live resource the caller is releasing.
    let mut result = unsafe { release(this) };
    if result != 0 {
        // The title-VA registry owns one reference per registered entry. Once
        // only those registry references remain, remove the entries and drop
        // their references through the original Release so the final cleanup
        // runs as soon as the title releases the resource.
        let map_refs = crate::mh_bridge::title_va_ref_count_for_resource(this);
        if map_refs > 0 && result as usize == map_refs {
            let removed = crate::mh_bridge::remove_title_va_backings_for_resource(this);
            for _ in 0..removed {
                if result == 0 {
                    break;
                }
                // SAFETY: the removed registry entries each owned one reference
                // on this still-live resource.
                result = unsafe { release(this) };
            }
        }
    }
    if result == 0 {
        let removed = tracked_resource_release_states()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&key);
        if removed.is_some() {
            on_tracked_resource_last_release(key);
        }
    }
    result
}

/// Installs the shared tracked-resource `Release` hook (slot 2) on a live
/// resource. The patched vtable is cached once per original vtable and copies
/// every slot, so chain order with [`wrap_mapped_texture`] preserves
/// Map/Unmap/WriteToSubresource and the previous Release exactly once.
///
/// # Safety
/// `resource` must be null or a live `ID3D12Resource*` whose first word is its
/// vtable pointer.
pub(crate) unsafe fn install_tracked_resource_release_hook(resource: *mut c_void) {
    if resource.is_null() {
        return;
    }
    let key = resource as usize;
    {
        let states = tracked_resource_release_states()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if states.contains_key(&key) {
            return;
        }
    }
    // SAFETY: `resource` is a live COM resource whose first word is its vtable.
    let vtbl = unsafe { *(resource as *const *const usize) };
    if vtbl.is_null() {
        return;
    }
    // SAFETY: `vtbl` is a live resource vtable; slot 2 is IUnknown::Release.
    let prev_release = unsafe { *vtbl.add(2) };
    if prev_release == 0 {
        return;
    }
    let table_ptr = {
        let mut tables = tracked_resource_vtables()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(&cached) = tables.get(&(vtbl as usize)) {
            cached
        } else {
            // SAFETY: Agility 1.620.2 implements ID3D12Resource2 (17 vtable
            // slots); both the real table and our cached mapped-texture table
            // provide that many entries.
            let mut table = [0usize; RESOURCE_VTABLE_SLOTS];
            unsafe { ptr::copy_nonoverlapping(vtbl, table.as_mut_ptr(), RESOURCE_VTABLE_SLOTS) };
            table[2] = tracked_resource_release as *const () as usize;
            let leaked = Box::into_raw(Box::new(table)) as *const usize as usize;
            tables.insert(vtbl as usize, leaked);
            leaked
        }
    };
    let inserted = tracked_resource_release_states()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(
            key,
            TrackedResourceReleaseState {
                prev_release,
            },
        )
        .is_none();
    if !inserted {
        return;
    }
    // SAFETY: the object's first word is its vtable pointer; the cached table
    // copies every slot (including mapped-texture slots 8/9/12) and only
    // replaces slot 2 with our chained Release.
    unsafe { *(resource as *mut *const usize) = table_ptr as *const usize };
}

#[inline]
fn is_tracked_buffer_desc(desc: &mh_d3d12_raw::types::D3D12ResourceDesc) -> bool {
    desc.dimension == mh_d3d12_raw::types::D3D12_RESOURCE_DIMENSION_BUFFER && desc.width > 0
}

/// Registers a title-visible buffer with the TopologyCache and installs the
/// chained Release hook. `gpu_va` is the resource VA (or the title VA for
/// `CreateResourceAtAddress`), `is_upload_heap` the final heap classification.
///
/// # Safety
/// `resource` must be a live `ID3D12Resource*` created for the title.
unsafe fn register_title_tracked_buffer(
    resource: *mut c_void,
    gpu_va: u64,
    size_bytes: u64,
    is_upload_heap: bool,
) {
    if resource.is_null() || gpu_va == 0 || size_bytes == 0 {
        return;
    }
    atole_mh::register_tracked_buffer(resource as usize, gpu_va, size_bytes, is_upload_heap);
    // SAFETY: `resource` is a live title resource; the hook chains any prior
    // wrapper (for example `wrap_mapped_texture`).
    unsafe { install_tracked_resource_release_hook(resource) };
}

/// Heap type of a placed-resource heap via `ID3D12Heap::GetDesc` (slot 8).
///
/// # Safety
/// `heap` must be null or a live `ID3D12Heap*`.
unsafe fn heap_type_from_heap(heap: *mut c_void) -> mh_d3d12_raw::types::D3D12HeapType {
    if heap.is_null() {
        return mh_d3d12_raw::types::D3D12_HEAP_TYPE_DEFAULT;
    }
    // SAFETY: `heap` is a live COM object whose first word is its vtable.
    let vtbl = unsafe { *(heap as *const *const usize) };
    if vtbl.is_null() {
        return mh_d3d12_raw::types::D3D12_HEAP_TYPE_DEFAULT;
    }
    // SAFETY: `ID3D12Heap::GetDesc` is slot 8 and returns via hidden out-ptr.
    let entry = unsafe { *vtbl.add(8) };
    if entry == 0 {
        return mh_d3d12_raw::types::D3D12_HEAP_TYPE_DEFAULT;
    }
    let get_desc: unsafe extern "system" fn(
        *mut c_void,
        *mut mh_d3d12_raw::types::D3D12HeapDesc,
    ) -> *mut mh_d3d12_raw::types::D3D12HeapDesc = unsafe { std::mem::transmute(entry) };
    let mut desc = mh_d3d12_raw::types::D3D12HeapDesc::default();
    // SAFETY: `heap` is live and `desc` is a writable D3D12_HEAP_DESC.
    let ret = unsafe { get_desc(heap, &mut desc) };
    if ret.is_null() {
        mh_d3d12_raw::types::D3D12_HEAP_TYPE_DEFAULT
    } else {
        desc.properties.typ
    }
}

/// Snapshot of a live resource description (`ID3D12Resource::GetDesc`, slot 10).
///
/// # Safety
/// `resource` must be null or a live `ID3D12Resource*`.
unsafe fn query_resource_desc(
    resource: *mut c_void,
) -> Option<mh_d3d12_raw::types::D3D12ResourceDesc> {
    if resource.is_null() {
        return None;
    }
    // SAFETY: `resource` is live and its first word is its vtable.
    let vtbl = unsafe { *(resource as *const *const usize) };
    if vtbl.is_null() {
        return None;
    }
    // SAFETY: `ID3D12Resource::GetDesc` is slot 10 and uses a hidden out-ptr.
    let entry = unsafe { *vtbl.add(10) };
    if entry == 0 {
        return None;
    }
    let get_desc: unsafe extern "system" fn(
        *mut c_void,
        *mut mh_d3d12_raw::types::D3D12ResourceDesc,
    ) -> *mut mh_d3d12_raw::types::D3D12ResourceDesc = unsafe { std::mem::transmute(entry) };
    let mut desc = mh_d3d12_raw::types::D3D12ResourceDesc::default();
    // SAFETY: `resource` is live and `desc` is a writable description.
    let ret = unsafe { get_desc(resource, &mut desc) };
    (!ret.is_null()).then_some(desc)
}

type CreateCommittedResourceFn = unsafe extern "system" fn(
    *mut c_void,
    *const mh_d3d12_raw::types::D3D12HeapProperties,
    u32,
    *const mh_d3d12_raw::types::D3D12ResourceDesc,
    u32,
    *const c_void,
    *const GUID,
    *mut *mut c_void,
) -> HRESULT;

/// Calls a committed-resource creation path, preferring a PC upload heap when
/// the sanitized console description qualifies as CPU-mappable. Falls back to
/// the caller's original heap/state/description if upload creation fails.
///
/// # Safety
/// `original`, `this`, `heap`, `sanitized_desc`, `clear`, `iid` and `out`
/// must satisfy the D3D12 `CreateCommittedResource` contract for `original`.
#[allow(clippy::too_many_arguments)]
// SAFETY: callers pass the original CreateCommittedResource slot and live
// device plus readable heap/desc/IID/out pointers matching the D3D12 contract;
// descriptors are copied locally and forwarded through that slot.
unsafe fn create_committed_resource_cpu_mappable(
    original: CreateCommittedResourceFn,
    this: *mut c_void,
    heap: *const mh_d3d12_raw::types::D3D12HeapProperties,
    heap_flags: u32,
    sanitized_desc: *const mh_d3d12_raw::types::D3D12ResourceDesc,
    initial_state: u32,
    clear: *const c_void,
    iid: *const GUID,
    out: *mut *mut c_void,
    path: &'static str,
    logged: &AtomicBool,
) -> (HRESULT, ConsoleHeapChoice) {
    // SAFETY: caller guarantees `sanitized_desc` is readable.
    let mut upload_desc = unsafe { *sanitized_desc };
    let mapped_clear = remap_clear_value(clear, upload_desc.format, upload_desc.flags);
    let clear_ptr = mapped_clear
        .as_ref()
        .map_or(clear, |cv| (cv as *const AlignedClearValue).cast::<c_void>());
    // SAFETY: caller guarantees `heap` is null or a readable properties struct.
    let requested_heap = unsafe { heap.as_ref() }.map_or(0, |props| props.typ);
    let choice = choose_console_resource_heap_for_origin(
        &mut upload_desc,
        requested_heap,
        initial_state,
        ConsoleResourceOrigin::Committed,
    );
    let Some((transfer_heap, transfer_state, kind)) = cpu_mappable_heap(choice) else {
        // SAFETY: forwarded unchanged under the caller's D3D12 contract.
        return (
            unsafe {
                original(
                    this,
                    heap,
                    heap_flags,
                    sanitized_desc,
                    initial_state,
                    clear_ptr,
                    iid,
                    out,
                )
            },
            ConsoleHeapChoice::Default,
        );
    };
    if !logged.swap(true, Ordering::Relaxed) {
        logging::info(format_args!(
            "stage=console_cpu_mappable_heap kind={kind} path={path}"
        ));
    }
    if !out.is_null() {
        // SAFETY: `out` is the caller's writable COM out pointer.
        unsafe { *out = ptr::null_mut() };
    }
    // SAFETY: CPU-visible heap/description are valid host values and `out` is
    // writable; the caller's COM contract applies.
    let hr = unsafe {
        original(
            this,
            &transfer_heap,
            0,
            &upload_desc,
            transfer_state,
            clear_ptr,
            iid,
            out,
        )
    };
    if hr >= 0 {
        if choice == ConsoleHeapChoice::CustomUma && !out.is_null() {
            // SAFETY: `out` received a live PC resource from the original call.
            let resource = unsafe { *out };
            // SAFETY: wraps CPU-visible UMA texture Map/Unmap for the title's
            // mapped-texture access pattern.
            unsafe { wrap_mapped_texture(resource, &upload_desc, 0) };
        }
        return (hr, choice);
    }
    logging::warn(format_args!(
        "stage=console_committed_fallback path={path} hr=0x{:08x} dim={} width={}",
        hr as u32, upload_desc.dimension, upload_desc.width
    ));
    if !out.is_null() {
        // SAFETY: `out` is the caller's writable COM out pointer.
        unsafe { *out = ptr::null_mut() };
    }
    // SAFETY: fall back to the caller's original heap/state/description with a
    // cleared out pointer under the same D3D12 contract.
    let hr = unsafe {
        original(
            this,
            heap,
            heap_flags,
            sanitized_desc,
            initial_state,
            clear_ptr,
            iid,
            out,
        )
    };
    (hr, ConsoleHeapChoice::Default)
}

// ---------------------------------------------------------------------------
// Console primitive topology translation
// ---------------------------------------------------------------------------

const D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE: u32 = 3;
/// Console-only `D3D_PRIMITIVE_TOPOLOGY_TYPE` values for rectangle and quad
/// pipelines (`refs/vodka` `pipeline/host.rs`). Both draw as triangles on PC.
const CONSOLE_TOPOLOGY_TYPE_RECTANGLES: u32 = 19;
const CONSOLE_TOPOLOGY_TYPE_QUADS: u32 = 32;

/// Offset of `PrimitiveTopologyType` in a PC 656-byte
/// `D3D12_GRAPHICS_PIPELINE_STATE_DESC` (verified against the Windows SDK
/// layout: tail starts at 88, field at 572).
const GRAPHICS_PIPELINE_STATE_TOPOLOGY_TYPE_OFFSET: usize = 572;

/// Maps a console `D3D12_PRIMITIVE_TOPOLOGY_TYPE` value (pipeline stream
/// subobject 14 / legacy graphics PSO field) to the PC value. Rectangle (19)
/// and quad (32) console pipelines draw as triangles; standard values 0..=4
/// pass through and unknown console-only values become triangles.
pub(crate) fn map_console_primitive_topology_type(value: u32) -> u32 {
    match value {
        0..=4 => value,
        CONSOLE_TOPOLOGY_TYPE_RECTANGLES | CONSOLE_TOPOLOGY_TYPE_QUADS => {
            D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE
        }
        _ => D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
    }
}

/// Logs a console topology rewrite at most once per class (known rectangle /
/// quad mappings as info, unknown console-only values as warning).
pub(crate) fn log_console_topology_mapping(value: u32, mapped: u32) {
    if value == CONSOLE_TOPOLOGY_TYPE_RECTANGLES || value == CONSOLE_TOPOLOGY_TYPE_QUADS {
        static LOGGED: AtomicBool = AtomicBool::new(false);
        if !LOGGED.swap(true, Ordering::Relaxed) {
            logging::info(format_args!(
                "stage=console_pso_topology value={value} mapped={mapped}"
            ));
        }
    } else if value > 4 && value != mapped {
        static LOGGED_UNKNOWN: AtomicBool = AtomicBool::new(false);
        if !LOGGED_UNKNOWN.swap(true, Ordering::Relaxed) {
            logging::warn(format_args!(
                "stage=console_pso_topology_unknown value={value} mapped={mapped}"
            ));
        }
    }
}

/// Synthesizes a `gs_6_6` rectangle-expansion geometry shader via
/// `larp_shader::emit::rect_list_gs` for console `RECTANGLES` (`19`)
/// pipelines that do not supply their own GS (reference:
/// `refs/vodka/crates/larp-gpu/src/pipeline/host.rs`).
fn build_rect_list_gs_if_needed(
    console_topology: u32,
    has_gs: bool,
    vs_dxil: Option<&[u8]>,
    ps_dxil: Option<&[u8]>,
) -> Option<Vec<u8>> {
    if console_topology != CONSOLE_TOPOLOGY_TYPE_RECTANGLES || has_gs {
        return None;
    }
    let vs = vs_dxil?;
    match larp_shader::emit::rect_list_gs(vs, ps_dxil) {
        Ok(gs) => Some(gs),
        Err(err) => {
            static LOGGED: AtomicBool = AtomicBool::new(false);
            if !LOGGED.swap(true, Ordering::Relaxed) {
                logging::warn(format_args!(
                    "stage=rect_gs_emit_failed reason=\"{}\"",
                    sanitize_reason(&err.to_string())
                ));
            }
            None
        }
    }
}

/// Pure mapping plus rate-limited logging when the value changed.
pub(crate) fn map_console_primitive_topology_type_logged(value: u32) -> u32 {
    let mapped = map_console_primitive_topology_type(value);
    if mapped != value {
        log_console_topology_mapping(value, mapped);
    }
    mapped
}

/// Rewrites the 4-byte console topology value at offset 4 of an 8-byte
/// pipeline-stream subobject 14 when it needs PC translation. Returns whether
/// the bytes changed.
pub(crate) fn rewrite_console_topology_subobject(raw: &mut [u8]) -> bool {
    if raw.len() < 8 {
        return false;
    }
    let value = u32::from_le_bytes(raw[4..8].try_into().expect("4 bytes"));
    let mapped = map_console_primitive_topology_type_logged(value);
    if mapped == value {
        return false;
    }
    raw[4..8].copy_from_slice(&mapped.to_le_bytes());
    true
}

/// Rewrites console-only DXGI format codes (`pc_format`) in pipeline-stream
/// format subobjects: `RENDER_TARGET_FORMATS` (type 15, eight formats from
/// offset 4) and `DEPTH_STENCIL_FORMAT` (type 16, one format at offset 4).
/// Returns whether any word changed.
pub(crate) fn rewrite_console_format_subobject(raw: &mut [u8]) -> bool {
    if raw.len() < 8 {
        return false;
    }
    let typ = u32::from_le_bytes(raw[0..4].try_into().expect("4 bytes"));
    let mut changed = false;
    if typ == 15 {
        let end = raw.len().min(4 + 8 * 4);
        let mut at = 4;
        while at + 4 <= end {
            let old = u32::from_le_bytes(raw[at..at + 4].try_into().expect("4 bytes"));
            let new = target_format(pc_format(old));
            if new != old {
                raw[at..at + 4].copy_from_slice(&new.to_le_bytes());
                changed = true;
            }
            at += 4;
        }
    } else if typ == 16 {
        let old = u32::from_le_bytes(raw[4..8].try_into().expect("4 bytes"));
        let new = pc_format(old);
        if new != old {
            raw[4..8].copy_from_slice(&new.to_le_bytes());
            changed = true;
        }
    }
    changed
}

fn graphics_pso_topology_type(desc: &GraphicsPipelineStateDesc) -> u32 {
    let at = GRAPHICS_PIPELINE_STATE_TOPOLOGY_TYPE_OFFSET - GRAPHICS_PIPELINE_STATE_STAGE_PREFIX;
    u32::from_le_bytes(desc.tail[at..at + 4].try_into().expect("4 bytes"))
}

fn set_graphics_pso_topology_type(desc: &mut GraphicsPipelineStateDesc, value: u32) {
    let at = GRAPHICS_PIPELINE_STATE_TOPOLOGY_TYPE_OFFSET - GRAPHICS_PIPELINE_STATE_STAGE_PREFIX;
    desc.tail[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

/// Remaps console-only formats in `RTVFormats[8]` and `DSVFormat` of the
/// classic graphics pipeline description (SDK offsets 580 and 612).
fn rewrite_graphics_pso_formats(desc: &mut GraphicsPipelineStateDesc) {
    const RTV_FORMATS_OFFSET: usize = 580;
    const DSV_FORMAT_OFFSET: usize = 612;
    let rtv_at = RTV_FORMATS_OFFSET - GRAPHICS_PIPELINE_STATE_STAGE_PREFIX;
    for index in 0..8usize {
        let at = rtv_at + index * 4;
        let old = u32::from_le_bytes(desc.tail[at..at + 4].try_into().expect("4 bytes"));
        let new = target_format(pc_format(old));
        if new != old {
            desc.tail[at..at + 4].copy_from_slice(&new.to_le_bytes());
        }
    }
    let dsv_at = DSV_FORMAT_OFFSET - GRAPHICS_PIPELINE_STATE_STAGE_PREFIX;
    let old = u32::from_le_bytes(desc.tail[dsv_at..dsv_at + 4].try_into().expect("4 bytes"));
    let new = pc_format(old);
    if new != old {
        desc.tail[dsv_at..dsv_at + 4].copy_from_slice(&new.to_le_bytes());
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct RootConstants {
    shader_register: u32,
    register_space: u32,
    num_32bit_values: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct RootDescriptor1 {
    shader_register: u32,
    register_space: u32,
    flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct RootDescriptorTable1 {
    num_descriptor_ranges: u32,
    p_descriptor_ranges: *const DescriptorRange1,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct DescriptorRange1 {
    range_type: u32,
    num_descriptors: u32,
    base_shader_register: u32,
    register_space: u32,
    flags: u32,
    offset_in_descriptors_from_table_start: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
union RootParameterUnion {
    descriptor_table: RootDescriptorTable1,
    constants: RootConstants,
    descriptor: RootDescriptor1,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct RootParameter1 {
    parameter_type: u32,
    anonymous: RootParameterUnion,
    shader_visibility: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct StaticSamplerDesc {
    filter: u32,
    address_u: u32,
    address_v: u32,
    address_w: u32,
    mip_lod_bias: f32,
    max_anisotropy: u32,
    comparison_func: u32,
    border_color: u32,
    min_lod: f32,
    max_lod: f32,
    shader_register: u32,
    register_space: u32,
    shader_visibility: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct RootSignatureDesc1 {
    num_parameters: u32,
    p_parameters: *const RootParameter1,
    num_static_samplers: u32,
    p_static_samplers: *const StaticSamplerDesc,
    flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct VersionedRootSignatureDesc {
    version: u32,
    desc_1_1: RootSignatureDesc1,
}

const GRAPHICS_PIPELINE_STATE_DESC_SIZE: usize = 656;
const GRAPHICS_PIPELINE_STATE_STAGE_PREFIX: usize = 88;

/// Prefix of `D3D12_GRAPHICS_PIPELINE_STATE_DESC` (root signature + 5 shader
/// bytecode slots) followed by the untouched remainder of the description.
#[repr(C)]
#[derive(Clone, Copy)]
struct GraphicsPipelineStateDesc {
    p_root_signature: *const c_void,
    vs: ShaderBytecode,
    ps: ShaderBytecode,
    ds: ShaderBytecode,
    hs: ShaderBytecode,
    gs: ShaderBytecode,
    tail: [u8; GRAPHICS_PIPELINE_STATE_DESC_SIZE - GRAPHICS_PIPELINE_STATE_STAGE_PREFIX],
}

const COMPUTE_PIPELINE_STATE_DESC_SIZE: usize = 56;
const COMPUTE_PIPELINE_STATE_STAGE_PREFIX: usize = 24;

/// Prefix of `D3D12_COMPUTE_PIPELINE_STATE_DESC` followed by the untouched
/// remainder (NodeMask, CachedPSO, Flags).
#[repr(C)]
#[derive(Clone, Copy)]
struct ComputePipelineStateDesc {
    p_root_signature: *const c_void,
    cs: ShaderBytecode,
    tail: [u8; COMPUTE_PIPELINE_STATE_DESC_SIZE - COMPUTE_PIPELINE_STATE_STAGE_PREFIX],
}

const _: () = {
    assert!(size_of::<ShaderBytecode>() == 16);
    assert!(size_of::<RootConstants>() == 12);
    assert!(size_of::<RootDescriptor1>() == 12);
    assert!(size_of::<RootDescriptorTable1>() == 16);
    assert!(offset_of!(RootDescriptorTable1, p_descriptor_ranges) == 8);
    assert!(size_of::<DescriptorRange1>() == 24);
    assert!(size_of::<RootParameterUnion>() == 16);
    assert!(size_of::<RootParameter1>() == 32);
    assert!(offset_of!(RootParameter1, anonymous) == 8);
    assert!(offset_of!(RootParameter1, shader_visibility) == 24);
    assert!(size_of::<StaticSamplerDesc>() == 52);
    assert!(size_of::<RootSignatureDesc1>() == 40);
    assert!(offset_of!(RootSignatureDesc1, p_parameters) == 8);
    assert!(offset_of!(RootSignatureDesc1, num_static_samplers) == 16);
    assert!(offset_of!(RootSignatureDesc1, p_static_samplers) == 24);
    assert!(offset_of!(RootSignatureDesc1, flags) == 32);
    assert!(size_of::<VersionedRootSignatureDesc>() == 48);
    assert!(offset_of!(VersionedRootSignatureDesc, desc_1_1) == 8);
    assert!(size_of::<GraphicsPipelineStateDesc>() == GRAPHICS_PIPELINE_STATE_DESC_SIZE);
    assert!(offset_of!(GraphicsPipelineStateDesc, vs) == 8);
    assert!(offset_of!(GraphicsPipelineStateDesc, ps) == 24);
    assert!(offset_of!(GraphicsPipelineStateDesc, ds) == 40);
    assert!(offset_of!(GraphicsPipelineStateDesc, hs) == 56);
    assert!(offset_of!(GraphicsPipelineStateDesc, gs) == 72);
    assert!(size_of::<ComputePipelineStateDesc>() == COMPUTE_PIPELINE_STATE_DESC_SIZE);
    assert!(offset_of!(ComputePipelineStateDesc, cs) == 8);
    assert!(GRAPHICS_PIPELINE_STATE_TOPOLOGY_TYPE_OFFSET >= GRAPHICS_PIPELINE_STATE_STAGE_PREFIX);
    assert!(
        GRAPHICS_PIPELINE_STATE_TOPOLOGY_TYPE_OFFSET - GRAPHICS_PIPELINE_STATE_STAGE_PREFIX + 4
            <= GRAPHICS_PIPELINE_STATE_DESC_SIZE - GRAPHICS_PIPELINE_STATE_STAGE_PREFIX
    );
};

// ---------------------------------------------------------------------------
// HostShader payload serialization (magic HSH1)
// ---------------------------------------------------------------------------

const HOST_SHADER_MAGIC: &[u8; 4] = b"HSH1";
const MAX_PAYLOAD_VEC_LEN: usize = 1_000_000;

fn stage_to_tag(stage: HwStage) -> u8 {
    match stage {
        HwStage::Ls => 0,
        HwStage::Hs => 1,
        HwStage::Es => 2,
        HwStage::Gs => 3,
        HwStage::Vs => 4,
        HwStage::Ps => 5,
        HwStage::Ms => 6,
        HwStage::Cs => 7,
    }
}

fn stage_from_tag(tag: u8) -> Result<HwStage, String> {
    match tag {
        0 => Ok(HwStage::Ls),
        1 => Ok(HwStage::Hs),
        2 => Ok(HwStage::Es),
        3 => Ok(HwStage::Gs),
        4 => Ok(HwStage::Vs),
        5 => Ok(HwStage::Ps),
        6 => Ok(HwStage::Ms),
        7 => Ok(HwStage::Cs),
        _ => Err(format!("invalid shader stage tag {tag}")),
    }
}

fn root_type_to_tag(root: RootType) -> (u8, u32) {
    match root {
        RootType::Constants => (0, 0),
        RootType::Descriptor => (1, 0),
        RootType::Table => (2, 0),
        RootType::ImmediateSampler => (3, 0),
        RootType::ResourceHeap => (4, 0),
        RootType::SamplerHeap => (5, 0),
        RootType::Other(n) => (6, n),
    }
}

fn root_type_from_tag(tag: u8, other: u32) -> Result<RootType, String> {
    match tag {
        0 => Ok(RootType::Constants),
        1 => Ok(RootType::Descriptor),
        2 => Ok(RootType::Table),
        3 => Ok(RootType::ImmediateSampler),
        4 => Ok(RootType::ResourceHeap),
        5 => Ok(RootType::SamplerHeap),
        6 => Ok(RootType::Other(other)),
        _ => Err(format!("invalid root type tag {tag}")),
    }
}

fn push_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn push_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    push_u32(out, bytes.len() as u32);
    out.extend_from_slice(bytes);
}

/// Serializes a final `HostShader` (translated and replaced) as the shader
/// cache payload. Format: `HSH1` followed by little-endian fields and bounded
/// length prefixes.
pub fn encode_host_shader(host: &HostShader) -> Vec<u8> {
    let mut out = Vec::with_capacity(host.dxil.len().saturating_add(256));
    out.extend_from_slice(HOST_SHADER_MAGIC);
    out.push(stage_to_tag(host.stage));
    push_bytes(&mut out, &host.dxil);

    push_u32(&mut out, host.user_data.len() as u32);
    for u in &host.user_data {
        push_u32(&mut out, u.index);
        out.push(u.slot);
        let (tag, other) = root_type_to_tag(u.root);
        out.push(tag);
        if tag == 6 {
            push_u32(&mut out, other);
        }
        push_u32(&mut out, u.dword);
    }

    push_u32(&mut out, host.samplers.len() as u32);
    for words in &host.samplers {
        for &word in words {
            push_u32(&mut out, word);
        }
    }

    push_u32(&mut out, host.static_samplers.len() as u32);
    for s in &host.static_samplers {
        push_u32(&mut out, s.filter);
        for &a in &s.address {
            push_u32(&mut out, a);
        }
        push_u32(&mut out, s.mip_lod_bias.to_bits());
        push_u32(&mut out, s.max_anisotropy);
        push_u32(&mut out, s.comparison);
        push_u32(&mut out, s.border);
        push_u32(&mut out, s.min_lod.to_bits());
        push_u32(&mut out, s.max_lod.to_bits());
    }

    push_bytes(&mut out, &host.root_cbvs);
    push_bytes(&mut out, &host.root_srvs);
    push_bytes(&mut out, &host.root_uavs);

    push_u32(&mut out, host.root_indexed_views.len() as u32);
    for v in &host.root_indexed_views {
        out.push(v.table_slot);
        out.push(v.constant_slot);
        push_u32(&mut out, v.constant_dword);
        push_u32(&mut out, v.byte_offset);
        out.push(v.shift);
    }

    push_u32(&mut out, host.half_views.len() as u32);
    for &(slot, dword) in &host.half_views {
        out.push(slot);
        push_u32(&mut out, dword);
    }
    push_u32(&mut out, host.half_accesses);
    push_u32(&mut out, host.lds_meetings[0]);
    push_u32(&mut out, host.lds_meetings[1]);

    push_u32(&mut out, host.constant_reads.len() as u32);
    for &(slot, dword, end, computed) in &host.constant_reads {
        out.push(slot);
        push_u32(&mut out, dword);
        push_u32(&mut out, end);
        push_u32(&mut out, computed);
    }

    push_u32(&mut out, host.slot_views.len() as u32);
    for &(slot, entry) in &host.slot_views {
        out.push(slot);
        push_u32(&mut out, entry);
    }

    push_u32(&mut out, host.promoted_cbvs.len() as u32);
    for &(b_reg, table_slot, entry) in &host.promoted_cbvs {
        out.push(b_reg);
        out.push(table_slot);
        push_u32(&mut out, entry);
    }

    push_u32(&mut out, host.promoted_srvs.len() as u32);
    for &(t_reg, table_slot, entry, max_bytes) in &host.promoted_srvs {
        out.push(t_reg);
        out.push(table_slot);
        push_u32(&mut out, entry);
        push_u32(&mut out, max_bytes);
    }

    push_u32(&mut out, host.promoted_table_srvs.len() as u32);
    for &(t_reg, table_slot, entry, shape) in &host.promoted_table_srvs {
        out.push(t_reg);
        out.push(table_slot);
        push_u32(&mut out, entry);
        out.push(shape);
    }
    out.push(host.promoted_bundle);

    push_u32(&mut out, host.promoted_samplers.len() as u32);
    for &(s_reg, table_slot, first, count) in &host.promoted_samplers {
        out.push(s_reg);
        out.push(table_slot);
        push_u32(&mut out, first);
        out.push(count);
    }

    push_u32(&mut out, host.promoted_table_uavs.len() as u32);
    for &(u_reg, table_slot, entry, shape) in &host.promoted_table_uavs {
        out.push(u_reg);
        out.push(table_slot);
        push_u32(&mut out, entry);
        out.push(shape);
    }
    out.push(host.raw_uav_shift_base);
    out.push(u8::from(host.packed_shifts));
    out
}

struct PayloadReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> PayloadReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.data.len().saturating_sub(self.pos)
    }

    fn take(&mut self, len: usize) -> Result<&'a [u8], String> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or_else(|| "payload length overflow".to_owned())?;
        if end > self.data.len() {
            return Err("truncated HostShader payload".to_owned());
        }
        let bytes = &self.data[self.pos..end];
        self.pos = end;
        Ok(bytes)
    }

    fn u8(&mut self) -> Result<u8, String> {
        Ok(self.take(1)?[0])
    }

    fn u32(&mut self) -> Result<u32, String> {
        let bytes = self.take(4)?;
        let array: [u8; 4] = bytes
            .try_into()
            .map_err(|_| "invalid u32 field".to_owned())?;
        Ok(u32::from_le_bytes(array))
    }

    fn f32_bits(&mut self) -> Result<f32, String> {
        Ok(f32::from_bits(self.u32()?))
    }

    fn bool(&mut self) -> Result<bool, String> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            other => Err(format!("invalid bool byte {other}")),
        }
    }

    fn count(&mut self, min_bytes: usize, what: &str) -> Result<usize, String> {
        let count = usize::try_from(self.u32()?).map_err(|_| format!("{what} count overflow"))?;
        if count > MAX_PAYLOAD_VEC_LEN {
            return Err(format!("{what} count {count} exceeds limit"));
        }
        if count.saturating_mul(min_bytes) > self.remaining() {
            return Err(format!("{what} count {count} exceeds payload"));
        }
        Ok(count)
    }

    fn bytes_vec(&mut self, max: usize, what: &str) -> Result<Vec<u8>, String> {
        let len = usize::try_from(self.u32()?).map_err(|_| format!("{what} length overflow"))?;
        if len > max {
            return Err(format!("{what} length {len} exceeds limit {max}"));
        }
        Ok(self.take(len)?.to_vec())
    }
}

/// Parses a cache payload produced by [`encode_host_shader`].
pub fn decode_host_shader(payload: &[u8]) -> Result<HostShader, String> {
    if payload.len() > MAX_PAYLOAD_BYTES {
        return Err("HostShader payload too large".to_owned());
    }
    if payload.len() < HOST_SHADER_MAGIC.len() + 1 || &payload[..4] != HOST_SHADER_MAGIC {
        return Err("missing HSH1 magic".to_owned());
    }
    let mut r = PayloadReader::new(payload);
    let _ = r.take(4)?;
    let stage = stage_from_tag(r.u8()?)?;
    let dxil = r.bytes_vec(MAX_PAYLOAD_BYTES, "dxil")?;

    let user_data_len = r.count(7, "user_data")?;
    let mut user_data = Vec::with_capacity(user_data_len);
    for _ in 0..user_data_len {
        let index = r.u32()?;
        let slot = r.u8()?;
        let root_tag = r.u8()?;
        let other = if root_tag == 6 { r.u32()? } else { 0 };
        let root = root_type_from_tag(root_tag, other)?;
        let dword = r.u32()?;
        user_data.push(UserData {
            index,
            slot,
            root,
            dword,
        });
    }

    let samplers_len = r.count(16, "samplers")?;
    let mut samplers = Vec::with_capacity(samplers_len);
    for _ in 0..samplers_len {
        let mut words = [0u32; 4];
        for word in &mut words {
            *word = r.u32()?;
        }
        samplers.push(words);
    }

    let static_len = r.count(36, "static_samplers")?;
    let mut static_samplers = Vec::with_capacity(static_len);
    for _ in 0..static_len {
        let filter = r.u32()?;
        let address = [r.u32()?, r.u32()?, r.u32()?];
        let mip_lod_bias = r.f32_bits()?;
        let max_anisotropy = r.u32()?;
        let comparison = r.u32()?;
        let border = r.u32()?;
        let min_lod = r.f32_bits()?;
        let max_lod = r.f32_bits()?;
        static_samplers.push(StaticSampler {
            filter,
            address,
            mip_lod_bias,
            max_anisotropy,
            comparison,
            border,
            min_lod,
            max_lod,
        });
    }

    let root_cbvs = r.bytes_vec(MAX_PAYLOAD_VEC_LEN, "root_cbvs")?;
    let root_srvs = r.bytes_vec(MAX_PAYLOAD_VEC_LEN, "root_srvs")?;
    let root_uavs = r.bytes_vec(MAX_PAYLOAD_VEC_LEN, "root_uavs")?;

    let views_len = r.count(11, "root_indexed_views")?;
    let mut root_indexed_views = Vec::with_capacity(views_len);
    for _ in 0..views_len {
        root_indexed_views.push(larp_shader::resource::RootIndexedView {
            table_slot: r.u8()?,
            constant_slot: r.u8()?,
            constant_dword: r.u32()?,
            byte_offset: r.u32()?,
            shift: r.u8()?,
        });
    }

    let half_views_len = r.count(5, "half_views")?;
    let mut half_views = Vec::with_capacity(half_views_len);
    for _ in 0..half_views_len {
        let slot = r.u8()?;
        let dword = r.u32()?;
        half_views.push((slot, dword));
    }
    let half_accesses = r.u32()?;
    let lds_meetings = [r.u32()?, r.u32()?];

    let reads_len = r.count(13, "constant_reads")?;
    let mut constant_reads = Vec::with_capacity(reads_len);
    for _ in 0..reads_len {
        constant_reads.push((r.u8()?, r.u32()?, r.u32()?, r.u32()?));
    }

    let slot_views_len = r.count(5, "slot_views")?;
    let mut slot_views = Vec::with_capacity(slot_views_len);
    for _ in 0..slot_views_len {
        slot_views.push((r.u8()?, r.u32()?));
    }

    let promoted_cbvs_len = r.count(6, "promoted_cbvs")?;
    let mut promoted_cbvs = Vec::with_capacity(promoted_cbvs_len);
    for _ in 0..promoted_cbvs_len {
        promoted_cbvs.push((r.u8()?, r.u8()?, r.u32()?));
    }

    let promoted_srvs_len = r.count(10, "promoted_srvs")?;
    let mut promoted_srvs = Vec::with_capacity(promoted_srvs_len);
    for _ in 0..promoted_srvs_len {
        promoted_srvs.push((r.u8()?, r.u8()?, r.u32()?, r.u32()?));
    }

    let promoted_table_srvs_len = r.count(7, "promoted_table_srvs")?;
    let mut promoted_table_srvs = Vec::with_capacity(promoted_table_srvs_len);
    for _ in 0..promoted_table_srvs_len {
        promoted_table_srvs.push((r.u8()?, r.u8()?, r.u32()?, r.u8()?));
    }
    let promoted_bundle = r.u8()?;

    let promoted_samplers_len = r.count(7, "promoted_samplers")?;
    let mut promoted_samplers = Vec::with_capacity(promoted_samplers_len);
    for _ in 0..promoted_samplers_len {
        promoted_samplers.push((r.u8()?, r.u8()?, r.u32()?, r.u8()?));
    }

    let promoted_table_uavs_len = r.count(7, "promoted_table_uavs")?;
    let mut promoted_table_uavs = Vec::with_capacity(promoted_table_uavs_len);
    for _ in 0..promoted_table_uavs_len {
        promoted_table_uavs.push((r.u8()?, r.u8()?, r.u32()?, r.u8()?));
    }
    let raw_uav_shift_base = r.u8()?;
    let packed_shifts = r.bool()?;
    if r.remaining() != 0 {
        return Err("trailing bytes after HostShader payload".to_owned());
    }

    Ok(HostShader {
        stage,
        dxil,
        user_data,
        samplers,
        static_samplers,
        root_cbvs,
        root_srvs,
        root_uavs,
        root_indexed_views,
        half_views,
        half_accesses,
        lds_meetings,
        constant_reads,
        slot_views,
        promoted_cbvs,
        promoted_srvs,
        promoted_table_srvs,
        promoted_bundle,
        promoted_samplers,
        promoted_table_uavs,
        raw_uav_shift_base,
        packed_shifts,
    })
}

// ---------------------------------------------------------------------------
// Flags digest and cache key identity
// ---------------------------------------------------------------------------

fn hex32(bytes: &[u8; 32]) -> String {
    let mut out = String::with_capacity(64);
    for byte in bytes {
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

fn shader_hash_hex(hash: &blake3::Hash) -> String {
    let full = hash.to_hex();
    full.chars().take(16).collect()
}

/// Builds the ATOLE flags digest used in every [`ShaderCacheKey`].
///
/// Any change to adapter identity, AMD/no-DXR policy, translator version,
/// translation environment switches, effective `shader_opt` mask or the
/// active shader-replacement identity changes the digest and therefore the
/// cache key. All parts are canonical and ordered.
#[allow(clippy::too_many_arguments)]
fn host_flags_digest(
    vendor_id: u32,
    device_id: u32,
    device_name: &str,
    policy: &AmdPolicy,
    replacements_identity: Option<&[u8; 32]>,
    env: impl Fn(&str) -> Option<String>,
    shader_opt: u32,
    wave32_supported: bool,
) -> [u8; 32] {
    let mut parts: Vec<String> = vec![
        format!("vendor=0x{vendor_id:04x}"),
        format!("device=0x{device_id:04x}"),
        format!("device_name={device_name}"),
        format!("no_dxr={}", policy.no_dxr),
        format!("guarded_shaders={}", policy.guarded_shaders),
        format!("glass_prepass={}", policy.glass_prepass),
        format!(
            "skip_shadow_mesh={}",
            crate::shadow_skip_label(policy.skip_shadow_mesh)
        ),
        format!("rt_miss={}", policy.rt_miss),
        format!("soft_rt={}", policy.soft_rt),
        format!("fsr={}", policy.fsr),
        format!("frame_generation={}", policy.frame_generation),
        format!("wave64_native={}", policy.wave64_native),
        format!("translator={TRANSLATOR_VERSION}"),
        format!("shader_opt=0x{shader_opt:x}"),
        // Binding the cache identity to the pinned mesh-hybrid DXIL codegen
        // revision invalidates older `atole_shaders.bin` entries whenever the
        // mesh converter/fallback shader emission changes (v11_cg12/cg13 ->
        // v11_cg14).
        format!("dxil_codegen_rev={}", atole_mh::DXIL_CODEGEN_REV),
    ];
    // Hosts whose lanes allow a wave32 retry (min <= 32) can produce a
    // different HostShader for the same console shader than a wave64-only
    // host. Encode only when true so existing wave64-native keys stay valid.
    if wave32_supported {
        parts.push("host_wave32_supported=true".to_owned());
    } else {
        // Wave64-only hosts now refuse wave32-requiring replacements and keep
        // the translator's translation, so older cached payloads that embedded
        // those replacements must miss once and re-translate.
        parts.push("wave32_replacements=refuse".to_owned());
    }
    for &name in larp_shader::SWITCHES {
        let value = env(name).unwrap_or_else(|| "<unset>".to_owned());
        parts.push(format!("{name}={value}"));
    }
    match replacements_identity {
        Some(identity) => parts.push(format!("replacements={}", hex32(identity))),
        None => parts.push("replacements=none".to_owned()),
    }
    let refs: Vec<&str> = parts.iter().map(String::as_str).collect();
    compute_flags_digest(&refs)
}

// ---------------------------------------------------------------------------
// Global host state and initialization
// ---------------------------------------------------------------------------

#[derive(Default, Clone, Copy)]
struct Counters {
    translated: u64,
    replaced: u64,
    guarded: u64,
    miss: u64,
    cached: u64,
    cache_store_failures: u64,
    refused: u64,
    pso_created: u64,
    pso_failed: u64,
}

struct RuntimeState {
    replacements: Option<Replacements>,
    cache: Option<ShaderCache>,
    counters: Counters,
}

struct HostState {
    device: ComPtr<ID3D12Device>,
    barycentrics_supported: bool,
    real_d3d12: &'static RealD3D12,
    probe: HostGpuProbe,
    policy: AmdPolicy,
    atole_flags: [u8; 32],
    runtime: Mutex<RuntimeState>,
    original_vtable: Vec<usize>,
    patched_vtable: &'static [usize],
    orig_add_ref: usize,
    orig_graphics_pso: usize,
    orig_compute_pso: usize,
    orig_pipeline_state: usize,
    orig_create_root_signature: usize,
    orig_custom_heap_properties: usize,
    orig_create_command_queue: usize,
    orig_create_command_list: usize,
    orig_create_committed_resource: usize,
}

static HOST: OnceLock<Result<HostState, String>> = OnceLock::new();
static REAL_D3D12: OnceLock<Result<RealD3D12, &'static str>> = OnceLock::new();

/// Lazily loaded `System32\d3d12.dll` entry table shared by the HLE
/// root-signature pass-through exports and the host device.
pub(crate) fn real_d3d12() -> Result<&'static RealD3D12, &'static str> {
    match REAL_D3D12.get_or_init(|| RealD3D12::load(ptr::null_mut())) {
        Ok(d3d12) => Ok(d3d12),
        Err(err) => Err(*err),
    }
}

fn init_host() -> Result<HostState, String> {
    let (device, probe) = gpu::probe_host_with_device().map_err(|err| err.to_string())?;
    let local_budget_mb = if let Some(vm) = probe.adapter.video_memory {
        logging::info(format_args!(
            "stage=dxgi_vram_budget local_budget_mb={} local_usage_mb={} non_local_budget_mb={} non_local_usage_mb={}",
            vm.local_budget_mb,
            vm.local_usage_mb,
            vm.non_local_budget_mb,
            vm.non_local_usage_mb,
        ));
        // On AMD APU UMA, DXGI reports a single unified `LOCAL` budget covering
        // both dedicated carve-out and shared RAM (`non_local_budget_mb == 0`).
        // Use `dedicated_vram_mb` there to avoid double-counting system RAM.
        if vm.non_local_budget_mb == 0 {
            probe.adapter.dedicated_vram_mb
        } else {
            vm.local_budget_mb
        }
    } else {
        logging::info(format_args!(
            "stage=dxgi_vram_budget unavailable=true dedicated_vram_mb={} shared_system_memory_mb={}",
            probe.adapter.dedicated_vram_mb,
            probe.adapter.shared_system_memory_mb,
        ));
        probe.adapter.dedicated_vram_mb
    };
    let _watchdog_limit_mb = crate::memory::configure_global_watchdog_for_uma(local_budget_mb);
    let real_d3d12 = real_d3d12().map_err(|err| format!("d3d12 load: {err}"))?;
    // Module base map for forensic stack resolution (sanitized: module names
    // only, no paths).
    for name in ["d3d12.dll", "D3D12Core.dll", "dxgi.dll"] {
        let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: `wide` is a valid NUL-terminated UTF-16 module name.
        let module = unsafe {
            windows_sys::Win32::System::LibraryLoader::GetModuleHandleW(wide.as_ptr())
        };
        if !module.is_null() {
            logging::info(format_args!(
                "stage=host_module_base name={name} base=0x{:x}",
                module as usize
            ));
        }
    }

    let config = crate::RuntimeConfig::from_env();
    let policy = AmdPolicy::from_env(
        probe.adapter.vendor_id,
        probe.adapter.device_id,
        probe.raytracing_tier,
        probe.wave_lane_count_min,
        probe.wave_lane_count_max,
    );
    logging::info(format_args!(
        "stage=host_runtime_config capture_enabled={} skip_shadow_mesh_far={} guarded_shaders={} dxr_fallback={} glass_prepass={} fsr={} frame_generation={} watchdog_limit_mb={}",
        config.capture_enabled,
        config.skip_shadow_mesh_far,
        config.enable_amd_guarded_shaders,
        config.enable_dxr_fallback,
        config.amd_glass_prepass,
        config.fsr,
        config.frame_generation,
        config.memory_watchdog_limit_mb
    ));

    // Configure the translator before loading replacements or translating.
    larp_shader::emit::set_host_amd(policy.is_amd);
    larp_shader::emit::set_host_rdna2(
        policy.is_amd && probe.wave_lane_count_min == 32 && probe.wave_lane_count_max >= 64,
    );
    larp_shader::emit::set_host_max_wave(probe.wave_lane_count_max);
    let wave32_supported = probe.wave_lane_count_min <= 32;
    larp_shader::emit::set_host_wave32_supported(wave32_supported);
    larp_shader::emit::set_host_nvidia(probe.adapter.vendor_id == 0x10de);
    let _ = larp_shader::emit::set_host_rx_9000(probe.adapter.vendor_id, probe.adapter.device_id);
    // Portable VODKA view heap limits: the null view sits at 999_999 and the
    // title's view slots end at 1_000_000.
    larp_shader::emit::set_view_heap_limit(999_999);
    larp_shader::emit::set_view_title_limit(1_000_000);
    larp_shader::emit::sites::set_host_no_rt(policy.no_dxr);

    let mesh_plan = crate::mesh::uma_memory_plan(atole_mh::topology_cache_budget_bytes());
    logging::info(format_args!(
        "stage=mesh_memory_plan scratch_pool_mb={} scratch_mib={} fast_slots={} upload_ring_max_mib={} topo_cache_mib={} total_mib={} legacy_total_mib={} saved_mib={}",
        mesh_plan.scratch_pool_mb,
        mesh_plan.scratch_mib,
        mesh_plan.fast_slots,
        mesh_plan.upload_ring_max_bytes >> 20,
        mesh_plan.topology_cache_bytes >> 20,
        mesh_plan.total_bytes >> 20,
        mesh_plan.legacy_total_bytes >> 20,
        mesh_plan.saved_bytes >> 20,
    ));
    let replacements = match Replacements::load_default() {
        Ok(replacements) => {
            logging::info(format_args!(
                "stage=shader_replacements_loaded count={}",
                replacements.len()
            ));
            Some(replacements)
        }
        Err(_) => {
            logging::warn(format_args!("stage=shader_replacements_unavailable"));
            None
        }
    };

    let mut cache_store_failures = 0u64;
    let cache = match ShaderCache::open_default() {
        Ok(cache) => {
            if cache.file_corrupt() {
                logging::warn(format_args!("stage=shader_cache_corrupt_reset"));
            }
            logging::info(format_args!(
                "stage=shader_cache_opened entries={} corrupt_entries={}",
                cache.len(),
                cache.corrupt_entries()
            ));
            Some(cache)
        }
        Err(_) => {
            cache_store_failures = cache_store_failures.saturating_add(1);
            logging::warn(format_args!("stage=shader_cache_unavailable"));
            None
        }
    };

    let replacement_identity = replacements.as_ref().map(Replacements::identity);
    let flags = host_flags_digest(
        probe.adapter.vendor_id,
        probe.adapter.device_id,
        &probe.adapter.name,
        &policy,
        replacement_identity.as_ref(),
        |name| std::env::var_os(name).map(|value| value.to_string_lossy().into_owned()),
        larp_shader::emit::shader_opt(),
        wave32_supported,
    );
    logging::info(format_args!(
        "stage=host_shader_flags digest={} translator={}",
        hex32(&flags),
        TRANSLATOR_VERSION
    ));

    // Prepare and install the patched device vtable before the title can call
    // any method on the returned pointer.
    let device_ptr = device.as_ptr();
    // Agility SDK 1.620.2 exposes ID3D12Device16 (104 real PC slots); a
    // fallback runtime may expose Device15 (94) or Device14 (83). Probe with
    // QueryInterface on the real vtable before overwriting anything so we
    // never read past the runtime's own table, while DXGI (which queries the
    // newest interface it knows) reaches CheckFeatureSupport1 and friends.
    // SAFETY: `device` owns a live COM object whose first word is the vtable
    // pointer; the first three entries are IUnknown QueryInterface/AddRef/
    // Release for every ID3D12Device interface version.
    let pc_slots = unsafe {
        let orig_ptr = *(device_ptr as *const *const usize);
        let qi: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT =
            std::mem::transmute(*orig_ptr);
        let release: unsafe extern "system" fn(*mut c_void) -> u32 =
            std::mem::transmute(*orig_ptr.add(2));
        let mut slots = DEFAULT_PC_DEVICE_VTABLE_SLOTS;
        for (iid, count) in [
            (&IID_ID3D12_DEVICE16, MAX_PC_DEVICE_VTABLE_SLOTS),
            (&IID_ID3D12_DEVICE15, DEVICE15_PC_DEVICE_VTABLE_SLOTS),
            (&IID_ID3D12_DEVICE14, DEFAULT_PC_DEVICE_VTABLE_SLOTS),
        ] {
            let mut queried: *mut c_void = ptr::null_mut();
            if qi(device_ptr.cast::<c_void>(), iid, &mut queried) >= 0 && !queried.is_null() {
                let _ = release(queried);
                slots = count;
                break;
            }
        }
        slots
    };
    // SAFETY: `device` owns a live COM object whose first word is the vtable
    // pointer; `pc_slots` was probed against the runtime's supported
    // interface (≤ 104 entries for Agility 1.620.2 Device16).
    let original_vtable = unsafe {
        let orig_ptr = *(device_ptr as *const *const usize);
        let mut table = vec![0usize; VTABLE_SLOTS];
        ptr::copy_nonoverlapping(orig_ptr, table.as_mut_ptr(), pc_slots);
        table
    };
    let orig_add_ref = original_vtable[SLOT_ADD_REF];
    let orig_graphics_pso = original_vtable[SLOT_CREATE_GRAPHICS_PSO];
    let orig_compute_pso = original_vtable[SLOT_CREATE_COMPUTE_PSO];
    let orig_pipeline_state = original_vtable[SLOT_CREATE_PIPELINE_STATE];
    let orig_create_root_signature = original_vtable[SLOT_CREATE_ROOT_SIGNATURE];
    let orig_custom_heap_properties = original_vtable[SLOT_GET_CUSTOM_HEAP_PROPERTIES];
    let orig_create_command_queue = original_vtable[SLOT_CREATE_COMMAND_QUEUE];
    let orig_create_command_list = original_vtable[SLOT_CREATE_COMMAND_LIST];
    let orig_create_command_signature = original_vtable[SLOT_CREATE_COMMAND_SIGNATURE];
    let orig_create_committed_resource = original_vtable[SLOT_CREATE_COMMITTED_RESOURCE];
    let orig_create_placed_resource = original_vtable[SLOT_CREATE_PLACED_RESOURCE];
    let orig_check_feature_support = original_vtable[SLOT_CHECK_FEATURE_SUPPORT];

    let mut patched =
        vec![hook_console_device_unimplemented as *const () as usize; VTABLE_SLOTS];
    patched[..pc_slots].copy_from_slice(&original_vtable[..pc_slots]);
    patched[SLOT_CREATE_COMMAND_QUEUE] =
        hook_create_command_queue as *const () as usize;
    patched[SLOT_CREATE_COMMAND_ALLOCATOR] =
        hook_create_command_allocator as *const () as usize;
    patched[SLOT_CREATE_DESCRIPTOR_HEAP] =
        hook_create_descriptor_heap as *const () as usize;
    patched[SLOT_CREATE_CONSTANT_BUFFER_VIEW] =
        hook_create_constant_buffer_view as *const () as usize;
    patched[SLOT_CREATE_SHADER_RESOURCE_VIEW] =
        hook_create_shader_resource_view as *const () as usize;
    patched[SLOT_CREATE_UNORDERED_ACCESS_VIEW] =
        hook_create_unordered_access_view as *const () as usize;
    patched[SLOT_CREATE_RENDER_TARGET_VIEW] =
        hook_create_render_target_view as *const () as usize;
    patched[SLOT_CREATE_DEPTH_STENCIL_VIEW] =
        hook_create_depth_stencil_view as *const () as usize;
    patched[SLOT_CREATE_SAMPLER] = hook_create_sampler as *const () as usize;
    patched[SLOT_COPY_DESCRIPTORS] = hook_copy_descriptors as *const () as usize;
    patched[SLOT_COPY_DESCRIPTORS_SIMPLE] =
        hook_copy_descriptors_simple as *const () as usize;
    patched[SLOT_CREATE_GRAPHICS_PSO] =
        hook_create_graphics_pipeline_state as *const () as usize;
    patched[SLOT_CREATE_COMPUTE_PSO] =
        hook_create_compute_pipeline_state as *const () as usize;
    patched[SLOT_CREATE_ROOT_SIGNATURE] =
        hook_create_root_signature as *const () as usize;
    patched[SLOT_GET_RESOURCE_ALLOCATION_INFO] =
        hook_get_resource_allocation_info as *const () as usize;
    patched[SLOT_GET_CUSTOM_HEAP_PROPERTIES] =
        hook_get_custom_heap_properties as *const () as usize;
    patched[SLOT_CREATE_COMMAND_SIGNATURE] =
        hook_create_command_signature as *const () as usize;
    patched[SLOT_CREATE_FENCE] = hook_create_fence as *const () as usize;
    patched[SLOT_CREATE_PIPELINE_STATE] =
        hook_create_pipeline_state as *const () as usize;
    patched[SLOT_CREATE_COMMAND_QUEUE_X] =
        hook_create_command_queue_x as *const () as usize;
    patched[SLOT_CREATE_COMMAND_LIST_X] =
        hook_create_command_list_x as *const () as usize;
    patched[SLOT_CREATE_PIPELINE_STATE_CONSOLE] =
        hook_create_pipeline_state_console as *const () as usize;
    patched[SLOT_CREATE_COMMITTED_RESOURCE_X] =
        hook_create_committed_resource_x as *const () as usize;
    patched[SLOT_CREATE_COMMITTED_RESOURCE] =
        hook_create_committed_resource as *const () as usize;
    patched[SLOT_CREATE_HEAP] = hook_create_heap as *const () as usize;
    patched[SLOT_CREATE_PLACED_RESOURCE] =
        hook_create_placed_resource as *const () as usize;
    patched[SLOT_FRAME_SET_INTERVAL] = hook_frame_set_interval as *const () as usize;
    patched[SLOT_FRAME_SCHEDULE] = hook_frame_schedule as *const () as usize;
    patched[SLOT_FRAME_WAIT] = hook_frame_wait as *const () as usize;
    patched[SLOT_FRAME_STATISTICS] = hook_frame_statistics as *const () as usize;
    patched[SLOT_CONSOLE_CREATE_COMMITTED3] =
        hook_console_create_committed3 as *const () as usize;
    patched[SLOT_CONSOLE_CREATE_AT_ADDRESS] =
        hook_console_create_at_address as *const () as usize;
    patched[SLOT_CONSOLE_DEBUG_FILTER] = hook_console_debug_filter as *const () as usize;
    patched[SLOT_CONSOLE_UNKNOWN_PIPELINE_57] =
        hook_console_unknown_pipeline_57 as *const () as usize;
    patched[SLOT_CONSOLE_CREATE_SAMPLER_X] =
        hook_console_create_sampler_x as *const () as usize;
    patched[SLOT_CONSOLE_CREATE_COMPUTE_X] =
        hook_console_create_compute_x as *const () as usize;
    patched[SLOT_CONSOLE_UNKNOWN_PIPELINE_67] =
        hook_console_unknown_pipeline_67 as *const () as usize;
    patched[SLOT_CONSOLE_CREATE_PLACED_SRV] =
        hook_console_create_placed_srv as *const () as usize;
    patched[SLOT_CONSOLE_CREATE_PLACED_UAV] =
        hook_console_create_placed_uav as *const () as usize;
    patched[SLOT_CONSOLE_GET_RESOURCE_ALLOCATION_INFO2] =
        hook_console_get_resource_allocation_info2 as *const () as usize;
    patched[SLOT_CONSOLE_REGISTER_PAGE_POOL] =
        hook_console_register_page_pool as *const () as usize;
    patched[SLOT_CONSOLE_UNREGISTER_PAGE_POOL] =
        hook_console_unregister_page_pool as *const () as usize;
    if trace_device_slots_enabled() {
        logging::info(format_args!(
            "stage=device_slot_trace_enabled slots={VTABLE_SLOTS}"
        ));
        for (slot, &target) in original_vtable.iter().enumerate() {
            logging::info(format_args!(
                "stage=device_slot_table slot={slot} {}",
                describe_slot_target(target)
            ));
        }
        let stubs = trace_stub_table();
        let allow = trace_allowlist();
        if !allow.is_empty() {
            logging::info(format_args!(
                "stage=device_slot_trace_allow slots={allow:?}"
            ));
        }
        for (slot, (dst, &stub)) in
            patched.iter_mut().zip(stubs.iter()).enumerate()
        {
            if stub != 0 && !allow.contains(&slot) {
                *dst = stub;
            }
        }
    }
    let patched_vtable: &'static [usize] = Box::leak(patched.into_boxed_slice());
    // SAFETY: `device_ptr` is the live COM object pointer; overwriting its
    // first word with our private vtable pointer is the supported in-place
    // vtable hook technique. `this` remains the real device object and all
    // non-hooked slots still point at the real driver methods.
    unsafe {
        *(device_ptr as *mut *const usize) = patched_vtable.as_ptr();
    }

    // SAFETY: `device` is the live host device; the capability query is cached
    // per device inside atole-mh.
    let barycentrics_supported =
        unsafe { atole_mh::engine::device_barycentrics_supported(device.as_ptr()) };

    let state = HostState {
        device,
        barycentrics_supported,
        real_d3d12,
        probe,
        policy,
        atole_flags: flags,
        runtime: Mutex::new(RuntimeState {
            replacements,
            cache,
            counters: Counters {
                cache_store_failures,
                ..Counters::default()
            },
        }),
        original_vtable,
        patched_vtable,
        orig_add_ref,
        orig_graphics_pso,
        orig_compute_pso,
        orig_pipeline_state,
        orig_create_root_signature,
        orig_custom_heap_properties,
        orig_create_command_queue,
        orig_create_command_list,
        orig_create_committed_resource,
    };
    logging::info(format_args!(
        "stage=host_vtable_patched slots={} pc_slots={} orig_graphics=0x{:x} orig_compute=0x{:x} orig_stream=0x{:x} patched_graphics=0x{:x} patched_compute=0x{:x}",
        state.original_vtable.len(),
        pc_slots,
        state.original_vtable[SLOT_CREATE_GRAPHICS_PSO],
        state.original_vtable[SLOT_CREATE_COMPUTE_PSO],
        state.orig_pipeline_state,
        state.patched_vtable[SLOT_CREATE_GRAPHICS_PSO],
        state.patched_vtable[SLOT_CREATE_COMPUTE_PSO],
    ));

    // Register the in-process mesh-hybrid bridge for this device (no proxy DLL).
    mh_bridge::init_api(real_d3d12);
    let slots = DeviceSlots {
        create_graphics_pso: orig_graphics_pso,
        create_compute_pso: orig_compute_pso,
        create_root_signature: orig_create_root_signature,
        create_committed_resource: orig_create_committed_resource,
        create_placed_resource: orig_create_placed_resource,
        create_command_signature: orig_create_command_signature,
        check_feature_support: orig_check_feature_support,
        create_pipeline_state: orig_pipeline_state,
        create_command_list: orig_create_command_list,
    };
    // SAFETY: `device_ptr` is a live PC ID3D12Device owned by `state` for the
    // process lifetime; slots were read from its original vtable above.
    unsafe {
        mh_bridge::register_device(device_ptr as *mut c_void, slots);
    }
    Ok(state)
}

fn host() -> Result<&'static HostState, String> {
    match HOST.get_or_init(init_host) {
        Ok(host) => Ok(host),
        Err(err) => Err(err.clone()),
    }
}

/// Far-shadow mesh skip policy parsed once at host setup (or a one-time
/// `RuntimeConfig` fallback when no host is active). Never re-parses env per
/// draw.
pub(crate) fn runtime_shadow_skip() -> ShadowSkip {
    if let Ok(host) = host() {
        return host.policy.skip_shadow_mesh;
    }
    static FALLBACK: OnceLock<ShadowSkip> = OnceLock::new();
    *FALLBACK.get_or_init(|| crate::RuntimeConfig::from_env().skip_shadow_mesh)
}

/// Saved original PC device vtable entry, for callers that must dispatch a
/// real PC interface method whose slot overlaps a console-only hook.
pub(crate) fn original_device_slot(slot: usize) -> Option<usize> {
    let host = host().ok()?;
    host.original_vtable
        .get(slot)
        .copied()
        .filter(|entry| *entry != 0)
}

fn add_ref(host: &HostState, ptr: *mut c_void) -> u32 {
    // SAFETY: `ptr` is our live device object and `orig_add_ref` was copied
    // from slot 1 of its real vtable.
    let add_ref: unsafe extern "system" fn(*mut c_void) -> u32 =
        unsafe { std::mem::transmute(host.orig_add_ref) };
    unsafe { add_ref(ptr) }
}

/// Returns a new owning reference to the host `ID3D12Device` as a raw COM
/// pointer, plus a sanitized capability summary line (no private paths).
pub fn device_with_summary() -> Result<(*mut c_void, String), String> {
    let host = host()?;
    let ptr = host.device.as_ptr() as *mut c_void;
    let _ = add_ref(host, ptr);
    let probe = &host.probe;
    let summary = format!(
        "vendor=0x{:04x} device=0x{:04x} feature_level=0x{:x} mesh_shader_tier={} raytracing_tier={} {} policy: {}",
        probe.adapter.vendor_id,
        probe.adapter.device_id,
        probe.feature_level,
        probe.mesh_shader_tier,
        probe.raytracing_tier,
        crate::gpu_caps_summary(probe),
        crate::amd_policy_summary(&host.policy),
    );
    Ok((ptr, summary))
}

/// Returns a new owning reference to the host `ID3D12Device` as a raw COM
/// pointer. The global host state keeps its own reference for process life.
pub fn device() -> Result<*mut c_void, String> {
    device_with_summary().map(|(ptr, _)| ptr)
}

// ---------------------------------------------------------------------------
// Root signature construction
// ---------------------------------------------------------------------------

fn root_constants_parameter(
    shader_register: u32,
    register_space: u32,
    num_32bit_values: u32,
    visibility: u32,
) -> RootParameter1 {
    RootParameter1 {
        parameter_type: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
        anonymous: RootParameterUnion {
            constants: RootConstants {
                shader_register,
                register_space,
                num_32bit_values,
            },
        },
        shader_visibility: visibility,
    }
}

fn root_descriptor_parameter(
    parameter_type: u32,
    shader_register: u32,
    register_space: u32,
    flags: u32,
    visibility: u32,
) -> RootParameter1 {
    RootParameter1 {
        parameter_type,
        anonymous: RootParameterUnion {
            descriptor: RootDescriptor1 {
                shader_register,
                register_space,
                flags,
            },
        },
        shader_visibility: visibility,
    }
}

fn root_table_parameter(range: *const DescriptorRange1, visibility: u32) -> RootParameter1 {
    RootParameter1 {
        parameter_type: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
        anonymous: RootParameterUnion {
            descriptor_table: RootDescriptorTable1 {
                num_descriptor_ranges: 1,
                p_descriptor_ranges: range,
            },
        },
        shader_visibility: visibility,
    }
}

fn param_dwords(param: &RootParameter1) -> u32 {
    match param.parameter_type {
        D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS => {
            // SAFETY: `parameter_type` selects the active union arm.
            unsafe { param.anonymous.constants.num_32bit_values }
        }
        D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE => 1,
        _ => 2,
    }
}

fn table_srv_range_flags(shapes: impl IntoIterator<Item = u8>) -> u32 {
    let mut has_buffer = false;
    for shape in shapes {
        if matches!(shape & 0x7F, 10 | 11) {
            has_buffer = true;
        }
    }
    // Content may be modified while the GPU executes (store usage is not
    // carried on HostShader), so data volatile is the safe choice.
    let data = D3D12_DESCRIPTOR_RANGE_FLAG_DATA_VOLATILE;
    if has_buffer {
        data | D3D12_DESCRIPTOR_RANGE_FLAG_DESCRIPTORS_STATIC_KEEPING_BUFFER_BOUNDS_CHECKS
    } else {
        data
    }
}

fn root_flags(is_compute: bool, visibilities: &[u32], mesh_shaders: bool) -> u32 {
    let mut flags = D3D12_ROOT_SIGNATURE_FLAG_CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED
        | D3D12_ROOT_SIGNATURE_FLAG_SAMPLER_HEAP_DIRECTLY_INDEXED;
    if is_compute {
        return flags;
    }
    let has = |v: u32| visibilities.contains(&v);
    let is_mesh = has(D3D12_SHADER_VISIBILITY_MESH) || has(D3D12_SHADER_VISIBILITY_AMPLIFICATION);
    if is_mesh {
        flags |= D3D12_ROOT_SIGNATURE_FLAG_DENY_VERTEX_SHADER_ROOT_ACCESS;
        if !has(D3D12_SHADER_VISIBILITY_AMPLIFICATION) {
            flags |= D3D12_ROOT_SIGNATURE_FLAG_DENY_AMPLIFICATION_SHADER_ROOT_ACCESS;
        }
    } else {
        if has(D3D12_SHADER_VISIBILITY_VERTEX) {
            flags |= D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT;
        } else {
            flags |= D3D12_ROOT_SIGNATURE_FLAG_DENY_VERTEX_SHADER_ROOT_ACCESS;
        }
        // Mesh/amplification deny flags require a mesh-shader-capable device
        // (matching upstream `host.rs::root_flags`).
        if mesh_shaders {
            flags |= D3D12_ROOT_SIGNATURE_FLAG_DENY_AMPLIFICATION_SHADER_ROOT_ACCESS
                | D3D12_ROOT_SIGNATURE_FLAG_DENY_MESH_SHADER_ROOT_ACCESS;
        }
    }
    if !has(D3D12_SHADER_VISIBILITY_HULL) {
        flags |= D3D12_ROOT_SIGNATURE_FLAG_DENY_HULL_SHADER_ROOT_ACCESS;
    }
    if !has(D3D12_SHADER_VISIBILITY_DOMAIN) {
        flags |= D3D12_ROOT_SIGNATURE_FLAG_DENY_DOMAIN_SHADER_ROOT_ACCESS;
    }
    if !has(D3D12_SHADER_VISIBILITY_GEOMETRY) {
        flags |= D3D12_ROOT_SIGNATURE_FLAG_DENY_GEOMETRY_SHADER_ROOT_ACCESS;
    }
    if !has(D3D12_SHADER_VISIBILITY_PIXEL) {
        flags |= D3D12_ROOT_SIGNATURE_FLAG_DENY_PIXEL_SHADER_ROOT_ACCESS;
    }
    flags
}

fn static_sampler_desc(register: u32, sampler: &StaticSampler) -> StaticSamplerDesc {
    StaticSamplerDesc {
        filter: sampler.filter,
        address_u: sampler.address[0],
        address_v: sampler.address[1],
        address_w: sampler.address[2],
        mip_lod_bias: sampler.mip_lod_bias,
        max_anisotropy: sampler.max_anisotropy,
        comparison_func: sampler.comparison,
        border_color: sampler.border,
        min_lod: sampler.min_lod,
        max_lod: sampler.max_lod,
        shader_register: register,
        register_space: SAMPLER_SPACE,
        shader_visibility: D3D12_SHADER_VISIBILITY_ALL,
    }
}

fn same_static_sampler(a: &StaticSamplerDesc, b: &StaticSamplerDesc) -> bool {
    a.filter == b.filter
        && a.address_u == b.address_u
        && a.address_v == b.address_v
        && a.address_w == b.address_w
        && a.mip_lod_bias.to_bits() == b.mip_lod_bias.to_bits()
        && a.max_anisotropy == b.max_anisotropy
        && a.comparison_func == b.comparison_func
        && a.border_color == b.border_color
        && a.min_lod.to_bits() == b.min_lod.to_bits()
        && a.max_lod.to_bits() == b.max_lod.to_bits()
        && a.shader_register == b.shader_register
        && a.register_space == b.register_space
        && a.shader_visibility == b.shader_visibility
}

#[derive(Clone, Copy)]
struct TableRange {
    base: u32,
    count: u32,
    flags: u32,
    /// `D3D12_SHADER_VISIBILITY` of the stage whose promotion produced this
    /// range. Ranges from different stages may cover the same synthetic
    /// registers (each stage reads its own mapping); D3D12 allows overlapping
    /// table ranges when their shader visibilities are disjoint.
    visibility: u32,
}

fn add_table_range(
    ranges: &mut Vec<TableRange>,
    base: u32,
    count: u32,
    flags: u32,
    visibility: u32,
    what: &str,
) -> Result<(), String> {
    if count == 0 {
        return Err(format!("{what} has zero descriptors"));
    }
    let end = base
        .checked_add(count)
        .ok_or_else(|| format!("{what} range overflows"))?;
    let mut merged_flags: Option<u32> = None;
    for existing in ranges.iter() {
        if existing.visibility != visibility {
            continue;
        }
        let existing_end = existing.base + existing.count;
        let overlaps = base < existing_end && existing.base < end;
        if overlaps {
            if existing.base == base && existing.count == count {
                // Same register range promoted twice for one visibility with
                // different shapes: keep one range with the union of the
                // conservative flags (e.g. bounds checks for buffer views).
                merged_flags = Some(existing.flags | flags);
                continue;
            }
            return Err(format!(
                "{what} descriptor ranges overlap at registers {base}..{end} and {}..{existing_end} (visibility {visibility})",
                existing.base
            ));
        }
    }
    if let Some(flags) = merged_flags {
        if let Some(existing) = ranges.iter_mut().find(|existing| {
            existing.base == base && existing.count == count && existing.visibility == visibility
        }) {
            existing.flags = flags;
        }
        return Ok(());
    }
    ranges.push(TableRange {
        base,
        count,
        flags,
        visibility,
    });
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TableDescKind {
    Srv,
    Uav,
    Sampler,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PromotedTableBinding {
    host_param: u32,
    table_slot: u8,
    count: u32,
    /// `(offset within the host descriptor range, table entry index)`.
    entries: Vec<(u32, u32)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PromotedSamplerBinding {
    host_param: u32,
    table_slot: u8,
    first_entry: u32,
    count: u32,
}

/// Param-index metadata derived together with the serialized root signature
/// plan so `PsoRootBinding` can never disagree with the host layout.
#[derive(Clone, Debug, Default)]
struct PsoLayout {
    has_user_data: bool,
    user_dwords_total: u32,
    root_bindings: HashMap<(u8, u8), u32>,
    user_constants: HashMap<(u8, u32), Vec<u32>>,
    table_user_dwords: HashMap<u8, Vec<u32>>,
    promoted_table_srvs: Vec<PromotedTableBinding>,
    promoted_table_uavs: Vec<PromotedTableBinding>,
    promoted_samplers: Vec<PromotedSamplerBinding>,
    table_list_counts: HashMap<u8, u32>,
    dynamic_table_lists: HashSet<u8>,
}

fn is_tabled_root_binding(slot: u8, kind: u8) -> bool {
    (kind == 1 && slot == SLOT_TABLES) || (kind == 2 && slot < 64)
}

fn bump_table_list_hint(hints: &mut HashMap<u8, u32>, slot: u8, count: u32) {
    let entry = hints.entry(slot).or_insert(0);
    *entry = (*entry).max(count);
}

struct RootSignaturePlan {
    params: Vec<RootParameter1>,
    /// Boxed so each `DescriptorRange1` address stays stable while the vec
    /// grows; table parameters point at these allocations.
    #[allow(clippy::vec_box)]
    ranges: Vec<Box<DescriptorRange1>>,
    samplers: Vec<StaticSamplerDesc>,
    flags: u32,
    layout: PsoLayout,
}

impl RootSignaturePlan {
    fn as_desc(&self) -> VersionedRootSignatureDesc {
        debug_assert_eq!(
            self.params
                .iter()
                .filter(|p| p.parameter_type == D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE)
                .count(),
            self.ranges.len()
        );
        VersionedRootSignatureDesc {
            version: D3D_ROOT_SIGNATURE_VERSION_1_1,
            desc_1_1: RootSignatureDesc1 {
                num_parameters: self.params.len() as u32,
                p_parameters: if self.params.is_empty() {
                    ptr::null()
                } else {
                    self.params.as_ptr()
                },
                num_static_samplers: self.samplers.len() as u32,
                p_static_samplers: if self.samplers.is_empty() {
                    ptr::null()
                } else {
                    self.samplers.as_ptr()
                },
                flags: self.flags,
            },
        }
    }
}

/// Pure logical root-signature builder from the translated stages' metadata.
fn build_root_signature_plan(
    stages: &[(&HostShader, u32)],
    is_compute: bool,
    mesh_shaders: bool,
) -> Result<RootSignaturePlan, String> {
    if stages.is_empty() {
        return Err("no stages for root signature".to_owned());
    }
    let mut params: Vec<RootParameter1> = Vec::new();
    let mut ranges: Vec<Box<DescriptorRange1>> = Vec::new();
    let mut layout = PsoLayout::default();

    // One union root-constants parameter covering the widest stage user data.
    let max_user_dwords = stages
        .iter()
        .map(|(stage, _)| stage.user_data_dwords())
        .max()
        .unwrap_or(0);
    if max_user_dwords > 0 {
        layout.has_user_data = true;
        layout.user_dwords_total = max_user_dwords;
        params.push(root_constants_parameter(
            0,
            USER_DATA_SPACE,
            max_user_dwords,
            D3D12_SHADER_VISIBILITY_ALL,
        ));
    }

    // Union of root CBVs/SRVs/UAVs, deduplicated by (slot, kind).
    let mut root_bindings: BTreeSet<(u8, u8)> = BTreeSet::new();
    for (stage, _) in stages {
        for &slot in &stage.root_cbvs {
            root_bindings.insert((slot, 0));
        }
        for &slot in &stage.root_srvs {
            root_bindings.insert((slot, 1));
        }
        for &slot in &stage.root_uavs {
            root_bindings.insert((slot, 2));
        }
    }
    for (slot, kind) in root_bindings {
        let tabled = is_tabled_root_binding(slot, kind);
        let host_param = params.len() as u32;
        layout.root_bindings.insert((slot, kind), host_param);
        if tabled {
            let (range_type, flags) = if kind == 2 {
                (
                    D3D12_DESCRIPTOR_RANGE_TYPE_UAV,
                    D3D12_DESCRIPTOR_RANGE_FLAG_DATA_VOLATILE,
                )
            } else {
                (
                    D3D12_DESCRIPTOR_RANGE_TYPE_SRV,
                    D3D12_DESCRIPTOR_RANGE_FLAG_DATA_STATIC_WHILE_SET_AT_EXECUTE,
                )
            };
            let range = DescriptorRange1 {
                range_type,
                num_descriptors: 1,
                base_shader_register: u32::from(slot),
                register_space: ROOT_CBV_SPACE,
                flags,
                offset_in_descriptors_from_table_start: 0,
            };
            ranges.push(Box::new(range));
            let range_ptr: *const DescriptorRange1 = &**ranges.last().expect("range pushed");
            params.push(root_table_parameter(
                range_ptr,
                D3D12_SHADER_VISIBILITY_ALL,
            ));
        } else {
            let (parameter_type, flags) = match kind {
                0 => (
                    D3D12_ROOT_PARAMETER_TYPE_CBV,
                    D3D12_ROOT_DESCRIPTOR_FLAG_DATA_STATIC_WHILE_SET_AT_EXECUTE,
                ),
                1 => (
                    D3D12_ROOT_PARAMETER_TYPE_SRV,
                    D3D12_ROOT_DESCRIPTOR_FLAG_DATA_VOLATILE,
                ),
                _ => (
                    D3D12_ROOT_PARAMETER_TYPE_UAV,
                    D3D12_ROOT_DESCRIPTOR_FLAG_DATA_VOLATILE,
                ),
            };
            params.push(root_descriptor_parameter(
                parameter_type,
                u32::from(slot),
                ROOT_CBV_SPACE,
                flags,
                D3D12_SHADER_VISIBILITY_ALL,
            ));
        }
    }

    // User-data dwords: title constant dwords map to host user-data slots;
    // table user-data dwords receive the table list byte offset times 8.
    let mut table_list_hints: HashMap<u8, u32> = HashMap::new();
    let mut dynamic_table_lists: HashSet<u8> = HashSet::new();
    for (stage, _) in stages {
        for entry in &stage.user_data {
            match entry.root {
                RootType::Constants => {
                    let list = layout
                        .user_constants
                        .entry((entry.slot, entry.dword))
                        .or_default();
                    if !list.contains(&entry.index) {
                        list.push(entry.index);
                    }
                }
                RootType::Table => {
                    let list = layout.table_user_dwords.entry(entry.slot).or_default();
                    if !list.contains(&entry.index) {
                        list.push(entry.index);
                    }
                    bump_table_list_hint(&mut table_list_hints, entry.slot, 1);
                }
                _ => {}
            }
        }
        for &(_, table_slot, entry_index, _) in &stage.promoted_table_srvs {
            bump_table_list_hint(
                &mut table_list_hints,
                table_slot,
                entry_index.saturating_add(1),
            );
        }
        for &(_, table_slot, entry_index, _) in &stage.promoted_table_uavs {
            bump_table_list_hint(
                &mut table_list_hints,
                table_slot,
                entry_index.saturating_add(1),
            );
        }
        for &(table_slot, entry) in &stage.slot_views {
            if entry == larp_shader::emit::EVERY_ENTRY {
                dynamic_table_lists.insert(table_slot);
            } else {
                bump_table_list_hint(&mut table_list_hints, table_slot, entry.saturating_add(1));
            }
        }
        for &(table_slot, dword, _, _) in &stage.constant_reads {
            bump_table_list_hint(&mut table_list_hints, table_slot, dword / 8 + 1);
        }
    }
    layout.table_list_counts = table_list_hints;
    layout.dynamic_table_lists = dynamic_table_lists;

    // Promoted table SRVs in PROMOTED_TABLE_SRV_SPACE (space2). Ranges are
    // per stage with that stage's visibility (matching upstream `host.rs`):
    // two stages can promote different mappings for the same synthetic
    // registers, and D3D12 only allows the ranges to overlap when their
    // shader visibilities are disjoint.
    let mut promoted_srv_ranges: Vec<TableRange> = Vec::new();
    for (stage, visibility) in stages {
        let (own_tables, bundled) = stage.table_srv_split();
        for &(t_reg, _, _, encoded_shape) in own_tables {
            add_table_range(
                &mut promoted_srv_ranges,
                u32::from(t_reg),
                1,
                table_srv_range_flags(std::iter::once(encoded_shape)),
                *visibility,
                "promoted table SRV",
            )?;
        }
        if let Some((first_reg, count)) = stage.bundle_range() {
            add_table_range(
                &mut promoted_srv_ranges,
                u32::from(first_reg),
                u32::from(count),
                table_srv_range_flags(bundled.iter().map(|entry| entry.3)),
                *visibility,
                "promoted bundle SRV",
            )?;
        }
    }
    let promoted_srv_param_base = params.len() as u32;
    for range in &promoted_srv_ranges {
        ranges.push(Box::new(DescriptorRange1 {
            range_type: D3D12_DESCRIPTOR_RANGE_TYPE_SRV,
            num_descriptors: range.count,
            base_shader_register: range.base,
            register_space: PROMOTED_TABLE_SRV_SPACE,
            flags: range.flags,
            offset_in_descriptors_from_table_start: 0,
        }));
        let range_ptr: *const DescriptorRange1 = &**ranges.last().expect("range pushed");
        params.push(root_table_parameter(range_ptr, range.visibility));
    }
    let record_unique = |list: &mut Vec<PromotedTableBinding>, binding: PromotedTableBinding| {
        if !list.contains(&binding) {
            list.push(binding);
        }
    };
    for (stage, visibility) in stages {
        let (own_tables, bundled) = stage.table_srv_split();
        for &(t_reg, table_slot, entry_index, _encoded_shape) in own_tables {
            if let Some(index) = promoted_srv_ranges.iter().position(|range| {
                range.base == u32::from(t_reg)
                    && range.count == 1
                    && range.visibility == *visibility
            }) {
                record_unique(
                    &mut layout.promoted_table_srvs,
                    PromotedTableBinding {
                        host_param: promoted_srv_param_base + index as u32,
                        table_slot,
                        count: 1,
                        entries: vec![(0, entry_index)],
                    },
                );
            }
        }
        if let Some((first_reg, count)) = stage.bundle_range() {
            if let Some(index) = promoted_srv_ranges.iter().position(|range| {
                range.base == u32::from(first_reg)
                    && range.count == u32::from(count)
                    && range.visibility == *visibility
            }) {
                let host_param = promoted_srv_param_base + index as u32;
                let mut by_slot: BTreeMap<u8, Vec<(u32, u32)>> = BTreeMap::new();
                for &(t_reg, table_slot, entry_index, _) in bundled {
                    by_slot
                        .entry(table_slot)
                        .or_default()
                        .push((u32::from(t_reg.saturating_sub(first_reg)), entry_index));
                }
                for (table_slot, entries) in by_slot {
                    record_unique(
                        &mut layout.promoted_table_srvs,
                        PromotedTableBinding {
                            host_param,
                            table_slot,
                            count: u32::from(count),
                            entries,
                        },
                    );
                }
            }
        }
    }
    // Promoted sampler tables in space2 (volatile descriptors).
    let mut promoted_sampler_ranges: Vec<TableRange> = Vec::new();
    for (stage, visibility) in stages {
        for &(s_reg, _, _, count) in &stage.promoted_samplers {
            add_table_range(
                &mut promoted_sampler_ranges,
                u32::from(s_reg),
                u32::from(count),
                D3D12_DESCRIPTOR_RANGE_FLAG_DESCRIPTORS_VOLATILE,
                *visibility,
                "promoted sampler table",
            )?;
        }
    }
    let promoted_sampler_param_base = params.len() as u32;
    for range in &promoted_sampler_ranges {
        ranges.push(Box::new(DescriptorRange1 {
            range_type: D3D12_DESCRIPTOR_RANGE_TYPE_SAMPLER,
            num_descriptors: range.count,
            base_shader_register: range.base,
            register_space: PROMOTED_TABLE_SRV_SPACE,
            flags: range.flags,
            offset_in_descriptors_from_table_start: 0,
        }));
        let range_ptr: *const DescriptorRange1 = &**ranges.last().expect("range pushed");
        params.push(root_table_parameter(range_ptr, range.visibility));
    }
    for (stage, visibility) in stages {
        for &(s_reg, table_slot, first_entry, count) in &stage.promoted_samplers {
            if let Some(index) = promoted_sampler_ranges.iter().position(|range| {
                range.base == u32::from(s_reg)
                    && range.count == u32::from(count)
                    && range.visibility == *visibility
            }) {
                let binding = PromotedSamplerBinding {
                    host_param: promoted_sampler_param_base + index as u32,
                    table_slot,
                    first_entry,
                    count: u32::from(count),
                };
                if !layout.promoted_samplers.contains(&binding) {
                    layout.promoted_samplers.push(binding);
                }
            }
        }
    }

    // Promoted table UAVs in space2: one contiguous range per stage when
    // multiple entries exist, matching upstream `host.rs`.
    let mut promoted_uav_ranges: Vec<TableRange> = Vec::new();
    for (stage, visibility) in stages {
        if stage.promoted_table_uavs.is_empty() {
            continue;
        }
        let first_u = stage
            .promoted_table_uavs
            .iter()
            .map(|entry| entry.0)
            .min()
            .unwrap_or(0);
        let last_u = stage
            .promoted_table_uavs
            .iter()
            .map(|entry| entry.0)
            .max()
            .unwrap_or(0);
        let count = u32::from(
            last_u
                .checked_sub(first_u)
                .ok_or_else(|| "promoted table UAV register underflow".to_owned())?,
        ) + 1;
        let has_buffer = stage
            .promoted_table_uavs
            .iter()
            .any(|entry| matches!(entry.3 & 0x3F, 10 | 11));
        let flags = if has_buffer {
            D3D12_DESCRIPTOR_RANGE_FLAG_DATA_VOLATILE
                | D3D12_DESCRIPTOR_RANGE_FLAG_DESCRIPTORS_STATIC_KEEPING_BUFFER_BOUNDS_CHECKS
        } else {
            D3D12_DESCRIPTOR_RANGE_FLAG_DATA_VOLATILE
        };
        add_table_range(
            &mut promoted_uav_ranges,
            u32::from(first_u),
            count,
            flags,
            *visibility,
            "promoted table UAV",
        )?;
    }
    let promoted_uav_param_base = params.len() as u32;
    for range in &promoted_uav_ranges {
        ranges.push(Box::new(DescriptorRange1 {
            range_type: D3D12_DESCRIPTOR_RANGE_TYPE_UAV,
            num_descriptors: range.count,
            base_shader_register: range.base,
            register_space: PROMOTED_TABLE_SRV_SPACE,
            flags: range.flags,
            offset_in_descriptors_from_table_start: 0,
        }));
        let range_ptr: *const DescriptorRange1 = &**ranges.last().expect("range pushed");
        params.push(root_table_parameter(range_ptr, range.visibility));
    }
    for (stage, visibility) in stages {
        if stage.promoted_table_uavs.is_empty() {
            continue;
        }
        let first_u = stage
            .promoted_table_uavs
            .iter()
            .map(|entry| entry.0)
            .min()
            .unwrap_or(0);
        let last_u = stage
            .promoted_table_uavs
            .iter()
            .map(|entry| entry.0)
            .max()
            .unwrap_or(0);
        let count = u32::from(last_u.saturating_sub(first_u)) + 1;
        if let Some(index) = promoted_uav_ranges.iter().position(|range| {
            range.base == u32::from(first_u)
                && range.count == count
                && range.visibility == *visibility
        }) {
            let host_param = promoted_uav_param_base + index as u32;
            let mut by_slot: BTreeMap<u8, Vec<(u32, u32)>> = BTreeMap::new();
            for &(u_reg, table_slot, entry_index, _) in &stage.promoted_table_uavs {
                by_slot
                    .entry(table_slot)
                    .or_default()
                    .push((u32::from(u_reg.saturating_sub(first_u)), entry_index));
            }
            for (table_slot, entries) in by_slot {
                let binding = PromotedTableBinding {
                    host_param,
                    table_slot,
                    count,
                    entries,
                };
                if !layout.promoted_table_uavs.contains(&binding) {
                    layout.promoted_table_uavs.push(binding);
                }
            }
        }
    }

    // Union of static samplers by register index. When every stage declaring
    // `s{index}` agrees, emit one `ALL`-visibility sampler; when distinct
    // stages disagree, emit per-stage visibility entries. Conflicting
    // declarations within the same visibility remain a hard error.
    let mut static_by_index: BTreeMap<usize, Vec<(u32, StaticSamplerDesc)>> = BTreeMap::new();
    for (stage, visibility) in stages {
        for (index, sampler) in stage.static_samplers.iter().enumerate() {
            let desc = static_sampler_desc(index as u32, sampler);
            let entries = static_by_index.entry(index).or_default();
            if let Some((_, existing)) = entries.iter().find(|(v, _)| *v == *visibility) {
                if !same_static_sampler(existing, &desc) {
                    return Err(format!(
                        "static sampler s{index} conflicts within visibility {visibility}"
                    ));
                }
            } else {
                entries.push((*visibility, desc));
            }
        }
    }
    let mut samplers: Vec<StaticSamplerDesc> = Vec::new();
    for entries in static_by_index.into_values() {
        let first = entries[0].1;
        let all_match = entries
            .iter()
            .all(|(_, desc)| same_static_sampler(&first, desc));
        if all_match {
            samplers.push(first);
        } else {
            for (visibility, mut desc) in entries {
                desc.shader_visibility = visibility;
                samplers.push(desc);
            }
        }
    }

    let visibilities: Vec<u32> = stages.iter().map(|(_, visibility)| *visibility).collect();
    let flags = root_flags(is_compute, &visibilities, mesh_shaders);

    let dwords: u32 = params.iter().map(param_dwords).sum();
    if dwords > ROOT_SIGNATURE_DWORD_LIMIT {
        return Err(format!(
            "root signature needs {dwords} DWORDs (limit {ROOT_SIGNATURE_DWORD_LIMIT})"
        ));
    }

    Ok(RootSignaturePlan {
        params,
        ranges,
        samplers,
        flags,
        layout,
    })
}

fn blob_bytes(blob: &ComPtr<ID3DBlob>) -> (*const u8, usize) {
    // SAFETY: `blob` owns a live ID3DBlob; its vtable exposes the buffer
    // pointer and length until the blob is released.
    unsafe {
        let vtbl = &*(*blob.as_ptr()).vtbl;
        let ptr = (vtbl.get_buffer_pointer)(blob.as_ptr()) as *const u8;
        let len = (vtbl.get_buffer_size)(blob.as_ptr());
        (ptr, len)
    }
}

fn take_blob_text(blob: ComPtr<ID3DBlob>) -> String {
    let (ptr, len) = blob_bytes(&blob);
    if ptr.is_null() || len == 0 {
        return "empty blob".to_owned();
    }
    // SAFETY: the blob's buffer stays alive while `blob` owns it.
    let bytes = unsafe { std::slice::from_raw_parts(ptr, len) };
    let text = String::from_utf8_lossy(bytes);
    sanitize_reason(text.trim_end_matches('\0'))
}

fn create_root_signature_from_plan(
    host: &HostState,
    plan: &RootSignaturePlan,
) -> Result<ComPtr<ID3D12RootSignature>, String> {
    let serialize: PfnD3D12SerializeVersionedRootSignature = host
        .real_d3d12
        .serialize_versioned_root_signature
        .ok_or_else(|| "D3D12SerializeVersionedRootSignature unavailable".to_owned())?;
    let desc = plan.as_desc();
    let mut blob: *mut ID3DBlob = ptr::null_mut();
    let mut error_blob: *mut ID3DBlob = ptr::null_mut();
    // SAFETY: `desc` points at live plan arrays; out pointers are writable.
    let hr = unsafe {
        serialize(
            (&desc as *const VersionedRootSignatureDesc).cast::<c_void>(),
            &mut blob,
            &mut error_blob,
        )
    };
    if hr < 0 || blob.is_null() {
        let reason = if error_blob.is_null() {
            format!("D3D12SerializeVersionedRootSignature failed (0x{:08x})", hr as u32)
        } else {
            // SAFETY: D3D12 returned an owning ID3DBlob reference in error_blob.
            let err = unsafe { ComPtr::<ID3DBlob>::from_raw(error_blob) };
            err.map(take_blob_text)
                .unwrap_or_else(|| format!("serialize failed (0x{:08x})", hr as u32))
        };
        if !blob.is_null() {
            // SAFETY: release any blob the runtime returned alongside the error.
            drop(unsafe { ComPtr::<ID3DBlob>::from_raw(blob) });
        }
        return Err(reason);
    }
    // SAFETY: D3D12 returned an owning ID3DBlob reference in `blob`.
    let blob = unsafe { ComPtr::<ID3DBlob>::from_raw(blob) }
        .ok_or_else(|| "null root signature blob".to_owned())?;
    if !error_blob.is_null() {
        // SAFETY: release any unexpected error blob on the success path.
        drop(unsafe { ComPtr::<ID3DBlob>::from_raw(error_blob) });
    }
    let (ptr, len) = blob_bytes(&blob);
    if ptr.is_null() || len == 0 {
        return Err("empty serialized root signature".to_owned());
    }
    // Identical serialized root signatures can share one host object. PSO
    // precompile creates tens of thousands of pipelines from the same small
    // set of stage layouts; creating a fresh root signature for every PSO
    // exhausts the runtime/driver after ~50k objects.
    let digest = *blake3::hash(
        // SAFETY: `ptr` covers `len` bytes while `blob` is alive.
        unsafe { std::slice::from_raw_parts(ptr, len) },
    )
    .as_bytes();
    if let Some(existing) = root_signature_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&digest)
        .copied()
    {
        let raw = existing as *mut ID3D12RootSignature;
        // SAFETY: the cache holds a permanent reference to this live root
        // signature; AddRef creates the caller's owning reference.
        let vtbl = unsafe { *(raw as *const *const mh_d3d12_raw::vtables::IUnknownVtbl) };
        // SAFETY: `(*vtbl).add_ref` is the IUnknown::AddRef slot of the live cached
        // root signature.
        let add_ref: unsafe extern "system" fn(*mut c_void) -> u32 =
            unsafe { std::mem::transmute((*vtbl).add_ref) };
        // SAFETY: `raw` is a live COM object.
        unsafe { add_ref(raw.cast::<c_void>()) };
        ROOT_SIG_CACHE_HITS.fetch_add(1, Ordering::Relaxed);
        // SAFETY: AddRef added the owning reference for this ComPtr.
        return unsafe { ComPtr::<ID3D12RootSignature>::from_raw(raw) }
            .ok_or_else(|| "null cached root signature".to_owned());
    }
    let create: unsafe extern "system" fn(
        *mut c_void,
        u32,
        *const c_void,
        usize,
        *const GUID,
        *mut *mut c_void,
    ) -> HRESULT = unsafe { std::mem::transmute(host.orig_create_root_signature) };
    let mut raw: *mut c_void = ptr::null_mut();
    // SAFETY: `host.device` is live, `ptr` covers `len` bytes while `blob`
    // is alive, and `raw` is a writable out pointer.
    let mut hr = unsafe {
        create(
            host.device.as_ptr().cast::<c_void>(),
            0,
            ptr.cast::<c_void>(),
            len,
            &IID_ID3D12_ROOT_SIGNATURE,
            &mut raw,
        )
    };
    if hr < 0 {
        // Devices without mesh-shader support reject root signatures whose
        // parameters/static samplers use MESH/AMPLIFICATION visibility. Retry
        // with the host-safe remap (`MESH -> VERTEX`, `AMPLIFICATION -> HULL`,
        // deny flags cleared) while keeping the original blob for the
        // `atole-mh` aux variants below.
        let original = unsafe { std::slice::from_raw_parts(ptr, len) };
        if let Some(host_blob) = atole_mh::build_host_root_signature_blob(original) {
            if host_blob.len() >= 16 && host_blob.as_slice() != original {
                raw = ptr::null_mut();
                // SAFETY: `host_blob` stays alive across the synchronous call,
                // `host.device` is live and `raw` is a writable out pointer.
                hr = unsafe {
                    create(
                        host.device.as_ptr().cast::<c_void>(),
                        0,
                        host_blob.as_ptr().cast::<c_void>(),
                        host_blob.len(),
                        &IID_ID3D12_ROOT_SIGNATURE,
                        &mut raw,
                    )
                };
            }
        }
    }
    if hr < 0 || raw.is_null() {
        log_device_removed_reason(hr);
        return Err(format!("CreateRootSignature failed (0x{:08x})", hr as u32));
    }
    // SAFETY: CreateRootSignature returned one owning reference.
    let created =
        unsafe { ComPtr::<ID3D12RootSignature>::from_raw(raw.cast::<ID3D12RootSignature>()) }
            .ok_or_else(|| "null root signature".to_owned())?;
    {
        let ptr_value = created.as_ptr() as usize;
        // SAFETY: `created` is live; AddRef creates the cache's own reference.
        let vtbl =
            unsafe { *(created.as_ptr() as *const *const mh_d3d12_raw::vtables::IUnknownVtbl) };
        // SAFETY: `(*vtbl).add_ref` is the IUnknown::AddRef slot of the live created
        // root signature.
        let add_ref: unsafe extern "system" fn(*mut c_void) -> u32 =
            unsafe { std::mem::transmute((*vtbl).add_ref) };
        // SAFETY: `created` is a live COM object.
        unsafe { add_ref(created.as_ptr().cast::<c_void>()) };
        root_signature_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(digest, ptr_value);
    }
    // Host-planned root signatures bypass the title `CreateRootSignature` hook;
    // register them with `atole-mh` (including `space 999` aux variants) so
    // Mesh PSOs using them resolve `get_rs_info`/`ensure_rs_variants`.
    {
        // SAFETY: `created` is a live root signature on `host.device`, and the
        // serialized blob slice stays valid until `blob` drops after this block.
        let reg_blob = unsafe { std::slice::from_raw_parts(ptr, len) };
        let registered = unsafe {
            mh_bridge::register_host_root_signature(
                host.device.as_ptr().cast::<c_void>(),
                created.as_ptr().cast::<c_void>(),
                reg_blob,
            )
        };
        if !registered {
            logging::warn(format_args!(
                "stage=root_sig_host_register_failed blob_len={len}"
            ));
        }
    }
    let misses = ROOT_SIG_CACHE_MISSES.fetch_add(1, Ordering::Relaxed) + 1;
    if misses.is_multiple_of(4096) {
        logging::info(format_args!(
            "stage=root_sig_cache misses={misses} hits={} entries={}",
            ROOT_SIG_CACHE_HITS.load(Ordering::Relaxed),
            root_signature_cache()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .len()
        ));
    }
    Ok(created)
}

static ROOT_SIG_CACHE_HITS: AtomicU64 = AtomicU64::new(0);
static ROOT_SIG_CACHE_MISSES: AtomicU64 = AtomicU64::new(0);

fn root_signature_cache() -> &'static Mutex<std::collections::HashMap<[u8; 32], usize>> {
    static CACHE: OnceLock<Mutex<std::collections::HashMap<[u8; 32], usize>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}

// ---------------------------------------------------------------------------
// Native PSO root-signature binding map
// ---------------------------------------------------------------------------
//
// Translated shaders expect the synthesized host root signature, while the
// title binds its own root signature and addresses root parameters with the
// title root signature's parameter indices. Each native PSO records how the
// title's root descriptor parameters and root-constant dwords map onto the
// host root parameter indexes built for its stages.

/// Keeps a synthesized host root signature alive for as long as a native PSO
/// binding refers to it: D3D12 PSO objects do not own a reference to the root
/// signature, and the raw pointer is later bound on command lists through
/// [`rebind_root_after_pso`]/[`note_list_root_signature`].
struct HostRootSignatureKeepAlive {
    root: ComPtr<ID3D12RootSignature>,
}

impl std::fmt::Debug for HostRootSignatureKeepAlive {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "HostRootSignatureKeepAlive(0x{:x})",
            self.root.as_ptr() as usize
        )
    }
}

#[derive(Clone, Debug)]
pub(crate) struct PsoRootBinding {
    pub host_root: usize,
    _root_keepalive: Option<Arc<HostRootSignatureKeepAlive>>,
    pub is_compute: bool,
    pub has_user_data: bool,
    pub user_dwords_total: u32,
    pub root_bindings: HashMap<(u8, u8), u32>,
    pub user_constants: HashMap<(u8, u32), Vec<u32>>,
    pub table_user_dwords: HashMap<u8, Vec<u32>>,
    pub promoted_table_srvs: Vec<PromotedTableBinding>,
    pub promoted_table_uavs: Vec<PromotedTableBinding>,
    pub promoted_samplers: Vec<PromotedSamplerBinding>,
    /// Static table CBVs/SRVs promoted to native root descriptors
    /// (`b128..`/`t128..` in `ROOT_CBV_SPACE`); bound from the table entry
    /// when the title binds `table_slot`.
    pub promoted_cbvs: Vec<PromotedRootBinding>,
    pub promoted_srvs: Vec<PromotedRootBinding>,
    /// User-data dword holding `USER_PROMOTED_SRV_SHIFTS`, if the stage
    /// reads it.
    pub promoted_srv_shifts_dword: Option<u32>,
    pub table_list_counts: HashMap<u8, u32>,
    pub dynamic_table_lists: HashSet<u8>,
    /// Trace-only stage labels/hashes and host root-signature parameter
    /// summary (empty unless `ATOLE_TRACE_MESH_HOOKS` is set at creation).
    pub trace_stages: Vec<(String, &'static str, u32)>,
    pub trace_plan: Vec<String>,
    pub trace_stage_meta: Vec<String>,
}

fn describe_root_signature_plan(plan: &RootSignaturePlan) -> Vec<String> {
    let mut out = Vec::with_capacity(plan.params.len());
    for (index, param) in plan.params.iter().enumerate() {
        // SAFETY: every constructor sets the union arm that matches
        // `parameter_type` (root table/constants/descriptor helpers above).
        let text = unsafe {
            match param.parameter_type {
                D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE => {
                    let table = param.anonymous.descriptor_table;
                    let mut s = format!("[{index}] table ranges={}", table.num_descriptor_ranges);
                    if table.num_descriptor_ranges > 0 && !table.p_descriptor_ranges.is_null() {
                        let range = *table.p_descriptor_ranges;
                        s.push_str(&format!(
                            " r0(type={} n={} reg={} space={} flags=0x{:x} off={})",
                            range.range_type,
                            range.num_descriptors,
                            range.base_shader_register,
                            range.register_space,
                            range.flags,
                            range.offset_in_descriptors_from_table_start
                        ));
                    }
                    s
                }
                D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS => {
                    let constants = param.anonymous.constants;
                    format!(
                        "[{index}] consts reg={} space={} n={}",
                        constants.shader_register,
                        constants.register_space,
                        constants.num_32bit_values
                    )
                }
                other => {
                    let descriptor = param.anonymous.descriptor;
                    format!(
                        "[{index}] desc type={other} reg={} space={} flags=0x{:x}",
                        descriptor.shader_register, descriptor.register_space, descriptor.flags
                    )
                }
            }
        };
        out.push(text);
    }
    if !plan.samplers.is_empty() {
        out.push(format!("static_samplers={}", plan.samplers.len()));
    }
    if plan.flags != 0 {
        out.push(format!("flags=0x{:x}", plan.flags));
    }
    out
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PromotedRootBinding {
    pub host_param: u32,
    pub table_slot: u8,
    pub entry: u32,
    pub max_bytes: u32,
    /// Bit-field index in `USER_PROMOTED_SRV_SHIFTS` for promoted root SRVs.
    pub shift_index: u8,
}

fn promote_root_bindings(
    stages: &[(&HostShader, u32)],
    layout: &PsoLayout,
) -> (Vec<PromotedRootBinding>, Vec<PromotedRootBinding>) {
    let mut cbvs: Vec<PromotedRootBinding> = Vec::new();
    let mut srvs: Vec<PromotedRootBinding> = Vec::new();
    for (stage, _) in stages {
        for &(b_reg, table_slot, entry) in &stage.promoted_cbvs {
            let Some(&host_param) = layout.root_bindings.get(&(b_reg, 0)) else {
                continue;
            };
            let binding = PromotedRootBinding {
                host_param,
                table_slot,
                entry,
                max_bytes: 0,
                shift_index: b_reg.saturating_sub(PROMOTED_CBV_BASE),
            };
            if !cbvs.contains(&binding) {
                cbvs.push(binding);
            }
        }
        for &(t_reg, table_slot, entry, max_bytes) in &stage.promoted_srvs {
            let Some(&host_param) = layout.root_bindings.get(&(t_reg, 1)) else {
                continue;
            };
            let binding = PromotedRootBinding {
                host_param,
                table_slot,
                entry,
                max_bytes,
                shift_index: t_reg.saturating_sub(PROMOTED_SRV_BASE),
            };
            // The same promoted root SRV may be listed with different bounds;
            // keep the largest for diagnostics/binding.
            if let Some(existing) = srvs.iter_mut().find(|existing| {
                existing.host_param == binding.host_param
                    && existing.table_slot == binding.table_slot
                    && existing.entry == binding.entry
            }) {
                existing.max_bytes = existing.max_bytes.max(binding.max_bytes);
            } else {
                srvs.push(binding);
            }
        }
    }
    (cbvs, srvs)
}

fn build_pso_root_binding(
    stages: &[(&HostShader, u32)],
    host_root: usize,
    is_compute: bool,
    root_keepalive: Arc<HostRootSignatureKeepAlive>,
    trace_stages: Vec<(String, &'static str, u32)>,
) -> PsoRootBinding {
    // The layout comes from the same builder that serializes the host root
    // signature, so parameter indexes cannot drift from the plan.
    let traced = trace_mesh_hooks();
    let (layout, trace_plan) = match build_root_signature_plan(stages, is_compute, false) {
        Ok(plan) => {
            let trace_plan = if traced {
                describe_root_signature_plan(&plan)
            } else {
                Vec::new()
            };
            (plan.layout, trace_plan)
        }
        Err(_) => (PsoLayout::default(), Vec::new()),
    };
    let (promoted_cbvs, promoted_srvs) = promote_root_bindings(stages, &layout);
    let promoted_srv_shifts_dword = user_data_shift_dword(stages);
    let trace_stage_meta = if traced {
        stages
            .iter()
            .map(|(stage, visibility)| {
                let user_data: Vec<String> = stage
                    .user_data
                    .iter()
                    .map(|entry| {
                        format!(
                            "u{}:s{}:{:?}:d{}",
                            entry.index, entry.slot, entry.root, entry.dword
                        )
                    })
                    .collect();
                let promoted_cbvs: Vec<String> = stage
                    .promoted_cbvs
                    .iter()
                    .map(|&(b_reg, table_slot, entry)| {
                        format!("b{b_reg}/t{table_slot}/e{entry}")
                    })
                    .collect();
                let promoted_srvs: Vec<String> = stage
                    .promoted_srvs
                    .iter()
                    .map(|&(t_reg, table_slot, entry, max)| {
                        format!("t{t_reg}/t{table_slot}/e{entry}/max{max}")
                    })
                    .collect();
                format!(
                    "vis={visibility} user_data=[{}] promoted_cbvs=[{}] promoted_srvs=[{}] user_dwords={}",
                    user_data.join(","),
                    promoted_cbvs.join(","),
                    promoted_srvs.join(","),
                    stage.user_data_dwords(),
                )
            })
            .collect()
    } else {
        Vec::new()
    };
    PsoRootBinding {
        host_root,
        _root_keepalive: Some(root_keepalive),
        is_compute,
        has_user_data: layout.has_user_data,
        user_dwords_total: layout.user_dwords_total,
        root_bindings: layout.root_bindings,
        user_constants: layout.user_constants,
        table_user_dwords: layout.table_user_dwords,
        promoted_table_srvs: layout.promoted_table_srvs,
        promoted_table_uavs: layout.promoted_table_uavs,
        promoted_samplers: layout.promoted_samplers,
        promoted_cbvs,
        promoted_srvs,
        promoted_srv_shifts_dword,
        table_list_counts: layout.table_list_counts,
        dynamic_table_lists: layout.dynamic_table_lists,
        trace_stages: if traced { trace_stages } else { Vec::new() },
        trace_plan,
        trace_stage_meta,
    }
}

fn pso_root_bindings()
-> &'static Mutex<std::collections::HashMap<usize, Arc<PsoRootBinding>>> {
    static MAP: OnceLock<Mutex<std::collections::HashMap<usize, Arc<PsoRootBinding>>>> =
        OnceLock::new();
    MAP.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}

pub(crate) fn register_pso_root_binding(
    pso: *mut c_void,
    stages: &[(&HostShader, u32)],
    root: ComPtr<ID3D12RootSignature>,
    is_compute: bool,
    trace_stages: Vec<(String, &'static str, u32)>,
) {
    if pso.is_null() {
        return;
    }
    let host_root = root.as_ptr() as usize;
    if host_root == 0 {
        return;
    }
    let keepalive = Arc::new(HostRootSignatureKeepAlive { root });
    let binding = Arc::new(build_pso_root_binding(
        stages,
        host_root,
        is_compute,
        keepalive,
        trace_stages,
    ));
    pso_root_bindings()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(pso as usize, binding);
}

fn log_traced_pso_binding(pso: *mut c_void, binding: &PsoRootBinding, pc: *mut c_void) {
    let mut root_bindings: Vec<String> = binding
        .root_bindings
        .iter()
        .map(|(&(slot, kind), &param)| format!("{slot}/{kind}->{param}"))
        .collect();
    root_bindings.sort();
    let promoted_srvs: Vec<String> = binding
        .promoted_table_srvs
        .iter()
        .map(|entry| {
            format!(
                "hp={} slot={} n={} entries={:?}",
                entry.host_param, entry.table_slot, entry.count, entry.entries
            )
        })
        .collect();
    let promoted_uavs: Vec<String> = binding
        .promoted_table_uavs
        .iter()
        .map(|entry| {
            format!(
                "hp={} slot={} n={} entries={:?}",
                entry.host_param, entry.table_slot, entry.count, entry.entries
            )
        })
        .collect();
    let promoted_samplers: Vec<String> = binding
        .promoted_samplers
        .iter()
        .map(|entry| {
            format!(
                "hp={} slot={} first={} n={}",
                entry.host_param, entry.table_slot, entry.first_entry, entry.count
            )
        })
        .collect();
    let mut user_constants: Vec<String> = binding
        .user_constants
        .iter()
        .map(|(&(slot, dword), targets)| format!("{slot}:{dword}->{targets:?}"))
        .collect();
    user_constants.sort();
    let mut table_user: Vec<String> = binding
        .table_user_dwords
        .iter()
        .map(|(slot, dwords)| format!("{slot}->{dwords:?}"))
        .collect();
    table_user.sort();
    let mut table_hints: Vec<String> = binding
        .table_list_counts
        .iter()
        .map(|(slot, count)| format!("{slot}->{count}"))
        .collect();
    table_hints.sort();
    let mut dynamic_lists: Vec<u8> = binding.dynamic_table_lists.iter().copied().collect();
    dynamic_lists.sort_unstable();
    let stages: Vec<String> = binding
        .trace_stages
        .iter()
        .map(|(hash, label, visibility)| format!("{label}:{hash}:vis={visibility}"))
        .collect();
    logging::info(format_args!(
        "stage=native_pso_binding pso=0x{:x} pc=0x{:x} compute={} host_root=0x{:x} has_user_data={} stages=[{}] root_bindings=[{}] promoted_srvs=[{}] promoted_uavs=[{}] promoted_samplers=[{}] user_constants=[{}] table_user=[{}] table_list_counts=[{}] dynamic_lists={:?} stage_meta=[{}] plan=[{}]",
        pso as usize,
        pc as usize,
        binding.is_compute,
        binding.host_root,
        binding.has_user_data,
        stages.join(" "),
        root_bindings.join(" "),
        promoted_srvs.join(" | "),
        promoted_uavs.join(" | "),
        promoted_samplers.join(" | "),
        user_constants.join(" "),
        table_user.join(" "),
        table_hints.join(" "),
        dynamic_lists,
        binding.trace_stage_meta.join(" || "),
        binding.trace_plan.join(" | "),
    ));
}

#[derive(Default)]
struct ListRootContext {
    binding: Option<Arc<PsoRootBinding>>,
    title_graphics_rs: usize,
    title_compute_rs: usize,
    /// Host root signature pointer last bound by atole on this PC list
    /// (diagnostic for root-signature/table consistency checks).
    host_graphics_rs: usize,
    host_compute_rs: usize,
    /// Packed `USER_PROMOTED_SRV_SHIFTS` (2-bit bias fields) for the current
    /// promoted root SRVs of `binding`.
    srv_shift_bits: u32,
}

/// Records the host root signature pointer bound by atole on the PC list.
pub(crate) fn note_host_root_signature(pc: *mut c_void, graphics: bool, host_rs: usize) {
    let mut map = list_root_contexts()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let ctx = map.entry(pc as usize).or_default();
    if graphics {
        ctx.host_graphics_rs = host_rs;
    } else {
        ctx.host_compute_rs = host_rs;
    }
}

/// Safe zeroed host buffer VA substituted for root CBV/SRV/UAV binds whose
/// title VA cannot be translated to a host VA. Binding VA 0 to a PC root
/// descriptor makes shader reads fault on the GPU, so an unmapped title root
/// buffer reads zeros instead of hanging or removing the device.
pub(crate) fn fallback_root_va(va_kind: u32) -> Option<u64> {
    let host = host().ok()?;
    let handles = with_internal(host, handles_of)?;
    Some(if va_kind == 2 {
        handles.zero_uav_gpu
    } else {
        handles.zero_srv_gpu
    })
}

/// Returns `(title_rs, binding_host_root, host_rs_bound)` for diagnostics.
pub(crate) fn list_root_state(pc: *mut c_void, graphics: bool) -> (usize, usize, usize) {
    let map = list_root_contexts()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let Some(ctx) = map.get(&(pc as usize)) else {
        return (0, 0, 0);
    };
    let title_rs = if graphics {
        ctx.title_graphics_rs
    } else {
        ctx.title_compute_rs
    };
    let host_rs = if graphics {
        ctx.host_graphics_rs
    } else {
        ctx.host_compute_rs
    };
    let binding_host = ctx
        .binding
        .as_ref()
        .filter(|b| b.is_compute != graphics)
        .map_or(0, |b| b.host_root);
    (title_rs, binding_host, host_rs)
}

fn list_root_contexts() -> &'static Mutex<std::collections::HashMap<usize, ListRootContext>> {
    static MAP: OnceLock<Mutex<std::collections::HashMap<usize, ListRootContext>>> =
        OnceLock::new();
    MAP.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}

/// Records the native PSO currently set on the host command list.
pub(crate) fn note_list_pso(pc: *mut c_void, pso: *mut c_void) {
    let binding = pso_root_bindings()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&(pso as usize))
        .cloned();
    if trace_mesh_hooks() && !pso.is_null() {
        match binding.as_ref() {
            Some(binding) => log_traced_pso_binding(pso, binding, pc),
            None => logging::info(format_args!(
                "stage=native_pso_binding_missing pso=0x{:x} pc=0x{:x}",
                pso as usize, pc as usize
            )),
        }
    }
    let mut map = list_root_contexts()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let ctx = map.entry(pc as usize).or_default();
    let changed = match (ctx.binding.as_ref(), binding.as_ref()) {
        (Some(old), Some(new)) => old.host_root != new.host_root,
        (None, None) => false,
        _ => true,
    };
    if changed {
        ctx.srv_shift_bits = 0;
    }
    ctx.binding = binding;
}

/// Initializes the host user-data root constants of the active native binding
/// (all dwords zero) after its host root signature is bound, so no shader reads
/// uninitialized root constants before the title sets them.
pub(crate) fn init_host_user_data(pc: *mut c_void, graphics: bool) {
    let Some(binding) = collect_list_binding(pc, graphics) else {
        return;
    };
    if binding.has_user_data {
        let total = (binding.user_dwords_total as usize).min(64);
        if total > 0 {
            let zeros = [0u32; 64];
            // SAFETY: live command list, host user-data parameter 0, and a
            // local zero array of at most 64 dwords.
            unsafe {
                plan_set_root_32bit_constants(pc, graphics, true, 0, &zeros[..total], 0);
            }
        }
    }
    if let Some(ctx) = list_root_contexts()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_mut(&(pc as usize))
    {
        ctx.srv_shift_bits = 0;
    }
}

fn update_srv_shift_bits(pc: *mut c_void, graphics: bool, updates: &[(u8, u32)]) -> u32 {
    let mut map = list_root_contexts()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let Some(ctx) = map.get_mut(&(pc as usize)) else {
        return 0;
    };
    let Some(binding) = ctx.binding.as_ref() else {
        return 0;
    };
    if binding.is_compute == graphics {
        return 0;
    }
    ctx.srv_shift_bits = pack_srv_shift_bits(ctx.srv_shift_bits, updates);
    ctx.srv_shift_bits
}

fn pack_srv_shift_bits(bits: u32, updates: &[(u8, u32)]) -> u32 {
    let mut packed = bits;
    for &(index, bias_dwords) in updates {
        if index < 16 {
            let shift = 2 * u32::from(index);
            packed &= !(3u32 << shift);
            packed |= (bias_dwords & 3) << shift;
        }
    }
    packed
}

fn user_data_shift_dword(stages: &[(&HostShader, u32)]) -> Option<u32> {
    stages
        .iter()
        .flat_map(|(stage, _)| stage.user_data.iter())
        .find_map(|entry| {
            (entry.root == RootType::Other(USER_PROMOTED_SRV_SHIFTS)).then_some(entry.index)
        })
}

/// Forgets all cached native root-binding state for a command list (called on
/// `Reset` so a later recording never reuses the previous PSO's mapping).
/// Descriptor arenas are recycled only from `hook_frame_wait` after the GPU
/// idle wait; never from here while command lists may still be in flight.
pub(crate) fn forget_list_root_context(pc: *mut c_void) {
    if pc.is_null() {
        return;
    }
    list_root_contexts()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&(pc as usize));
}

/// After a PSO is set, returns `(graphics, host_root)` when the title has
/// already set a matching root signature on this command list.
pub(crate) fn rebind_root_after_pso(pc: *mut c_void) -> Option<(bool, usize)> {
    let map = list_root_contexts()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let ctx = map.get(&(pc as usize))?;
    let binding = ctx.binding.as_ref()?;
    let title_rs = if binding.is_compute {
        ctx.title_compute_rs
    } else {
        ctx.title_graphics_rs
    };
    (title_rs != 0).then_some((!binding.is_compute, binding.host_root))
}

/// Records the title root signature set on the command list and returns the
/// host root signature to bind instead, when a matching native PSO binding is
/// known.
pub(crate) fn note_list_root_signature(
    pc: *mut c_void,
    graphics: bool,
    title_rs: usize,
) -> Option<usize> {
    let mut map = list_root_contexts()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let ctx = map.entry(pc as usize).or_default();
    if graphics {
        ctx.title_graphics_rs = title_rs;
    } else {
        ctx.title_compute_rs = title_rs;
    }
    let binding = ctx.binding.as_ref()?;
    if binding.is_compute == graphics {
        return None;
    }
    Some(binding.host_root)
}

/// True when the command list currently uses a translated native PSO whose
/// host root signature layout differs from the title root signature.
pub(crate) fn has_native_binding(pc: *mut c_void, graphics: bool) -> bool {
    let map = list_root_contexts()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let Some(ctx) = map.get(&(pc as usize)) else {
        return false;
    };
    let Some(binding) = ctx.binding.as_ref() else {
        return false;
    };
    binding.is_compute != graphics
}

pub(crate) enum RootParamLookup {
    Host(u32),
    Unused,
    Unknown,
}

pub(crate) fn host_root_param(
    pc: *mut c_void,
    graphics: bool,
    kind: u8,
    title_param: u32,
) -> RootParamLookup {
    let map = list_root_contexts()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let Some(ctx) = map.get(&(pc as usize)) else {
        return RootParamLookup::Unknown;
    };
    let Some(binding) = ctx.binding.as_ref() else {
        return RootParamLookup::Unknown;
    };
    if binding.is_compute == graphics {
        return RootParamLookup::Unknown;
    }
    let Ok(slot) = u8::try_from(title_param) else {
        return RootParamLookup::Unused;
    };
    match binding.root_bindings.get(&(slot, kind)) {
        Some(&host_param) => RootParamLookup::Host(host_param),
        None => RootParamLookup::Unused,
    }
}

pub(crate) enum RootConstantLookup {
    Host(Vec<Vec<u32>>),
    Unused,
    Unknown,
}

pub(crate) fn host_root_constant_targets(
    pc: *mut c_void,
    graphics: bool,
    title_param: u32,
    offset: u32,
    count: u32,
) -> RootConstantLookup {
    let map = list_root_contexts()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let Some(ctx) = map.get(&(pc as usize)) else {
        return RootConstantLookup::Unknown;
    };
    let Some(binding) = ctx.binding.as_ref() else {
        return RootConstantLookup::Unknown;
    };
    if binding.is_compute == graphics || !binding.has_user_data {
        return RootConstantLookup::Unknown;
    }
    let Ok(slot) = u8::try_from(title_param) else {
        return RootConstantLookup::Unused;
    };
    let mut mapped = Vec::with_capacity(count as usize);
    let mut any = false;
    for i in 0..count {
        let dword = offset.saturating_add(i);
        let targets = binding
            .user_constants
            .get(&(slot, dword))
            .cloned()
            .unwrap_or_default();
        if !targets.is_empty() {
            any = true;
        }
        mapped.push(targets);
    }
    if any {
        RootConstantLookup::Host(mapped)
    } else {
        RootConstantLookup::Unused
    }
}

// ---------------------------------------------------------------------------
// Native descriptor-table virtualization, internal bindings and placed views
// ---------------------------------------------------------------------------

const PSEUDO_ROOT_SLOT_MIN: u8 = 248;
const TABLE_LIST_BUFFER_BYTES: usize = 8 * 1024 * 1024;
const TABLE_LIST_ALIGN: usize = 16;
const TABLE_LIST_DEFAULT_SLOTS: u32 = 64;
const TABLE_LIST_DYNAMIC_SLOTS: u32 = 256;
const TABLE_LIST_MAX_SLOTS: u32 = 1024;
const INTERNAL_VIEW_HEAP_SLOTS: u32 = 4096;
const INTERNAL_SAMPLER_HEAP_SLOTS: u32 = 1024;
const NULL_ARRAY_SLOTS: u32 = 256;
const NULL_UAV_BASE: u32 = NULL_ARRAY_SLOTS;
const TABLE_LIST_SLOT: u32 = NULL_UAV_BASE + NULL_ARRAY_SLOTS;
const DYNAMIC_VIEW_BASE: u32 = TABLE_LIST_SLOT + 4;
const DYNAMIC_SAMPLER_BASE: u32 = NULL_ARRAY_SLOTS;
/// Bounded cache for placed buffer views from title memory. Sized for a full
/// session on a 32 GiB UMA host: the title creates many small placed buffers
/// during the first-boot wizard and world transition and the previous 64 MiB
/// / 4096-entry cap rejected new views (`console_placed_view_shadow_capped`)
/// after the wizard closed.
const MAX_PLACED_SHADOW_BYTES: u64 = 512 * 1024 * 1024;
const MAX_PLACED_SHADOW_ENTRIES: usize = 131072;
const MAX_PLACED_BUFFER_VIEW_BYTES: u64 = 64 * 1024 * 1024;
/// Bounded cache for CPU-title-memory shadows read by GPU buffers. Kept
/// separate from `MAX_PLACED_SHADOW_*` so placed buffer views cannot exhaust
/// the title-memory shadow budget. Sized for the loading screen's ~500 MiB of
/// unique title buffers (observed 492 MiB / 10,375 entries before the wizard
/// finished) so the budget is not thrashed while the GPU has work in flight;
/// the per-entry cap also covers the 90 MiB video-plane/streaming buffer SRVs.
const MAX_TITLE_SHADOW_BYTES: u64 = 2048 * 1024 * 1024;
const MAX_TITLE_SHADOW_ENTRIES: usize = 131072;
const MAX_TITLE_SHADOW_ENTRY_BYTES: u64 = 128 * 1024 * 1024;
const MAX_TITLE_CBV_SHADOW_BYTES: u64 = 64 * 1024;
/// Root SRV shadow window size and per-bind refresh span. Root SRVs rotate
/// through a large title backing in small offsets; a short 1 MiB window lets
/// all binds inside one aligned block share a single upload buffer.
const MAX_TITLE_ROOT_SRV_SHADOW_BYTES: u64 = 1024 * 1024;
/// Largest pseudo root buffer the translator can address (`SLOT_MEMORY` has
/// `MEMORY_PAGES * 8` = 16 MiB; strides/shifts up to 8 MiB; fault/counter
/// buffers are smaller). Root SRVs/UAVs carry no hardware bounds, so the
/// internal backing buffers must cover the full addressable range.
const ZERO_BUFFER_BYTES: u64 = 16 * 1024 * 1024;

static NATIVE_TABLE_CALLS: AtomicU64 = AtomicU64::new(0);
static NATIVE_TABLE_DIRECT: AtomicU64 = AtomicU64::new(0);
static NATIVE_TABLE_COPY: AtomicU64 = AtomicU64::new(0);
static NATIVE_TABLE_NULL: AtomicU64 = AtomicU64::new(0);
static NATIVE_TABLE_UNMAPPED: AtomicU64 = AtomicU64::new(0);
static NATIVE_LIST_WRITES: AtomicU64 = AtomicU64::new(0);
static NATIVE_LIST_BYTES: AtomicU64 = AtomicU64::new(0);
static NATIVE_LIST_WRAPS: AtomicU64 = AtomicU64::new(0);
static NATIVE_LIST_OVERFLOW: AtomicU64 = AtomicU64::new(0);
static PLACED_VIEW_CALLS: AtomicU64 = AtomicU64::new(0);
static PLACED_SRV_CALLS: AtomicU64 = AtomicU64::new(0);
static PLACED_UAV_CALLS: AtomicU64 = AtomicU64::new(0);
static PLACED_SRV_BOUND: AtomicU64 = AtomicU64::new(0);
static PLACED_SRV_NULL: AtomicU64 = AtomicU64::new(0);
static PLACED_UAV_BOUND: AtomicU64 = AtomicU64::new(0);
static PLACED_UAV_NULL: AtomicU64 = AtomicU64::new(0);
static PLACED_BUFFER_CALLS: AtomicU64 = AtomicU64::new(0);
static PLACED_TEXTURE_CALLS: AtomicU64 = AtomicU64::new(0);
static PLACED_TEXTURE_REPLAYED: AtomicU64 = AtomicU64::new(0);
static SAMPLER_X_CALLS: AtomicU64 = AtomicU64::new(0);
static SAMPLER_X_BOUND: AtomicU64 = AtomicU64::new(0);
static SAMPLER_X_UNMAPPED: AtomicU64 = AtomicU64::new(0);

/// Pending placed-texture views are tiny CPU metadata entries; 4096 avoids
/// dropping views (null SRVs) while world resources register their title-VA
/// backings, without retaining any GPU memory.
const MAX_PENDING_PLACED_TEXTURE_VIEWS: usize = 4096;

/// Placed texture view whose title virtual-address backing was not registered
/// when the view was created. Replayed once a covering backing appears.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PendingPlacedTextureView {
    address: u64,
    unordered: bool,
    resource_words: [u32; 14],
    normalized: [u32; 16],
    handle: u64,
    dest_cpu: u64,
}

fn pending_placed_texture_views() -> &'static Mutex<Vec<PendingPlacedTextureView>> {
    static PENDING: OnceLock<Mutex<Vec<PendingPlacedTextureView>>> = OnceLock::new();
    PENDING.get_or_init(|| Mutex::new(Vec::new()))
}

fn placed_texture_replay_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

/// Pure bounded pending-view insertion: replaces an earlier pending view for
/// the same destination descriptor slot and refuses new entries at `cap`.
fn enqueue_pending_placed_texture_view(
    queue: &mut Vec<PendingPlacedTextureView>,
    pending: PendingPlacedTextureView,
    cap: usize,
) -> bool {
    if let Some(existing) = queue
        .iter_mut()
        .find(|entry| entry.dest_cpu == pending.dest_cpu)
    {
        *existing = pending;
        return true;
    }
    if queue.len() >= cap {
        return false;
    }
    queue.push(pending);
    true
}

/// Restores pending views that could not be replayed yet without overwriting
/// entries created while the replay ran, respecting the same `cap`.
fn restore_pending_placed_texture_views(
    queue: &mut Vec<PendingPlacedTextureView>,
    pending: Vec<PendingPlacedTextureView>,
    cap: usize,
) {
    for entry in pending {
        if queue.len() >= cap {
            break;
        }
        if queue
            .iter()
            .any(|existing| existing.dest_cpu == entry.dest_cpu)
        {
            continue;
        }
        queue.push(entry);
    }
}

/// A registered record matches a pending placed texture view only when the
/// resource base title address is identical and the resource is not a buffer.
/// Matching by range would let an unrelated buffer's allocation range overlap
/// later texture addresses and create a texture view on a buffer (invalid call).
fn placed_texture_backing_matches(address: u64, title_va: u64, dimension: u32) -> bool {
    address != 0
        && address == title_va
        && dimension != mh_d3d12_raw::types::D3D12_RESOURCE_DIMENSION_BUFFER
}

/// Bounded cache of host textures copied from title memory for placed texture
/// views whose title virtual address never passes through
/// `CreateResourceAtAddress`. Kept separate from the buffer/root shadow caches
/// and from `PlacedShadowCache`. Entries are retained for the process lifetime
/// (descriptors may reference a live resource) with no eviction.
///
/// UMA VRAM budget for runtime placed-texture shadows: the host DXGI `LOCAL`
/// budget is ~19.6 GiB on the 32 GiB UMA APU and usage stayed around 10 GiB
/// (of 2 GiB shadows) while the 2 GiB cap rejected all later world textures
/// (`console_placed_texture_shadow_capped`), leaving them as null SRVs. 5 GiB
/// uses the available VRAM budget while keeping the process under the UMA
/// watchdog ceiling (`memory_watchdog_configured limit_mb=36897`); entries and
/// the cached byte total stay bounded.
const MAX_PLACED_TEXTURE_SHADOW_BYTES: u64 = 5 * 1024 * 1024 * 1024;
const MAX_PLACED_TEXTURE_SHADOW_ENTRIES: usize = 32768;
const MAX_PLACED_TEXTURE_SHADOW_ENTRY_BYTES: u64 = 32 * 1024 * 1024;

static PLACED_TEXTURE_SHADOW_CREATED: AtomicU64 = AtomicU64::new(0);
static PLACED_TEXTURE_SHADOW_BYTES: AtomicU64 = AtomicU64::new(0);
static PLACED_TEXTURE_SHADOW_BUDGET_REJECTS: AtomicU64 = AtomicU64::new(0);
static PLACED_TEXTURE_SHADOW_REJECT_BYTES: AtomicU64 = AtomicU64::new(0);
static PLACED_TEXTURE_SHADOW_ENTRY_REJECTS: AtomicU64 = AtomicU64::new(0);
static PLACED_TEXTURE_SHADOW_UNREADABLE_REJECTS: AtomicU64 = AtomicU64::new(0);

/// Normalizes the two padding words of the console resource description so
/// identical textures share one cache entry.
fn placed_texture_desc_key(resource_words: &[u32; 14]) -> [u32; 14] {
    let mut key = *resource_words;
    key[1] = 0;
    key[13] = 0;
    key
}

enum PlacedTextureShadowReserve {
    Hit(usize),
    Reserved,
    Capped,
}

#[derive(Default)]
struct PlacedTextureShadowCache {
    map: HashMap<(u64, [u32; 14]), usize>,
    total_bytes: u64,
}

impl PlacedTextureShadowCache {
    fn lookup(&self, key: &(u64, [u32; 14])) -> Option<usize> {
        self.map.get(key).copied()
    }

    fn reserve(
        &mut self,
        key: (u64, [u32; 14]),
        bytes: u64,
    ) -> PlacedTextureShadowReserve {
        if let Some(&ptr) = self.map.get(&key) {
            return PlacedTextureShadowReserve::Hit(ptr);
        }
        if bytes == 0 || bytes > MAX_PLACED_TEXTURE_SHADOW_ENTRY_BYTES {
            return PlacedTextureShadowReserve::Capped;
        }
        if self.map.len() >= MAX_PLACED_TEXTURE_SHADOW_ENTRIES {
            PLACED_TEXTURE_SHADOW_ENTRY_REJECTS.fetch_add(1, Ordering::Relaxed);
            return PlacedTextureShadowReserve::Capped;
        }
        if self.total_bytes.saturating_add(bytes) > MAX_PLACED_TEXTURE_SHADOW_BYTES {
            PLACED_TEXTURE_SHADOW_BUDGET_REJECTS.fetch_add(1, Ordering::Relaxed);
            PLACED_TEXTURE_SHADOW_REJECT_BYTES.fetch_add(bytes, Ordering::Relaxed);
            return PlacedTextureShadowReserve::Capped;
        }
        self.total_bytes = self.total_bytes.saturating_add(bytes);
        PlacedTextureShadowReserve::Reserved
    }

    fn commit(&mut self, key: (u64, [u32; 14]), ptr: usize) {
        self.map.insert(key, ptr);
    }

    fn cancel(&mut self, bytes: u64) {
        self.total_bytes = self.total_bytes.saturating_sub(bytes);
    }
}

fn placed_texture_shadow_cache() -> &'static Mutex<PlacedTextureShadowCache> {
    static CACHE: OnceLock<Mutex<PlacedTextureShadowCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(PlacedTextureShadowCache::default()))
}

fn placed_texture_shadow_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn log_placed_texture_shadow_capped(kind: &str, bytes: u64, cap: u64) {
    static LOGGED: AtomicBool = AtomicBool::new(false);
    if !LOGGED.swap(true, Ordering::Relaxed) {
        logging::warn(format_args!(
            "stage=console_placed_texture_shadow_capped kind={kind} bytes={bytes} cap={cap}"
        ));
    }
}

fn cancel_placed_texture_shadow_reservation(bytes: u64) {
    placed_texture_shadow_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .cancel(bytes);
}

// Releases the unreferenced resource created for one shadow entry and undoes
// its reserved budget after a failure.
unsafe fn abandon_placed_texture_shadow(resource: *mut c_void, bytes: u64) {
    // SAFETY: caller owns the freshly created resource and no view references
    // it yet; releasing the initial COM reference is valid.
    release_com_resource(resource);
    cancel_placed_texture_shadow_reservation(bytes);
}

/// Creates (or reuses) a bounded host texture for a placed texture view whose
/// title virtual address has no registered `CreateResourceAtAddress` backing.
/// Copies the tiled plane from title memory, detiles every subresource to
/// 256-byte-pitch linear rows and writes them with `WriteToSubresource`.
///
/// # Safety
/// `host` must hold the live host device and original vtable; `address` must
/// be a title virtual address checked readable before any copy; `shape` must
/// have been parsed from the same `resource_words`.
unsafe fn ensure_placed_texture_shadow(
    host: &HostState,
    address: u64,
    resource_words: &[u32; 14],
    shape: &crate::hle::xg::PlacedTextureShape,
) -> Option<*mut c_void> {
    if address == 0 || shape.plane_bytes == 0 {
        return None;
    }
    let key = (address, placed_texture_desc_key(resource_words));
    if let Some(ptr) = placed_texture_shadow_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .lookup(&key)
    {
        return Some(ptr as *mut c_void);
    }
    let _serial = placed_texture_shadow_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(ptr) = placed_texture_shadow_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .lookup(&key)
    {
        return Some(ptr as *mut c_void);
    }
    let bytes = shape.plane_bytes;
    if bytes > MAX_PLACED_TEXTURE_SHADOW_ENTRY_BYTES {
        PLACED_TEXTURE_SHADOW_ENTRY_REJECTS.fetch_add(1, Ordering::Relaxed);
        log_placed_texture_shadow_capped(
            "entry",
            bytes,
            MAX_PLACED_TEXTURE_SHADOW_ENTRY_BYTES,
        );
        return None;
    }
    let Ok(len) = usize::try_from(bytes) else {
        PLACED_TEXTURE_SHADOW_ENTRY_REJECTS.fetch_add(1, Ordering::Relaxed);
        log_placed_texture_shadow_capped("entry", bytes, MAX_PLACED_TEXTURE_SHADOW_ENTRY_BYTES);
        return None;
    };
    if !readable_range(address, len) {
        PLACED_TEXTURE_SHADOW_UNREADABLE_REJECTS.fetch_add(1, Ordering::Relaxed);
        static LOGGED: AtomicBool = AtomicBool::new(false);
        if !LOGGED.swap(true, Ordering::Relaxed) {
            logging::warn(format_args!(
                "stage=console_placed_texture_shadow_unreadable address=0x{address:x} bytes={bytes}"
            ));
        }
        return None;
    }
    let reserved_bytes = match placed_texture_shadow_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .reserve(key, bytes)
    {
        PlacedTextureShadowReserve::Hit(ptr) => return Some(ptr as *mut c_void),
        PlacedTextureShadowReserve::Reserved => bytes,
        PlacedTextureShadowReserve::Capped => {
            log_placed_texture_shadow_capped(
                "budget",
                bytes,
                MAX_PLACED_TEXTURE_SHADOW_BYTES,
            );
            return None;
        }
    };
    let heap = custom_uma_heap_properties();
    // SAFETY: original_vtable[27] is the real CreateCommittedResource.
    let original: CreateCommittedResourceFn = unsafe {
        std::mem::transmute(host.original_vtable[SLOT_CREATE_COMMITTED_RESOURCE])
    };
    let mut resource: *mut c_void = ptr::null_mut();
    // SAFETY: live device, valid UMA heap and PC resource description, null
    // optimized clear value, writable out pointer.
    let hr = unsafe {
        original(
            host.device.as_ptr().cast::<c_void>(),
            &heap,
            0,
            &shape.pc_desc,
            mh_d3d12_raw::types::D3D12_RESOURCE_STATE_COMMON,
            ptr::null(),
            &mh_d3d12_raw::guids::IID_ID3D12_RESOURCE,
            &mut resource,
        )
    };
    if hr < 0 || resource.is_null() {
        cancel_placed_texture_shadow_reservation(reserved_bytes);
        if hr < 0 {
            log_device_removed_reason(hr);
        }
        static LOGGED: AtomicBool = AtomicBool::new(false);
        if !LOGGED.swap(true, Ordering::Relaxed) {
            logging::warn(format_args!(
                "stage=console_placed_texture_shadow_create_failed hr=0x{:08x} address=0x{address:x} bytes={bytes}",
                hr as u32
            ));
        }
        return None;
    }
    check_device_removed("placed_texture_shadow_create", || {
        format!(
            "address=0x{address:x} bytes={bytes} dim={} fmt={} w={} h={} mips={} slices={}",
            shape.pc_desc.dimension,
            shape.pc_desc.format,
            shape.pc_desc.width,
            shape.pc_desc.height,
            shape.mips,
            shape.slices
        )
    });
    let mut tiled = vec![0u8; len];
    // SAFETY: `readable_range(address, len)` validated the title range as
    // committed readable process memory above; `tiled` owns `len` bytes.
    unsafe { ptr::copy_nonoverlapping(address as *const u8, tiled.as_mut_ptr(), len) };
    // SAFETY: `resource` is the live COM resource just created above.
    let vtbl = unsafe { *(resource as *const *const usize) };
    if vtbl.is_null() {
        // SAFETY: freshly created unreferenced resource and reserved budget.
        unsafe { abandon_placed_texture_shadow(resource, reserved_bytes) };
        return None;
    }
    // SAFETY: slot 12 of ID3D12ResourceVtbl is WriteToSubresource.
    let write: unsafe extern "system" fn(
        *mut c_void,
        u32,
        *const c_void,
        *const c_void,
        u32,
        u32,
    ) -> HRESULT = unsafe { std::mem::transmute(*vtbl.add(12)) };
    let mut linear = Vec::new();
    let subresources = shape.mips.saturating_mul(shape.slices);
    for subresource in 0..subresources {
        let Ok((row_pitch, depth_pitch)) =
            crate::hle::xg::detile_placed_texture_subresource(shape, &tiled, subresource, &mut linear)
        else {
            // SAFETY: freshly created unreferenced resource and reserved budget.
            unsafe { abandon_placed_texture_shadow(resource, reserved_bytes) };
            return None;
        };
        // SAFETY: `resource` is the live CPU-visible custom-heap texture,
        // `linear` holds this subresource's rows at `row_pitch`/`depth_pitch`,
        // and `subresource` is within `mips * slices`.
        let hr = unsafe {
            write(
                resource,
                subresource,
                ptr::null(),
                linear.as_ptr().cast::<c_void>(),
                row_pitch,
                depth_pitch,
            )
        };
        if hr < 0 {
            log_device_removed_reason(hr);
            static LOGGED: AtomicBool = AtomicBool::new(false);
            if !LOGGED.swap(true, Ordering::Relaxed) {
                logging::warn(format_args!(
                    "stage=console_placed_texture_shadow_write_failed hr=0x{:08x} sub={subresource} subresources={subresources}",
                    hr as u32
                ));
            }
            // SAFETY: unreferenced resource not yet published in the cache.
            unsafe { abandon_placed_texture_shadow(resource, reserved_bytes) };
            return None;
        }
        check_device_removed("placed_texture_shadow_write", || {
            format!(
                "address=0x{address:x} sub={subresource} subresources={subresources} row_pitch={row_pitch} depth_pitch={depth_pitch} bytes={bytes}"
            )
        });
    }
    placed_texture_shadow_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .commit(key, resource as usize);
    PLACED_TEXTURE_SHADOW_CREATED.fetch_add(1, Ordering::Relaxed);
    PLACED_TEXTURE_SHADOW_BYTES.fetch_add(bytes, Ordering::Relaxed);
    if trace_mesh_hooks() {
        static LOGGED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        if LOGGED.fetch_add(1, Ordering::Relaxed) < 16 {
            logging::info(format_args!(
                "stage=console_placed_texture_shadow_created address=0x{address:x} dim={} fmt={} bytes={} mips={} slices={} subresources={}",
                shape.pc_desc.dimension,
                shape.pc_desc.format,
                shape.plane_bytes,
                shape.mips,
                shape.slices,
                subresources
            ));
        }
    }
    Some(resource)
}

/// Internal descriptor heap view of a shader-visible PC descriptor heap.
#[allow(dead_code)] // COM/GPU handles retained for process lifetime.
struct InternalResources {
    view_heap: *mut c_void,
    view_cpu: u64,
    view_gpu: u64,
    view_stride: u64,
    sampler_heap: *mut c_void,
    sampler_cpu: u64,
    sampler_gpu: u64,
    sampler_stride: u64,
    table_buffer: *mut c_void,
    table_ptr: *mut u32,
    table_capacity_bytes: usize,
    zero_srv_buffer: *mut c_void,
    zero_srv_gpu: u64,
    zero_uav_buffer: *mut c_void,
    zero_uav_gpu: u64,
}

// SAFETY: the raw COM pointers are used only through the synchronized device
// interface; mutation is serialized by the internal-state mutex.
unsafe impl Send for InternalResources {}
// SAFETY: shared immutable access only reads copied handle/VA fields.
unsafe impl Sync for InternalResources {}

#[derive(Clone, Copy)]
struct InternalHandles {
    view_cpu: u64,
    view_gpu: u64,
    view_stride: u64,
    sampler_cpu: u64,
    sampler_gpu: u64,
    sampler_stride: u64,
    table_gpu: u64,
    table_ptr: *mut u32,
    table_capacity_bytes: usize,
    zero_srv_gpu: u64,
    zero_uav_gpu: u64,
}

struct InternalState {
    attempted: bool,
    resources: Option<InternalResources>,
}

fn internal_state() -> &'static Mutex<InternalState> {
    static STATE: OnceLock<Mutex<InternalState>> = OnceLock::new();
    STATE.get_or_init(|| {
        Mutex::new(InternalState {
            attempted: false,
            resources: None,
        })
    })
}

fn handles_of(resources: &InternalResources) -> InternalHandles {
    InternalHandles {
        view_cpu: resources.view_cpu,
        view_gpu: resources.view_gpu,
        view_stride: resources.view_stride,
        sampler_cpu: resources.sampler_cpu,
        sampler_gpu: resources.sampler_gpu,
        sampler_stride: resources.sampler_stride,
        table_gpu: resources.view_gpu + u64::from(TABLE_LIST_SLOT) * resources.view_stride,
        table_ptr: resources.table_ptr,
        table_capacity_bytes: resources.table_capacity_bytes,
        zero_srv_gpu: resources.zero_srv_gpu,
        zero_uav_gpu: resources.zero_uav_gpu,
    }
}

fn with_internal<T>(host: &HostState, f: impl FnOnce(&InternalResources) -> T) -> Option<T> {
    let mut guard = internal_state().lock().unwrap_or_else(|e| e.into_inner());
    if !guard.attempted {
        guard.attempted = true;
        // SAFETY: initializes the internal descriptor heaps/buffers once on the
        // live host device with fully owned COM resources.
        guard.resources = unsafe { create_internal_resources(host) };
    }
    guard.resources.as_ref().map(f)
}

// SAFETY: `resource` is null or a live ID3D12Resource created by this module;
// vtable and slot are read after null checks and Map writes via a local out pointer.
unsafe fn map_upload_write(resource: *mut c_void) -> Option<*mut u8> {
    if resource.is_null() {
        return None;
    }
    // SAFETY: `resource` is a live ID3D12Resource.
    let vtbl = unsafe { *(resource as *const *const usize) };
    if vtbl.is_null() {
        return None;
    }
    // SAFETY: slot 8 of ID3D12ResourceVtbl is Map(Subresource, pReadRange,
    // ppData) returning HRESULT.
    let map_fn: unsafe extern "system" fn(
        *mut c_void,
        u32,
        *const c_void,
        *mut *mut c_void,
    ) -> HRESULT = unsafe { std::mem::transmute(*vtbl.add(8)) };
    let mut data: *mut c_void = ptr::null_mut();
    // SAFETY: mapped upload resource with a writable out pointer.
    let hr = unsafe { map_fn(resource, 0, ptr::null(), &mut data) };
    (hr >= 0 && !data.is_null()).then_some(data.cast::<u8>())
}

// SAFETY: `resource` is null or the live upload resource mapped by
// `map_upload_write`; the vtable is null-checked before Unmap on subresource 0.
unsafe fn unmap_upload(resource: *mut c_void) {
    if resource.is_null() {
        return;
    }
    // SAFETY: `resource` is a live ID3D12Resource.
    let vtbl = unsafe { *(resource as *const *const usize) };
    if vtbl.is_null() {
        return;
    }
    // SAFETY: slot 9 of ID3D12ResourceVtbl is Unmap(Subresource, pWrittenRange).
    let unmap_fn: unsafe extern "system" fn(*mut c_void, u32, *const c_void) =
        unsafe { std::mem::transmute(*vtbl.add(9)) };
    // SAFETY: unmaps the same subresource mapped by `map_upload_write`.
    unsafe { unmap_fn(resource, 0, ptr::null()) };
}

// SAFETY: `host` holds the live host device and its saved original vtable;
// the heap descriptor and out pointer are local and the result is an owned COM
// reference.
unsafe fn create_internal_descriptor_heap(
    host: &HostState,
    typ: u32,
    count: u32,
) -> Option<(*mut c_void, u64, u64)> {
    let desc = mh_d3d12_raw::types::D3D12DescriptorHeapDesc {
        typ,
        num_descriptors: count,
        flags: mh_d3d12_raw::types::D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
        node_mask: 0,
    };
    // SAFETY: original_vtable[14] is the real device CreateDescriptorHeap.
    let original: unsafe extern "system" fn(
        *mut c_void,
        *const mh_d3d12_raw::types::D3D12DescriptorHeapDesc,
        *const GUID,
        *mut *mut c_void,
    ) -> HRESULT =
        unsafe { std::mem::transmute(host.original_vtable[SLOT_CREATE_DESCRIPTOR_HEAP]) };
    let mut heap: *mut c_void = ptr::null_mut();
    // SAFETY: live device, readable desc, writable out pointer.
    let hr = unsafe {
        original(
            host.device.as_ptr().cast::<c_void>(),
            &desc,
            &IID_ID3D12_DESCRIPTOR_HEAP,
            &mut heap,
        )
    };
    if hr < 0 || heap.is_null() {
        logging::warn(format_args!(
            "stage=internal_heap_create_failed typ={typ} count={count} hr=0x{:08x}",
            hr as u32
        ));
        return None;
    }
    // SAFETY: `heap` is a live ID3D12DescriptorHeap COM object.
    let vtbl = unsafe { *(heap as *const *const usize) };
    if vtbl.is_null() {
        release_com_resource(heap);
        return None;
    }
    // SAFETY: heap slots 9/10 return CPU/GPU start handles through the MSVC
    // hidden out-pointer ABI.
    let get_cpu: unsafe extern "system" fn(
        *mut c_void,
        *mut D3D12CpuDescriptorHandle,
    ) -> *mut D3D12CpuDescriptorHandle = unsafe { std::mem::transmute(*vtbl.add(9)) };
    // SAFETY: as above for the GPU descriptor handle.
    let get_gpu: unsafe extern "system" fn(
        *mut c_void,
        *mut D3D12GpuDescriptorHandle,
    ) -> *mut D3D12GpuDescriptorHandle = unsafe { std::mem::transmute(*vtbl.add(10)) };
    let mut cpu = D3D12CpuDescriptorHandle { ptr: 0 };
    let mut gpu = D3D12GpuDescriptorHandle { ptr: 0 };
    // SAFETY: writable out cells and a live heap.
    unsafe {
        get_cpu(heap, &mut cpu);
        get_gpu(heap, &mut gpu);
    }
    if cpu.ptr == 0 || gpu.ptr == 0 {
        logging::warn(format_args!("stage=internal_heap_handles_failed typ={typ}"));
        release_com_resource(heap);
        return None;
    }
    Some((heap, cpu.ptr as u64, gpu.ptr))
}

// SAFETY: `host` holds the live host device and saved original vtable; heap and
// buffer descriptors are local readable values and the out pointer is local.
unsafe fn create_internal_buffer(
    host: &HostState,
    size: u64,
    upload: bool,
    uav: bool,
    initial_state: u32,
) -> Option<*mut c_void> {
    let heap = if upload {
        upload_heap_properties()
    } else {
        default_heap_properties()
    };
    let desc = mh_d3d12_raw::types::D3D12ResourceDesc {
        dimension: mh_d3d12_raw::types::D3D12_RESOURCE_DIMENSION_BUFFER,
        alignment: 0,
        width: size,
        height: 1,
        depth_or_array_size: 1,
        mip_levels: 1,
        format: 0,
        sample_desc: mh_d3d12_raw::types::DxgiSampleDesc {
            count: 1,
            quality: 0,
        },
        layout: mh_d3d12_raw::types::D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        flags: if uav { 0x4 } else { 0 },
    };
    // SAFETY: original_vtable[27] is the real CreateCommittedResource.
    let original: unsafe extern "system" fn(
        *mut c_void,
        *const mh_d3d12_raw::types::D3D12HeapProperties,
        u32,
        *const mh_d3d12_raw::types::D3D12ResourceDesc,
        u32,
        *const c_void,
        *const GUID,
        *mut *mut c_void,
    ) -> HRESULT =
        unsafe { std::mem::transmute(host.original_vtable[SLOT_CREATE_COMMITTED_RESOURCE]) };
    let mut resource: *mut c_void = ptr::null_mut();
    // SAFETY: live device, valid heap/buffer descriptions, writable out.
    let hr = unsafe {
        original(
            host.device.as_ptr().cast::<c_void>(),
            &heap,
            0,
            &desc,
            initial_state,
            ptr::null(),
            &mh_d3d12_raw::guids::IID_ID3D12_RESOURCE,
            &mut resource,
        )
    };
    check_device_removed("internal_buffer_create", || {
        format!("upload={upload} uav={uav} size={size} hr=0x{:08x}", hr as u32)
    });
    if hr < 0 || resource.is_null() {
        logging::warn(format_args!(
            "stage=internal_buffer_create_failed upload={upload} uav={uav} size={size} hr=0x{:08x}",
            hr as u32
        ));
        return None;
    }
    Some(resource)
}

/// Minimal host sampler description (`D3D12_SAMPLER_DESC`, 52 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
struct SamplerDesc {
    filter: u32,
    address_u: u32,
    address_v: u32,
    address_w: u32,
    mip_lod_bias: f32,
    max_anisotropy: u32,
    comparison_func: u32,
    border_color: [f32; 4],
    min_lod: f32,
    max_lod: f32,
}

const _: () = assert!(size_of::<SamplerDesc>() == 52);

/// Owns one raw COM reference until it is committed into `InternalResources`.
struct InternalComGuard(*mut c_void);

impl InternalComGuard {
    fn new(ptr: *mut c_void) -> Self {
        Self(ptr)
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

impl Drop for InternalComGuard {
    fn drop(&mut self) {
        release_com_resource(self.0);
    }
}

// SAFETY: `host` holds the live host device and saved original vtable; helpers
// create owned heaps, buffers and views whose raw handles live for the host
// lifetime.
unsafe fn create_internal_resources(host: &HostState) -> Option<InternalResources> {
    let device = host.device.as_ptr().cast::<c_void>();
    // The descriptor increment is runtime/heap-dependent (32/16 normally, but
    // larger under the D3D12 debug layer) so every slot offset must use it.
    let view_stride = descriptor_increment(host, device, 0);
    let sampler_stride = descriptor_increment(host, device, 1);
    // SAFETY: creates an owned shader-visible descriptor heap on the live
    // host device.
    let (view_heap, view_cpu, view_gpu) =
        unsafe { create_internal_descriptor_heap(host, 0, INTERNAL_VIEW_HEAP_SLOTS) }?;
    let view_heap = InternalComGuard::new(view_heap);
    // SAFETY: same for the sampler heap.
    let (sampler_heap, sampler_cpu, sampler_gpu) =
        unsafe { create_internal_descriptor_heap(host, 1, INTERNAL_SAMPLER_HEAP_SLOTS) }?;
    let sampler_heap = InternalComGuard::new(sampler_heap);

    // SAFETY: original_vtable[18]/[19]/[22] are the real PC view/sampler
    // creation methods returning void and accepting raw CPU descriptor
    // handles by value.
    let create_srv: unsafe extern "system" fn(*mut c_void, *mut c_void, *const c_void, u64) =
        unsafe { std::mem::transmute(host.original_vtable[SLOT_CREATE_SHADER_RESOURCE_VIEW]) };
    // SAFETY: as above for CreateUnorderedAccessView.
    let create_uav: unsafe extern "system" fn(
        *mut c_void,
        *mut c_void,
        *mut c_void,
        *const c_void,
        u64,
    ) = unsafe { std::mem::transmute(host.original_vtable[SLOT_CREATE_UNORDERED_ACCESS_VIEW]) };
    // SAFETY: as above for CreateSampler.
    let create_sampler: unsafe extern "system" fn(*mut c_void, *const c_void, u64) =
        unsafe { std::mem::transmute(host.original_vtable[SLOT_CREATE_SAMPLER]) };

    for i in 0..NULL_ARRAY_SLOTS {
        // SAFETY: null resource with a valid raw-buffer desc writes a legal
        // null SRV into our own shader-visible view heap slot (NULL desc with
        // NULL resource triggers D3D12 device removal).
        unsafe {
            create_srv(
                device,
                ptr::null_mut(),
                (&raw const NULL_SRV_DESC).cast::<c_void>(),
                view_cpu + u64::from(i) * view_stride,
            );
        }
    }
    for i in 0..NULL_ARRAY_SLOTS {
        // SAFETY: writes a legal null UAV into our own view heap slot.
        unsafe {
            create_uav(
                device,
                ptr::null_mut(),
                ptr::null_mut(),
                (&raw const NULL_UAV_DESC).cast::<c_void>(),
                view_cpu + u64::from(NULL_UAV_BASE + i) * view_stride,
            );
        }
    }
    let null_sampler = SamplerDesc {
        filter: 0, // MIN_MAG_MIP_POINT
        address_u: 3,
        address_v: 3,
        address_w: 3,
        mip_lod_bias: 0.0,
        max_anisotropy: 1,
        comparison_func: 1,
        border_color: [0.0; 4],
        min_lod: 0.0,
        max_lod: 0.0,
    };
    for i in 0..NULL_ARRAY_SLOTS {
        // SAFETY: valid sampler description into our own sampler heap slot.
        unsafe {
            create_sampler(
                device,
                (&null_sampler as *const SamplerDesc).cast::<c_void>(),
                sampler_cpu + u64::from(i) * sampler_stride,
            );
        }
    }

    // Table-list upload buffer (persistently mapped for the process lifetime).
    // SAFETY: owns a committed upload buffer on the live host device.
    let table_buffer = unsafe {
        create_internal_buffer(
            host,
            TABLE_LIST_BUFFER_BYTES as u64,
            true,
            false,
            mh_d3d12_raw::types::D3D12_RESOURCE_STATE_GENERIC_READ,
        )
    }?;
    let table_buffer = InternalComGuard::new(table_buffer);
    // SAFETY: maps the live upload buffer for persistent writes.
    let table_ptr = unsafe { map_upload_write(table_buffer.as_ptr()) }.map(|p| p.cast::<u32>())?;
    if !table_ptr.is_null() {
        // SAFETY: mapped table buffer spans TABLE_LIST_BUFFER_BYTES bytes.
        unsafe {
            ptr::write_bytes(table_ptr.cast::<u8>(), 0, TABLE_LIST_BUFFER_BYTES);
        }
    }
    let capacity_dwords = TABLE_LIST_BUFFER_BYTES / 4;
    if capacity_dwords > u32::MAX as usize {
        return None;
    }
    let table_desc_words = AlignedViewDescWords(raw_buffer_srv_desc(39, capacity_dwords as u32));
    // SAFETY: writes the raw buffer SRV for the table-list arena into our own
    // shader-visible view heap slot; `table_desc_words` is 8-byte aligned.
    unsafe {
        create_srv(
            device,
            table_buffer.as_ptr(),
            table_desc_words.0.as_ptr().cast::<c_void>(),
            view_cpu + u64::from(TABLE_LIST_SLOT) * view_stride,
        );
    }

    // SAFETY: owns a committed upload buffer on the live host device.
    let zero_srv_buffer = unsafe {
        create_internal_buffer(
            host,
            ZERO_BUFFER_BYTES,
            true,
            false,
            mh_d3d12_raw::types::D3D12_RESOURCE_STATE_GENERIC_READ,
        )
    }?;
    let zero_srv_buffer = InternalComGuard::new(zero_srv_buffer);
    // SAFETY: maps the upload buffer to zero its contents.
    if let Some(ptr) = unsafe { map_upload_write(zero_srv_buffer.as_ptr()) } {
        // SAFETY: mapped upload buffer covers ZERO_BUFFER_BYTES bytes.
        unsafe {
            ptr::write_bytes(ptr, 0, ZERO_BUFFER_BYTES as usize);
            unmap_upload(zero_srv_buffer.as_ptr());
        }
    }
    // SAFETY: reads the GPU virtual address of a live host resource.
    let zero_srv_gpu = unsafe { resource_gpu_va(zero_srv_buffer.as_ptr()) };
    // SAFETY: owns a committed DEFAULT UAV buffer on the live host device.
    let zero_uav_buffer = unsafe {
        create_internal_buffer(
            host,
            ZERO_BUFFER_BYTES,
            false,
            true,
            mh_d3d12_raw::types::D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
        )
    }?;
    let zero_uav_buffer = InternalComGuard::new(zero_uav_buffer);
    // SAFETY: reads the GPU virtual address of a live host resource.
    let zero_uav_gpu = unsafe { resource_gpu_va(zero_uav_buffer.as_ptr()) };
    if zero_srv_gpu == 0 || zero_uav_gpu == 0 {
        return None;
    }
    logging::info(format_args!(
        "stage=native_internal_resources_ready view_slots={INTERNAL_VIEW_HEAP_SLOTS} sampler_slots={INTERNAL_SAMPLER_HEAP_SLOTS} view_stride={view_stride} sampler_stride={sampler_stride} table_list_bytes={TABLE_LIST_BUFFER_BYTES} zero_buffer_bytes={ZERO_BUFFER_BYTES}",
    ));
    Some(InternalResources {
        view_heap: view_heap.into_raw(),
        view_cpu,
        view_gpu,
        view_stride,
        sampler_heap: sampler_heap.into_raw(),
        sampler_cpu,
        sampler_gpu,
        sampler_stride,
        table_buffer: table_buffer.into_raw(),
        table_ptr,
        table_capacity_bytes: TABLE_LIST_BUFFER_BYTES,
        zero_srv_buffer: zero_srv_buffer.into_raw(),
        zero_srv_gpu,
        zero_uav_buffer: zero_uav_buffer.into_raw(),
        zero_uav_gpu,
    })
}

struct TableArenaState {
    cursor: usize,
    wraps: u64,
    overflows: u64,
    bytes_written: u64,
    lists: HashMap<(Option<u32>, u32), (usize, u32)>,
}

fn table_arena() -> &'static Mutex<TableArenaState> {
    static ARENA: OnceLock<Mutex<TableArenaState>> = OnceLock::new();
    ARENA.get_or_init(|| {
        Mutex::new(TableArenaState {
            cursor: 0,
            wraps: 0,
            overflows: 0,
            bytes_written: 0,
            lists: HashMap::new(),
        })
    })
}

struct DynamicRingState {
    view_next: u32,
    sampler_next: u32,
    wraps: u64,
}

fn dynamic_rings() -> &'static Mutex<DynamicRingState> {
    static RINGS: OnceLock<Mutex<DynamicRingState>> = OnceLock::new();
    RINGS.get_or_init(|| {
        Mutex::new(DynamicRingState {
            view_next: DYNAMIC_VIEW_BASE,
            sampler_next: DYNAMIC_SAMPLER_BASE,
            wraps: 0,
        })
    })
}

/// Resets per-frame allocations after the GPU queues are idle.
pub(crate) fn reset_native_allocation_arenas() {
    {
        let mut arena = table_arena().lock().unwrap_or_else(|e| e.into_inner());
        arena.cursor = 0;
        arena.lists.clear();
    }
    {
        let mut rings = dynamic_rings().lock().unwrap_or_else(|e| e.into_inner());
        rings.view_next = DYNAMIC_VIEW_BASE;
        rings.sampler_next = DYNAMIC_SAMPLER_BASE;
    }
}

fn table_list_words(base_slot: u32, count: u32) -> Vec<u32> {
    (0..count).map(|i| base_slot.saturating_add(i)).collect()
}

fn table_list_user_value(byte_offset: usize) -> u32 {
    // The shader computes `((user + entry * 32) >> 5) << 2`, so an offset `L`
    // is stored as `L * 8`.
    (byte_offset as u64).saturating_mul(8) as u32
}

// SAFETY: `handles.table_ptr` is the live mapped internal table-list buffer;
// its capacity is validated for `offset + words.len() * 4` before copying.
unsafe fn write_table_list(
    handles: &InternalHandles,
    words: &[u32],
    key: (Option<u32>, u32),
) -> Option<(usize, u32)> {
    if words.is_empty() || handles.table_ptr.is_null() || handles.table_capacity_bytes == 0 {
        return None;
    }
    let need = words.len().checked_mul(4)?;
    if need > handles.table_capacity_bytes {
        return None;
    }
    let mut arena = table_arena().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(&entry) = arena.lists.get(&key) {
        return Some(entry);
    }
    let mut offset = (arena.cursor + (TABLE_LIST_ALIGN - 1)) & !(TABLE_LIST_ALIGN - 1);
    if offset.checked_add(need)? > handles.table_capacity_bytes {
        arena.wraps = arena.wraps.wrapping_add(1);
        arena.lists.clear();
        NATIVE_LIST_WRAPS.fetch_add(1, Ordering::Relaxed);
        static WRAP_LOGGED: AtomicBool = AtomicBool::new(false);
        if !WRAP_LOGGED.swap(true, Ordering::Relaxed) {
            logging::warn(format_args!(
                "stage=native_table_list_wrap capacity_bytes={} cursor={} next={}",
                handles.table_capacity_bytes, arena.cursor, need
            ));
        }
        offset = 0;
    }
    if offset + need > handles.table_capacity_bytes {
        arena.overflows = arena.overflows.wrapping_add(1);
        NATIVE_LIST_OVERFLOW.fetch_add(1, Ordering::Relaxed);
        return None;
    }
    // SAFETY: mapped table-list buffer has capacity for `offset + len` bytes.
    unsafe {
        ptr::copy_nonoverlapping(
            words.as_ptr(),
            handles.table_ptr.cast::<u8>().add(offset).cast::<u32>(),
            words.len(),
        );
    }
    arena.cursor = offset + need;
    arena.bytes_written = arena.bytes_written.saturating_add(need as u64);
    let value = table_list_user_value(offset);
    arena.lists.insert(key, (offset, value));
    Some((offset, value))
}

// SAFETY: callers pass live `InternalHandles` bases; the body only computes
// ring-buffer offsets within validated slot counts without dereferencing memory.
unsafe fn alloc_dynamic_slots(
    handles: &InternalHandles,
    kind: TableDescKind,
    count: u32,
) -> Option<(
    u64, /* cpu base */
    u64, /* gpu base */
    u64, /* step */
)> {
    if count == 0 {
        return None;
    }
    let mut rings = dynamic_rings().lock().unwrap_or_else(|e| e.into_inner());
    match kind {
        TableDescKind::Sampler => {
            let limit = INTERNAL_SAMPLER_HEAP_SLOTS;
            if count > limit - DYNAMIC_SAMPLER_BASE {
                return None;
            }
            let mut next = rings.sampler_next;
            if next.checked_add(count)? > limit {
                rings.sampler_next = DYNAMIC_SAMPLER_BASE;
                rings.wraps = rings.wraps.wrapping_add(1);
                next = DYNAMIC_SAMPLER_BASE;
            }
            rings.sampler_next = next + count;
            Some((
                handles.sampler_cpu + u64::from(next) * handles.sampler_stride,
                handles.sampler_gpu + u64::from(next) * handles.sampler_stride,
                handles.sampler_stride,
            ))
        }
        TableDescKind::Srv | TableDescKind::Uav => {
            let limit = INTERNAL_VIEW_HEAP_SLOTS;
            if count > limit - DYNAMIC_VIEW_BASE {
                return None;
            }
            let mut next = rings.view_next;
            if next.checked_add(count)? > limit {
                rings.view_next = DYNAMIC_VIEW_BASE;
                rings.wraps = rings.wraps.wrapping_add(1);
                next = DYNAMIC_VIEW_BASE;
            }
            rings.view_next = next + count;
            Some((
                handles.view_cpu + u64::from(next) * handles.view_stride,
                handles.view_gpu + u64::from(next) * handles.view_stride,
                handles.view_stride,
            ))
        }
    }
}

// SAFETY: callers pass live host device and descriptor handles into internal
// shader-visible heaps; the saved vtable slot matches the PC ABI.
unsafe fn copy_descriptors_simple(
    host: &HostState,
    kind: TableDescKind,
    dest_cpu: u64,
    src_cpu: u64,
) {
    // SAFETY: original_vtable[24] is the real CopyDescriptorsSimple taking
    // (num, dest, src, heap_type).
    let original: unsafe extern "system" fn(*mut c_void, u32, u64, u64, u32) =
        unsafe { std::mem::transmute(host.original_vtable[SLOT_COPY_DESCRIPTORS_SIMPLE]) };
    let heap_type = match kind {
        TableDescKind::Sampler => 1,
        TableDescKind::Srv | TableDescKind::Uav => 0,
    };
    // SAFETY: both descriptor handles point into live shader-visible/internal
    // heaps and the type matches the heap type.
    unsafe {
        original(
            host.device.as_ptr().cast::<c_void>(),
            1,
            dest_cpu,
            src_cpu,
            heap_type,
        );
    }
}

// SAFETY: `pc` is null or a live COM command list whose first word is its
// vtable; null checks precede reading a slot within the interface vtable.
unsafe fn pc_cl_slot(pc: *mut c_void, slot: usize) -> Option<*const ()> {
    if pc.is_null() {
        return None;
    }
    // SAFETY: `pc` is a live ID3D12GraphicsCommandList COM object.
    let vtbl = unsafe { *(pc as *const *const usize) };
    if vtbl.is_null() {
        return None;
    }
    // SAFETY: slot within the ID3D12GraphicsCommandList vtable.
    let entry = unsafe { *vtbl.add(slot) };
    (entry != 0).then_some(entry as *const ())
}

// SAFETY: `pc` is a live ID3D12GraphicsCommandList; pc_cl_slot resolves the
// root-table vtable entry and the call uses its documented ABI. The binding is
// always mirrored into `atole-mh` tracking in host-plan parameter space; the
// host PC list is only updated when `bind_host` is true.
pub(crate) unsafe fn plan_set_root_descriptor_table(
    pc: *mut c_void,
    graphics: bool,
    bind_host: bool,
    param: u32,
    gpu_handle: u64,
) {
    atole_mh::track::on_cmd_root_table(pc as usize, graphics, param, gpu_handle);
    if !bind_host {
        return;
    }
    let slot = if graphics { 32 } else { 31 };
    // SAFETY: command-list vtable slot 32/31 is SetGraphics/ComputeRoot-
    // DescriptorTable.
    let Some(entry) = (unsafe { pc_cl_slot(pc, slot) }) else {
        return;
    };
    // SAFETY: the vtable entry has the SetRootDescriptorTable ABI.
    let f: unsafe extern "system" fn(*mut c_void, u32, D3D12GpuDescriptorHandle) =
        unsafe { std::mem::transmute(entry) };
    // SAFETY: live command list, valid parameter and GPU descriptor handle.
    unsafe {
        f(pc, param, D3D12GpuDescriptorHandle { ptr: gpu_handle });
    }
}

// SAFETY: `pc` is a live ID3D12GraphicsCommandList; pc_cl_slot resolves the
// constant vtable entry and the call uses its documented ABI.
pub(crate) unsafe fn plan_set_root_32bit_constant(
    pc: *mut c_void,
    graphics: bool,
    bind_host: bool,
    param: u32,
    value: u32,
    dword: u32,
) {
    atole_mh::track::on_cmd_root_const1(pc as usize, graphics, param, value, dword);
    if !bind_host {
        return;
    }
    let slot = if graphics { 34 } else { 33 };
    // SAFETY: command-list vtable slot 34/33 is SetGraphics/ComputeRoot-
    // 32BitConstant.
    let Some(entry) = (unsafe { pc_cl_slot(pc, slot) }) else {
        return;
    };
    // SAFETY: the vtable entry has the SetRoot32BitConstant ABI.
    let f: unsafe extern "system" fn(*mut c_void, u32, u32, u32) =
        unsafe { std::mem::transmute(entry) };
    // SAFETY: live command list with a valid constant target.
    unsafe {
        f(pc, param, value, dword);
    }
}

// SAFETY: `pc` is a live ID3D12GraphicsCommandList; slot 38/37 is
// SetGraphics/ComputeRootConstantBufferView with a valid host VA.
pub(crate) unsafe fn plan_set_root_cbv(
    pc: *mut c_void,
    graphics: bool,
    bind_host: bool,
    param: u32,
    va: u64,
) {
    atole_mh::track::on_cmd_root_va(pc as usize, graphics, 0, param, va);
    if !bind_host {
        return;
    }
    let slot = if graphics { 38 } else { 37 };
    // SAFETY: command-list vtable slot 38/37 is SetGraphics/ComputeRoot-
    // ConstantBufferView.
    let Some(entry) = (unsafe { pc_cl_slot(pc, slot) }) else {
        return;
    };
    // SAFETY: the vtable entry has the SetRootConstantBufferView ABI.
    let f: unsafe extern "system" fn(*mut c_void, u32, u64) =
        unsafe { std::mem::transmute(entry) };
    // SAFETY: live command list, valid root parameter and host VA.
    unsafe {
        f(pc, param, va);
    }
}

// SAFETY: `pc` is a live ID3D12GraphicsCommandList; slot 40/39 is
// SetGraphics/ComputeRootShaderResourceView with a valid host VA.
pub(crate) unsafe fn plan_set_root_srv(
    pc: *mut c_void,
    graphics: bool,
    bind_host: bool,
    param: u32,
    va: u64,
) {
    atole_mh::track::on_cmd_root_va(pc as usize, graphics, 1, param, va);
    if !bind_host {
        return;
    }
    let slot = if graphics { 40 } else { 39 };
    // SAFETY: command-list vtable slot 40/39 is SetGraphics/ComputeRoot-
    // ShaderResourceView.
    let Some(entry) = (unsafe { pc_cl_slot(pc, slot) }) else {
        return;
    };
    // SAFETY: the vtable entry has the SetRootShaderResourceView ABI.
    let f: unsafe extern "system" fn(*mut c_void, u32, u64) =
        unsafe { std::mem::transmute(entry) };
    // SAFETY: live command list, valid root parameter and host VA.
    unsafe {
        f(pc, param, va);
    }
}

// SAFETY: `pc` is a live ID3D12GraphicsCommandList; slot 42/41 is
// SetGraphics/ComputeRootUnorderedAccessView with a valid host VA.
pub(crate) unsafe fn plan_set_root_uav(
    pc: *mut c_void,
    graphics: bool,
    bind_host: bool,
    param: u32,
    va: u64,
) {
    atole_mh::track::on_cmd_root_va(pc as usize, graphics, 2, param, va);
    if !bind_host {
        return;
    }
    let slot = if graphics { 42 } else { 41 };
    // SAFETY: command-list vtable slot 42/41 is SetGraphics/ComputeRoot-
    // UnorderedAccessView.
    let Some(entry) = (unsafe { pc_cl_slot(pc, slot) }) else {
        return;
    };
    // SAFETY: the vtable entry has the SetRootUnorderedAccessView ABI.
    let f: unsafe extern "system" fn(*mut c_void, u32, u64) =
        unsafe { std::mem::transmute(entry) };
    // SAFETY: live command list, valid root parameter and host VA.
    unsafe {
        f(pc, param, va);
    }
}

// SAFETY: `pc` is a live ID3D12GraphicsCommandList; slot 36/35 is
// SetGraphics/ComputeRoot32BitConstants with a slice of at most 64 dwords.
pub(crate) unsafe fn plan_set_root_32bit_constants(
    pc: *mut c_void,
    graphics: bool,
    bind_host: bool,
    param: u32,
    values: &[u32],
    offset: u32,
) {
    if values.is_empty() {
        return;
    }
    atole_mh::track::on_cmd_root_const_n(pc as usize, graphics, param, values, offset);
    if !bind_host {
        return;
    }
    let slot = if graphics { 36 } else { 35 };
    // SAFETY: command-list vtable slot 36/35 is SetGraphics/ComputeRoot-
    // 32BitConstants.
    let Some(entry) = (unsafe { pc_cl_slot(pc, slot) }) else {
        return;
    };
    // SAFETY: the vtable entry has the SetRoot32BitConstants ABI.
    let f: unsafe extern "system" fn(*mut c_void, u32, u32, *const c_void, u32) =
        unsafe { std::mem::transmute(entry) };
    // SAFETY: live command list, valid root parameter and readable values.
    unsafe {
        f(
            pc,
            param,
            values.len() as u32,
            values.as_ptr().cast::<c_void>(),
            offset,
        );
    }
}

/// `D3D12_FEATURE_FORMAT_SUPPORT` (`d3d12.h`).
const D3D12_FEATURE_FORMAT_SUPPORT: u32 = 3;
/// `D3D12_FORMAT_SUPPORT1_RENDER_TARGET` (`d3d12.h`).
const D3D12_FORMAT_SUPPORT1_RENDER_TARGET: u32 = 0x4000;
/// `D3D12_FORMAT_SUPPORT1_TYPED_UNORDERED_ACCESS_VIEW` (`d3d12.h`).
const D3D12_FORMAT_SUPPORT1_TYPED_UNORDERED_ACCESS_VIEW: u32 = 0x0200_0000;
/// `D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET` (`d3d12.h`).
const D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET: u32 = 0x1;
/// `D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS` (`d3d12.h`).
const D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS: u32 = 0x4;
/// `D3D12_RESOURCE_FLAG_DENY_SHADER_RESOURCE` (`d3d12.h`).
const D3D12_RESOURCE_FLAG_DENY_SHADER_RESOURCE: u32 = 0x8;

/// `D3D12_FEATURE_DATA_FORMAT_SUPPORT` (`d3d12.h`, 12 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct D3D12FeatureDataFormatSupport {
    format: u32,
    support1: u32,
    support2: u32,
}

/// Stand-in mapping adapted from `refs/vodka` (`resource::target_format`):
/// B5G5R5A1 (86) / B4G4R4A4 (115) -> R8G8B8A8_UNORM (28),
/// R9G9B9E5_SHAREDEXP (67) -> R16G16B16A16_FLOAT (10).
const TARGET_FORMAT_STAND_INS: [(u32, u32); 3] = [(86, 28), (115, 28), (67, 10)];

pub(crate) fn target_format_with_refused(format: u32, refused: [bool; 3]) -> u32 {
    let Some(idx) = TARGET_FORMAT_STAND_INS.iter().position(|&(f, _)| f == format) else {
        return format;
    };
    if refused[idx] {
        TARGET_FORMAT_STAND_INS[idx].1
    } else {
        format
    }
}

/// Returns the host stand-in format when the host device refuses
/// `RENDER_TARGET | TYPED_UNORDERED_ACCESS_VIEW` for a console target format.
pub(crate) fn target_format(format: u32) -> u32 {
    if !TARGET_FORMAT_STAND_INS.iter().any(|&(f, _)| f == format) {
        return format;
    }
    static REFUSED: OnceLock<[bool; 3]> = OnceLock::new();
    let refused = if let Some(cached) = REFUSED.get() {
        *cached
    } else {
        let Ok(host) = host() else {
            return format;
        };
        // SAFETY: `SLOT_CHECK_FEATURE_SUPPORT` in `host.original_vtable` is the
        // live `ID3D12Device::CheckFeatureSupport` method.
        let check: unsafe extern "system" fn(*mut c_void, u32, *mut c_void, u32) -> HRESULT =
            unsafe { std::mem::transmute(host.original_vtable[SLOT_CHECK_FEATURE_SUPPORT]) };
        let both = D3D12_FORMAT_SUPPORT1_RENDER_TARGET
            | D3D12_FORMAT_SUPPORT1_TYPED_UNORDERED_ACCESS_VIEW;
        let probed = TARGET_FORMAT_STAND_INS.map(|(f, stand_in)| {
            let mut support = D3D12FeatureDataFormatSupport {
                format: f,
                support1: 0,
                support2: 0,
            };
            // SAFETY: `host.device` is live and `support` is a writable 12-byte
            // `D3D12_FEATURE_DATA_FORMAT_SUPPORT` struct.
            let hr = unsafe {
                check(
                    host.device.as_ptr().cast::<c_void>(),
                    D3D12_FEATURE_FORMAT_SUPPORT,
                    (&mut support as *mut D3D12FeatureDataFormatSupport).cast::<c_void>(),
                    std::mem::size_of::<D3D12FeatureDataFormatSupport>() as u32,
                )
            };
            let is_refused = hr < 0 || (support.support1 & both) != both;
            if is_refused {
                logging::info(format_args!(
                    "stage=target_format_standin format={f} stand_in={stand_in} support1=0x{:x} hr=0x{:08x}",
                    support.support1, hr as u32
                ));
            }
            is_refused
        });
        let _ = REFUSED.set(probed);
        probed
    };
    target_format_with_refused(format, refused)
}

/// Aligned 20-byte `D3D12_CLEAR_VALUE` (`Format` + `Color[4]` / `DepthStencil`).
#[repr(C, align(4))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct AlignedClearValue {
    format: u32,
    value: [u32; 4],
}

fn remap_clear_value(
    clear: *const c_void,
    resource_format: u32,
    resource_flags: u32,
) -> Option<AlignedClearValue> {
    if clear.is_null() {
        return None;
    }
    // SAFETY: D3D12 callers pass a readable 20-byte `D3D12_CLEAR_VALUE`.
    let mut cv = unsafe { std::ptr::read_unaligned(clear as *const AlignedClearValue) };
    let mut fmt = pc_format(cv.format);
    if (resource_flags
        & (D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET
            | D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS))
        != 0
    {
        fmt = target_format(fmt);
    }
    if resource_format != 0 && fmt != resource_format && target_format(fmt) == resource_format {
        fmt = resource_format;
    }
    cv.format = fmt;
    Some(cv)
}

fn is_typed_depth_stencil_format(format: u32) -> bool {
    matches!(format, 20 | 40 | 45 | 55)
}

/// Pure UAV compatibility check inspired by `refs/vodka` `descriptor/host.rs`:
/// returns `(compatible, adjusted_view_format)`.
fn uav_resource_compatible(
    res_flags: u32,
    res_format: u32,
    view_format: u32,
    refused_stand_ins: [bool; 3],
) -> (bool, u32) {
    if (res_flags & D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS) == 0 {
        return (false, view_format);
    }
    if is_typed_depth_stencil_format(res_format) {
        return (false, view_format);
    }
    // PC refuses unordered access in sRGB formats: the view becomes the
    // linear twin (mirrors VODKA `descriptor::host::fits`).
    let view_format = crate::hle::xg::srgb_linear(view_format).unwrap_or(view_format);
    if view_format != 0 && target_format_with_refused(view_format, refused_stand_ins) == res_format
    {
        return (true, res_format);
    }
    texture_view_format(res_format, view_format)
}

/// Pure SRV compatibility check: rejects `DENY_SHADER_RESOURCE` resources and
/// rewrites views targeting a stand-in resource format to the stand-in format.
fn srv_resource_compatible(
    res_flags: u32,
    res_format: u32,
    view_format: u32,
    refused_stand_ins: [bool; 3],
) -> (bool, u32) {
    if (res_flags & D3D12_RESOURCE_FLAG_DENY_SHADER_RESOURCE) != 0 {
        return (false, view_format);
    }
    if is_typed_depth_stencil_format(res_format) {
        return (false, view_format);
    }
    if view_format != 0 && target_format_with_refused(view_format, refused_stand_ins) == res_format
    {
        return (true, res_format);
    }
    texture_view_format(res_format, view_format)
}

/// Mirrors VODKA `descriptor::host::fits` for texture views: the console
/// accepts a view of any format on a placed texture, while the PC host
/// removes the device with DXGI_ERROR_INVALID_CALL when a typed resource gets
/// a view in another format family (for example a BC7 view on a BC5 texture).
/// Refuse the view (null descriptor) instead; for a same-family cast on a
/// typed resource use the resource's own format, and keep the requested
/// format only for typeless resources.
fn texture_view_format(res_format: u32, view_format: u32) -> (bool, u32) {
    // A buffer resource has no format word (0): its views carry the element
    // format and are validated by the buffer-view rules instead.
    if view_format == 0 || res_format == 0 {
        return (true, view_format);
    }
    // PC only allows views of typeless depth resources (typed ones are kept
    // only when shader access was denied, which the flag check rejects first).
    if crate::hle::xg::depth_typeless(res_format).is_some() {
        return (false, view_format);
    }
    let own_family = crate::hle::xg::format_family(res_format);
    if crate::hle::xg::format_family(view_format) != own_family {
        return (false, view_format);
    }
    if crate::hle::xg::is_typeless_format(res_format) {
        (true, view_format)
    } else {
        (true, res_format)
    }
}

fn current_target_format_refused_flags() -> [bool; 3] {
    TARGET_FORMAT_STAND_INS.map(|(f, stand_in)| target_format(f) == stand_in)
}

pub(crate) fn pc_format(format: u32) -> u32 {
    match format {
        118 => 45,
        119 => 46,
        120 => 47,
        other => other,
    }
}

/// PC `D3D12_SHADER_RESOURCE_VIEW_DESC` for a raw buffer (40 bytes, 8-byte
/// aligned union after the component-mapping word and its padding). A non-null
/// resource combined with `NumElements == 0` is an invalid call on PC and
/// removes the host device, so the element count must land at word 6.
fn raw_buffer_srv_desc(format: u32, num_elements: u32) -> [u32; 10] {
    [
        pc_format(format),
        1,      // D3D12_SRV_DIMENSION_BUFFER
        0x1688, // D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING
        0,      // padding before the 8-byte-aligned union
        0,      // FirstElement (low)
        0,      // FirstElement (high)
        num_elements,
        0, // StructureByteStride
        1, // D3D12_BUFFER_SRV_FLAG_RAW
        0, // padding
    ]
}

fn format_bytes(format: u32) -> Option<u64> {
    Some(match format {
        1..=4 => 16,
        5..=8 => 12,
        9..=22 => 8,
        23..=47 | 67 | 87..=93 | 116 | 117 | 189 | 191 => 4,
        118..=120 => 3,
        48..=59 | 68 | 69 | 85 | 86 | 115 => 2,
        60..=65 | 190 => 1,
        70..=72 | 79..=81 => 8,
        73..=78 | 82..=84 | 94..=99 => 16,
        _ => return None,
    })
}

/// Port of VODKA `descriptor::normalize_placed_desc`: zeroes struct padding
/// and console-only trailing words so identical views normalize identically.
fn normalize_placed_view_desc(unordered: bool, desc: &[u32; 16]) -> [u32; 16] {
    let used = if unordered {
        match desc[1] {
            1 => 9,
            2 => 3,
            3 => 5,
            4 => 4,
            5 => 6,
            8 => 5,
            _ => 10,
        }
    } else {
        match desc[1] {
            1 => 9,
            2 => 7,
            3 => 9,
            4 => 8,
            5 => 10,
            6 => 4,
            7 => 6,
            8 => 7,
            9 => 7,
            10 => 9,
            11 => 6,
            _ => 10,
        }
    };
    let mut out = [0u32; 16];
    out[..used].copy_from_slice(&desc[..used]);
    if !unordered {
        // Padding between Shader4ComponentMapping and the 8-byte-aligned union.
        out[3] = 0;
    }
    out[10] = desc[10];
    out[11] = desc[11];
    out
}

fn pc_placed_desc_words(mut words: [u32; 10]) -> [u32; 10] {
    words[0] = pc_format(words[0]);
    words
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PlacedBufferFields {
    format: u32,
    raw: bool,
    first_element: u64,
    num_elements: u32,
    stride: u32,
    flags: u32,
    element_bytes: u64,
}

fn placed_buffer_fields(unordered: bool, words: &[u32; 10]) -> PlacedBufferFields {
    let format = pc_format(words[0]);
    // PC descriptor layout (d3d12.h, 40 bytes):
    // - SRV: Format, Dimension, ComponentMapping, padding, union at word 4:
    //   FirstElement u64 (words 4..5), NumElements (word 6), stride (7),
    //   Flags (8), padding (9).
    // - UAV: Format, Dimension, union at word 2:
    //   FirstElement u64 (words 2..3), NumElements (4), stride (5),
    //   CounterOffsetInBytes u64 (6..7), Flags (8), padding (9).
    let (first_element, num_elements, stride, flags) = if unordered {
        (
            u64::from(words[2]) | u64::from(words[3]) << 32,
            words[4],
            words[5],
            words[8],
        )
    } else {
        (
            u64::from(words[4]) | u64::from(words[5]) << 32,
            words[6],
            words[7],
            words[8],
        )
    };
    // D3D12_BUFFER_SRV_FLAG_RAW / D3D12_BUFFER_UAV_FLAG_RAW are both 1.
    let raw = format == 39 && flags & 1 != 0;
    let element_bytes = if stride > 0 {
        u64::from(stride)
    } else if raw {
        4
    } else {
        format_bytes(format).unwrap_or(0)
    };
    PlacedBufferFields {
        format,
        raw,
        first_element,
        num_elements,
        stride,
        flags,
        element_bytes,
    }
}

/// Writes a placed buffer view's rebased range into the PC descriptor words
/// (`FirstElement = 0` after copying the read range into its own shadow).
fn write_placed_buffer_range(unordered: bool, words: &mut [u32; 10], first: u64, num: u32) {
    if unordered {
        words[2] = first as u32;
        words[3] = (first >> 32) as u32;
        words[4] = num;
    } else {
        words[2] = 0x1688; // D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING
        words[4] = first as u32;
        words[5] = (first >> 32) as u32;
        words[6] = num;
        words[9] = 0;
    }
}

/// Console 27-dword sampler description to PC `D3D12_SAMPLER_DESC` (port of
/// VODKA `sampler::console` with the default "sharp" secondary bias mode).
fn console_sampler_desc(words: &[u32; 27]) -> SamplerDesc {
    let f = |i: usize| f32::from_bits(words[i]);
    let mag = words[1];
    let min = words[2];
    let mip = words[3];
    let mode = words[5];
    let anisotropy = words[13];
    let compare = words[16];
    let linear = |f: u32| u32::from(f == 1 || f == 3);
    let one_tap = mag == 2 && min == 2 && anisotropy <= 1;
    let aniso = !one_tap && (mag >= 2 || min >= 2);
    let compares = (2..=7).contains(&compare);
    let reduction = match mode {
        1 => 2,
        2 => 3,
        _ => u32::from(compares),
    };
    let filter = if aniso {
        0x55
    } else {
        linear(min) << 4 | linear(mag) << 2 | u32::from(mip == 2)
    };
    let primary = f(11);
    let secondary = f(12);
    let primary = if primary.is_finite() { primary } else { 0.0 };
    let secondary = if secondary.is_finite() {
        secondary
    } else {
        0.0
    };
    // Sharp upscaler bias mode: the secondary word is clamped before it is
    // added to the primary bias.
    let secondary = secondary.clamp(-2.0, 31.0 / 16.0);
    let sum = if secondary == 0.0 {
        primary
    } else {
        primary + secondary
    };
    let bias = sum.clamp(-16.0, 15.99);
    let min_lod = f(9);
    let max_lod = f(10);
    SamplerDesc {
        filter: reduction << 7 | filter,
        address_u: words[6],
        address_v: words[7],
        address_w: words[8],
        mip_lod_bias: bias,
        max_anisotropy: if aniso { anisotropy.clamp(1, 16) } else { 1 },
        comparison_func: compare.max(1),
        border_color: [f(17), f(18), f(19), f(20)],
        min_lod,
        max_lod: if mip == 0 { min_lod } else { max_lod },
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum NullDescKind {
    Srv,
    Uav,
    Sampler,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum NativeTableBind {
    Direct {
        host_param: u32,
        gpu_handle: u64,
    },
    Copy {
        host_param: u32,
        kind: NullDescKind,
        /// `Some(absolute title-heap slot index)` or `None` for a null
        /// descriptor of `kind`.
        sources: Vec<Option<u32>>,
    },
    Null {
        host_param: u32,
        kind: NullDescKind,
        count: u32,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TableListRequest {
    /// `Some(base slot index)` fills `base + i`; `None` fills zeros.
    base_slot: Option<u32>,
    count: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct ResolvedRootTable {
    bindings: Vec<NativeTableBind>,
    table_list: Option<TableListRequest>,
    user_dwords: Vec<u32>,
}

fn resolve_view_table_binding(
    out: &mut ResolvedRootTable,
    binding: &PromotedTableBinding,
    heap: Option<crate::console_heap::GpuHandleTranslation>,
    kind: NullDescKind,
) {
    let count = binding.count.max(1);
    let Some(heap) = heap else {
        out.bindings.push(NativeTableBind::Null {
            host_param: binding.host_param,
            kind,
            count,
        });
        return;
    };
    // Direct bind when every descriptor in the host range comes from one
    // contiguous run of title table entries.
    let direct = binding
        .entries
        .iter()
        .find(|(offset, _)| *offset == 0)
        .and_then(|&(_, first_entry)| {
            let abs_first = heap.base_slot.checked_add(first_entry)?;
            let abs_last = abs_first.checked_add(count - 1)?;
            if abs_last >= heap.heap_count {
                return None;
            }
            let complete = (0..count).all(|offset| {
                binding
                    .entries
                    .iter()
                    .any(|&(o, entry)| o == offset && entry == first_entry + offset)
            });
            complete.then_some(first_entry)
        });
    if let Some(first_entry) = direct {
        out.bindings.push(NativeTableBind::Direct {
            host_param: binding.host_param,
            gpu_handle: heap.host_gpu + u64::from(first_entry) * heap.step,
        });
        return;
    }
    let mut sources = Vec::with_capacity(count as usize);
    let mut any = false;
    for offset in 0..count {
        let mut source = None;
        if let Some(&(_, entry)) = binding.entries.iter().find(|(o, _)| *o == offset) {
            if entry < heap.heap_count {
                if let Some(slot) = heap.base_slot.checked_add(entry) {
                    if slot < heap.heap_count {
                        source = Some(slot);
                        any = true;
                    }
                }
            }
        }
        sources.push(source);
    }
    if any {
        out.bindings.push(NativeTableBind::Copy {
            host_param: binding.host_param,
            kind,
            sources,
        });
    } else {
        out.bindings.push(NativeTableBind::Null {
            host_param: binding.host_param,
            kind,
            count,
        });
    }
}

/// Pure resolution of a title `Set*RootDescriptorTable(slot, handle)` against
/// a native PSO binding and the translated title heap handle.
fn resolve_root_table_bindings(
    binding: &PsoRootBinding,
    title_slot: u8,
    heap: Option<crate::console_heap::GpuHandleTranslation>,
) -> ResolvedRootTable {
    let mut out = ResolvedRootTable::default();
    let view_heap = heap.filter(|h| h.kind == 0);
    let sampler_heap = heap.filter(|h| h.kind == 1);

    // Root-parameter descriptor tables declared by the host plan.
    let mut tabled: Vec<(u8, u8, u32)> = binding
        .root_bindings
        .iter()
        .filter(|&(&(slot, kind), _)| slot == title_slot && is_tabled_root_binding(slot, kind))
        .map(|(&(slot, kind), &param)| (slot, kind, param))
        .collect();
    tabled.sort_unstable();
    for (slot, kind, host_param) in tabled {
        if slot == SLOT_TABLES && kind == 1 {
            // The host-internal table-list descriptor is bound on PSO/root
            // signature bind and not overridden by title table binds.
            continue;
        }
        let null_kind = if kind == 2 {
            NullDescKind::Uav
        } else {
            NullDescKind::Srv
        };
        match view_heap {
            Some(h) if h.base_slot < h.heap_count => {
                out.bindings.push(NativeTableBind::Direct {
                    host_param,
                    gpu_handle: h.host_gpu,
                });
            }
            _ => out.bindings.push(NativeTableBind::Null {
                host_param,
                kind: null_kind,
                count: 1,
            }),
        }
    }

    // Promoted table SRVs/UAVs whose title table is `title_slot`.
    for promoted in &binding.promoted_table_srvs {
        if promoted.table_slot == title_slot {
            resolve_view_table_binding(&mut out, promoted, view_heap, NullDescKind::Srv);
        }
    }
    for promoted in &binding.promoted_table_uavs {
        if promoted.table_slot == title_slot {
            resolve_view_table_binding(&mut out, promoted, view_heap, NullDescKind::Uav);
        }
    }

    // Promoted sampler ranges.
    for promoted in &binding.promoted_samplers {
        if promoted.table_slot != title_slot {
            continue;
        }
        let count = promoted.count.max(1);
        let plan = match sampler_heap {
            Some(h) if promoted.first_entry < h.heap_count => {
                let first = promoted.first_entry;
                let absolute_first = h.base_slot.checked_add(first);
                let available = absolute_first.map_or(0, |base| {
                    if base < h.heap_count {
                        (h.heap_count - base).min(count)
                    } else {
                        0
                    }
                });
                if available == count {
                    Some(NativeTableBind::Direct {
                        host_param: promoted.host_param,
                        gpu_handle: h.host_gpu + u64::from(first) * h.step,
                    })
                } else if available == 0 {
                    None
                } else {
                    let mut sources = Vec::with_capacity(count as usize);
                    for i in 0..count {
                        let source = if i < available {
                            h.base_slot
                                .checked_add(first)
                                .and_then(|slot| slot.checked_add(i))
                                .filter(|&slot| slot < h.heap_count)
                        } else {
                            None
                        };
                        sources.push(source);
                    }
                    Some(NativeTableBind::Copy {
                        host_param: promoted.host_param,
                        kind: NullDescKind::Sampler,
                        sources,
                    })
                }
            }
            _ => None,
        };
        out.bindings.push(plan.unwrap_or(NativeTableBind::Null {
            host_param: promoted.host_param,
            kind: NullDescKind::Sampler,
            count,
        }));
    }

    // Table-list (t<SLOT_TABLES>) preparations for tables read through lists.
    let user_dwords = binding
        .table_user_dwords
        .get(&title_slot)
        .cloned()
        .unwrap_or_default();
    if !user_dwords.is_empty() {
        let mut hint = binding
            .table_list_counts
            .get(&title_slot)
            .copied()
            .unwrap_or(0)
            .clamp(TABLE_LIST_DEFAULT_SLOTS, TABLE_LIST_MAX_SLOTS);
        if binding.dynamic_table_lists.contains(&title_slot) {
            hint = hint.max(TABLE_LIST_DYNAMIC_SLOTS);
        }
        let table_list = match view_heap {
            Some(h) if h.base_slot < h.heap_count => {
                let available = h.heap_count - h.base_slot;
                TableListRequest {
                    base_slot: Some(h.base_slot),
                    count: hint.min(available).max(1),
                }
            }
            _ => TableListRequest {
                base_slot: None,
                count: hint.min(64),
            },
        };
        out.table_list = Some(table_list);
        out.user_dwords = user_dwords;
    }
    out
}

fn internal_null_gpu(handles: &InternalHandles, kind: &NullDescKind) -> u64 {
    match kind {
        NullDescKind::Srv => handles.view_gpu,
        NullDescKind::Uav => handles.view_gpu + u64::from(NULL_UAV_BASE) * handles.view_stride,
        NullDescKind::Sampler => handles.sampler_gpu,
    }
}

fn internal_null_cpu(handles: &InternalHandles, kind: &NullDescKind) -> u64 {
    match kind {
        NullDescKind::Srv => handles.view_cpu,
        NullDescKind::Uav => handles.view_cpu + u64::from(NULL_UAV_BASE) * handles.view_stride,
        NullDescKind::Sampler => handles.sampler_cpu,
    }
}

fn table_desc_kind(kind: &NullDescKind) -> TableDescKind {
    match kind {
        NullDescKind::Srv => TableDescKind::Srv,
        NullDescKind::Uav => TableDescKind::Uav,
        NullDescKind::Sampler => TableDescKind::Sampler,
    }
}

fn log_native_table_summary() {
    let calls = NATIVE_TABLE_CALLS.load(Ordering::Relaxed);
    let binds = NATIVE_TABLE_DIRECT.load(Ordering::Relaxed)
        + NATIVE_TABLE_COPY.load(Ordering::Relaxed)
        + NATIVE_TABLE_NULL.load(Ordering::Relaxed);
    logging::info(format_args!(
        "stage=native_root_table_summary calls={calls} binds={binds} direct={} copy={} null={} unmapped={} list_writes={} list_bytes={} list_wraps={} list_overflow={}",
        NATIVE_TABLE_DIRECT.load(Ordering::Relaxed),
        NATIVE_TABLE_COPY.load(Ordering::Relaxed),
        NATIVE_TABLE_NULL.load(Ordering::Relaxed),
        NATIVE_TABLE_UNMAPPED.load(Ordering::Relaxed),
        NATIVE_LIST_WRITES.load(Ordering::Relaxed),
        NATIVE_LIST_BYTES.load(Ordering::Relaxed),
        NATIVE_LIST_WRAPS.load(Ordering::Relaxed),
        NATIVE_LIST_OVERFLOW.load(Ordering::Relaxed),
    ));
}

fn log_placed_summary() {
    logging::info(format_args!(
        "stage=console_placed_view_summary calls={} srv_bound={} srv_null={} uav_bound={} uav_null={} buffer={} texture={} sampler_x_calls={} sampler_x_bound={} sampler_x_unmapped={} texture_replayed={}",
        PLACED_VIEW_CALLS.load(Ordering::Relaxed),
        PLACED_SRV_BOUND.load(Ordering::Relaxed),
        PLACED_SRV_NULL.load(Ordering::Relaxed),
        PLACED_UAV_BOUND.load(Ordering::Relaxed),
        PLACED_UAV_NULL.load(Ordering::Relaxed),
        PLACED_BUFFER_CALLS.load(Ordering::Relaxed),
        PLACED_TEXTURE_CALLS.load(Ordering::Relaxed),
        SAMPLER_X_CALLS.load(Ordering::Relaxed),
        SAMPLER_X_BOUND.load(Ordering::Relaxed),
        SAMPLER_X_UNMAPPED.load(Ordering::Relaxed),
        PLACED_TEXTURE_REPLAYED.load(Ordering::Relaxed),
    ));
    let (entries, cached_bytes) = placed_texture_shadow_cache()
        .lock()
        .map(|c| (c.map.len(), c.total_bytes))
        .unwrap_or((0, 0));
    logging::info(format_args!(
        "stage=console_placed_shadow_summary entries={entries} cap_entries={MAX_PLACED_TEXTURE_SHADOW_ENTRIES} cached_bytes={cached_bytes} cap_bytes={MAX_PLACED_TEXTURE_SHADOW_BYTES} created={} created_bytes={} budget_rejects={} budget_reject_bytes={} entry_rejects={} unreadable_rejects={}",
        PLACED_TEXTURE_SHADOW_CREATED.load(Ordering::Relaxed),
        PLACED_TEXTURE_SHADOW_BYTES.load(Ordering::Relaxed),
        PLACED_TEXTURE_SHADOW_BUDGET_REJECTS.load(Ordering::Relaxed),
        PLACED_TEXTURE_SHADOW_REJECT_BYTES.load(Ordering::Relaxed),
        PLACED_TEXTURE_SHADOW_ENTRY_REJECTS.load(Ordering::Relaxed),
        PLACED_TEXTURE_SHADOW_UNREADABLE_REJECTS.load(Ordering::Relaxed),
    ));
}

fn collect_list_binding(pc: *mut c_void, graphics: bool) -> Option<Arc<PsoRootBinding>> {
    let map = list_root_contexts()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let ctx = map.get(&(pc as usize))?;
    let binding = ctx.binding.clone()?;
    (binding.is_compute != graphics).then_some(binding)
}

/// Binds internal pseudo root parameters (`SLOT_TABLES` table list and the
/// zeroed SRV/UAV placeholders) after a host root signature is bound.
pub(crate) fn internal_root_bindings(
    pc: *mut c_void,
    graphics: bool,
) -> Vec<(u32, InternalRootBinding)> {
    let Some(binding) = collect_list_binding(pc, graphics) else {
        return Vec::new();
    };
    let host = match host() {
        Ok(host) => host,
        Err(_) => return Vec::new(),
    };
    let Some(handles) = with_internal(host, handles_of) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (&(slot, kind), &param) in &binding.root_bindings {
        if slot < PSEUDO_ROOT_SLOT_MIN {
            continue;
        }
        if is_tabled_root_binding(slot, kind) {
            if slot == SLOT_TABLES && kind == 1 {
                out.push((param, InternalRootBinding::Table(handles.table_gpu)));
            }
            continue;
        }
        match kind {
            0 => out.push((param, InternalRootBinding::RootCbv(handles.zero_srv_gpu))),
            1 => out.push((param, InternalRootBinding::RootSrv(handles.zero_srv_gpu))),
            2 => out.push((param, InternalRootBinding::RootUav(handles.zero_uav_gpu))),
            _ => {}
        }
    }
    out.sort_unstable_by_key(|(param, _)| *param);
    out
}

/// Descriptor owner for one internal pseudo root parameter binding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InternalRootBinding {
    RootCbv(u64),
    RootSrv(u64),
    RootUav(u64),
    Table(u64),
}

/// Binds a null one-view UAV descriptor table to a native root UAV parameter.
/// Root UAVs below slot 64 are declared as one-view descriptor tables in the
/// synthesized host root signature, so `Set*RootUnorderedAccessView` is
/// invalid for them; this keeps the descriptor table state valid (writes are
/// dropped until a real UAV view can be created).
pub(crate) fn bind_null_root_uav_table(
    pc: *mut c_void,
    graphics: bool,
    bind_host: bool,
    host_param: u32,
) -> bool {
    let Ok(host) = host() else {
        return false;
    };
    let Some(handles) = with_internal(host, handles_of) else {
        return false;
    };
    let gpu = handles.view_gpu + u64::from(NULL_UAV_BASE) * handles.view_stride;
    static LOGGED: AtomicBool = AtomicBool::new(false);
    if !LOGGED.swap(true, Ordering::Relaxed) {
        logging::info(format_args!(
            "stage=native_root_uav_table_null graphics={graphics} param={host_param} gpu=0x{gpu:x}"
        ));
    }
    // SAFETY: live PC command list, valid host root parameter, and the GPU
    // handle of the internal null UAV descriptor table.
    unsafe {
        plan_set_root_descriptor_table(pc, graphics, bind_host, host_param, gpu);
    }
    true
}

/// Reads `dwords` 32-bit words at `address` when the range is readable host
/// memory (title-space descriptor memory or a PC descriptor heap slot).
fn dump_title_words(address: u64, dwords: usize) -> Option<Vec<u32>> {
    let bytes = dwords.checked_mul(4)?;
    if address == 0 || !readable_range(address, bytes) {
        return None;
    }
    let mut out = vec![0u32; dwords];
    // SAFETY: `readable_range` verified `bytes` readable bytes at `address`;
    // `copy_nonoverlapping` into an owned `Vec<u32>` needs no alignment.
    unsafe {
        std::ptr::copy_nonoverlapping(address as *const u32, out.as_mut_ptr(), dwords);
    }
    Some(out)
}

/// Binds a promoted root descriptor table (space-2 SRV/UAV table or sampler
/// table) from records at the title's table entries. Each entry whose record
/// matches `expected_kind` copies its created host descriptor into a
/// contiguous internal ring; missing/invalid entries get the internal null
/// descriptor. Returns the number of entries resolved from records.
// SAFETY: `host` and `handles` are live; descriptors are copied between live
// heaps of the same type and bound to a valid host root parameter on `pc`.
#[allow(clippy::too_many_arguments)]
unsafe fn bind_recorded_table(
    host: &HostState,
    handles: &InternalHandles,
    pc: *mut c_void,
    graphics: bool,
    bind_host: bool,
    heap: Option<GpuHandleTranslation>,
    host_param: u32,
    count: u32,
    entries: &[(u32, u32)],
    desc_kind: TableDescKind,
    expected_kind: u32,
) -> u32 {
    let count = count.max(1);
    let null_kind = match desc_kind {
        TableDescKind::Srv => NullDescKind::Srv,
        TableDescKind::Uav => NullDescKind::Uav,
        TableDescKind::Sampler => NullDescKind::Sampler,
    };
    // SAFETY: internal ring allocation stays within bounded slot counts.
    let Some((ring_cpu, ring_gpu, step)) =
        (unsafe { alloc_dynamic_slots(handles, desc_kind, count) })
    else {
        let gpu = internal_null_gpu(handles, &null_kind);
        // SAFETY: binds the internal null descriptor array.
        unsafe {
            plan_set_root_descriptor_table(pc, graphics, bind_host, host_param, gpu);
        }
        return 0;
    };
    let null_cpu = internal_null_cpu(handles, &null_kind);
    let mut resolved = 0u32;
    for offset in 0..count {
        let dest_cpu = ring_cpu + u64::from(offset) * step;
        let record = entries
            .iter()
            .find(|&&(entry_offset, _)| entry_offset == offset)
            .and_then(|&(_, entry)| heap.and_then(|h| record_for_table_entry(h, entry)))
            .filter(|record| record.kind == expected_kind && record.src_pc_cpu != 0);
        let src_cpu = match record {
            Some(record) => {
                resolved += 1;
                record.src_pc_cpu
            }
            None => null_cpu,
        };
        // SAFETY: copies one descriptor between live descriptor heaps of the
        // same type.
        unsafe {
            copy_descriptors_simple(host, desc_kind, dest_cpu, src_cpu);
        }
    }
    // SAFETY: binds the contiguous dynamic descriptor range.
    unsafe {
        plan_set_root_descriptor_table(pc, graphics, bind_host, host_param, ring_gpu);
    }
    resolved
}

/// Translates and binds a title `SetGraphics/ComputeRootDescriptorTable` for
/// the active native PSO binding. Returns true when the native path handled
/// the call.
// SAFETY: `pc` is the live PC command list passed to the console root-table
// hook; handle translation and binding only touch live host/internal resources.
pub(crate) unsafe fn bind_native_root_table(
    pc: *mut c_void,
    graphics: bool,
    bind_host: bool,
    title_slot: u32,
    handle: u64,
) -> bool {
    let Some(binding) = collect_list_binding(pc, graphics) else {
        return false;
    };
    let Ok(title_slot_u8) = u8::try_from(title_slot) else {
        return false;
    };
    let host = match host() {
        Ok(host) => host,
        Err(_) => return false,
    };
    let heap = crate::console_heap::translate_gpu_handle(handle);
    let resolved = resolve_root_table_bindings(&binding, title_slot_u8, heap);
    let Some(handles) = with_internal(host, handles_of) else {
        return true;
    };
    let call_index = NATIVE_TABLE_CALLS.fetch_add(1, Ordering::Relaxed) + 1;
    if trace_device_removal_enabled() && !resolved.bindings.is_empty() {
        static LOGGED: AtomicU64 = AtomicU64::new(0);
        if LOGGED.fetch_add(1, Ordering::Relaxed) < 24 {
            let kinds: Vec<String> = resolved
                .bindings
                .iter()
                .map(|action| match action {
                    NativeTableBind::Direct {
                        host_param,
                        gpu_handle,
                    } => format!("direct(hp={host_param} gpu=0x{gpu_handle:x})"),
                    NativeTableBind::Null {
                        host_param,
                        kind,
                        count,
                    } => format!("null(hp={host_param} kind={kind:?} n={count})"),
                    NativeTableBind::Copy {
                        host_param,
                        kind,
                        sources,
                    } => format!("copy(hp={host_param} kind={kind:?} n={})", sources.len()),
                })
                .collect();
            logging::warn(format_args!(
                "stage=native_root_table_bind graphics={graphics} bind_host={bind_host} slot={title_slot} actions=[{}] heap={} host_root=0x{:x} promoted_srvs={} promoted_cbvs={} user_dwords={:?}",
                kinds.join(" "),
                heap.is_some(),
                binding.host_root,
                binding.promoted_table_srvs.len(),
                binding.promoted_cbvs.len(),
                resolved.user_dwords
            ));
        }
    }
    if trace_mesh_hooks() && call_index <= 64 {
        let details: Vec<String> = resolved
            .bindings
            .iter()
            .map(|action| match action {
                NativeTableBind::Direct {
                    host_param,
                    gpu_handle,
                } => format!("direct(hp={host_param} gpu=0x{gpu_handle:x})"),
                NativeTableBind::Null {
                    host_param,
                    kind,
                    count,
                } => format!("null(hp={host_param} kind={kind:?} n={count})"),
                NativeTableBind::Copy {
                    host_param,
                    kind,
                    sources,
                } => format!("copy(hp={host_param} kind={kind:?} sources={sources:?})"),
            })
            .collect();
        let heap_text = heap.map_or_else(
            || "none".to_owned(),
            |h| {
                format!(
                    "kind={} base_slot={} heap_count={} step={} host_gpu=0x{:x} pc_gpu_start=0x{:x} pc_cpu_start=0x{:x} title_start=0x{:x}",
                    h.kind,
                    h.base_slot,
                    h.heap_count,
                    h.step,
                    h.host_gpu,
                    h.pc_gpu_start,
                    h.pc_cpu_start,
                    h.title_start
                )
            },
        );
        logging::info(format_args!(
            "stage=native_root_table graphics={graphics} slot={title_slot} handle=0x{handle:x} heap=[{heap_text}] bindings={} table_list={} user_dwords={:?} host_root=0x{:x} plan=[{}] detail=[{}] pc=0x{:x}",
            resolved.bindings.len(),
            resolved.table_list.is_some(),
            resolved.user_dwords,
            binding.host_root,
            binding.trace_plan.join(" | "),
            details.join(" "),
            pc as usize
        ));
    }
    if heap.is_none() && call_index <= 8 {
        logging::warn(format_args!(
            "stage=native_root_table_unmapped graphics={graphics} slot={title_slot} handle=0x{handle:x} heaps={}",
            crate::console_heap::describe_heap_ranges()
        ));
    }
    if heap.is_none() {
        NATIVE_TABLE_UNMAPPED.fetch_add(1, Ordering::Relaxed);
    }

    // Host parameters backed by promoted tables are resolved from descriptor
    // records below instead of the direct title-heap handle range.
    let mut recorded_params: Vec<u32> = Vec::new();
    for promoted in &binding.promoted_table_srvs {
        if promoted.table_slot == title_slot_u8 {
            recorded_params.push(promoted.host_param);
        }
    }
    for promoted in &binding.promoted_table_uavs {
        if promoted.table_slot == title_slot_u8 {
            recorded_params.push(promoted.host_param);
        }
    }
    for promoted in &binding.promoted_samplers {
        if promoted.table_slot == title_slot_u8 {
            recorded_params.push(promoted.host_param);
        }
    }

    for action in &resolved.bindings {
        let host_param = match action {
            NativeTableBind::Direct { host_param, .. }
            | NativeTableBind::Null { host_param, .. }
            | NativeTableBind::Copy { host_param, .. } => *host_param,
        };
        if recorded_params.contains(&host_param) {
            continue;
        }
        match action {
            NativeTableBind::Direct {
                host_param,
                gpu_handle,
            } => {
                NATIVE_TABLE_DIRECT.fetch_add(1, Ordering::Relaxed);
                // SAFETY: live command list, valid host parameter and GPU
                // descriptor handle from a translated live heap.
                unsafe {
                    plan_set_root_descriptor_table(pc, graphics, bind_host, *host_param, *gpu_handle);
                }
            }
            NativeTableBind::Null {
                host_param,
                kind,
                count: _,
            } => {
                let gpu = internal_null_gpu(&handles, kind);
                NATIVE_TABLE_NULL.fetch_add(1, Ordering::Relaxed);
                // SAFETY: binds the internal null descriptor array.
                unsafe {
                    plan_set_root_descriptor_table(pc, graphics, bind_host, *host_param, gpu);
                }
            }
            NativeTableBind::Copy {
                host_param,
                kind,
                sources,
            } => {
                let desc_kind = table_desc_kind(kind);
                // SAFETY: allocates from the bounded internal descriptor ring.
                let copied =
                    unsafe { alloc_dynamic_slots(&handles, desc_kind, sources.len() as u32) };
                if let Some((cpu_base, gpu_base, step)) = copied {
                    let null_cpu = internal_null_cpu(&handles, kind);
                    for (i, source) in sources.iter().enumerate() {
                        let dest_cpu = cpu_base + i as u64 * step;
                        let src_cpu = match (source, heap) {
                            (Some(slot), Some(heap)) => {
                                heap.pc_cpu_start.wrapping_add(u64::from(*slot) * heap.step)
                            }
                            _ => null_cpu,
                        };
                        // SAFETY: copies one descriptor between live heaps of
                        // the same type.
                        unsafe {
                            copy_descriptors_simple(host, desc_kind, dest_cpu, src_cpu);
                        }
                    }
                    NATIVE_TABLE_COPY.fetch_add(1, Ordering::Relaxed);
                    // SAFETY: binds the dynamic descriptor range.
                    unsafe {
                        plan_set_root_descriptor_table(pc, graphics, bind_host, *host_param, gpu_base);
                    }
                } else {
                    NATIVE_TABLE_NULL.fetch_add(1, Ordering::Relaxed);
                    let gpu = internal_null_gpu(&handles, kind);
                    // SAFETY: fallback to the internal null descriptor array.
                    unsafe {
                        plan_set_root_descriptor_table(pc, graphics, bind_host, *host_param, gpu);
                    }
                }
            }
        }
    }
    check_device_removed("native_table_actions", || {
        format!(
            "graphics={graphics} bind_host={bind_host} slot={title_slot} actions={} heap={} host_root=0x{:x} title_slot={}",
            resolved.bindings.len(),
            heap.is_some(),
            binding.host_root,
            title_slot
        )
    });

    // Promoted space-2 tables and sampler tables: copy each recorded source
    // descriptor into the internal ring and bind that contiguous range.
    let mut recorded_tables = 0u32;
    for promoted in &binding.promoted_table_srvs {
        if promoted.table_slot != title_slot_u8 {
            continue;
        }
        // SAFETY: copies the recorded SRV descriptors of this live table into
        // the internal ring and binds the resulting table on `pc`.
        recorded_tables += unsafe {
            bind_recorded_table(
                host,
                &handles,
                pc,
                graphics,
                bind_host,
                heap,
                promoted.host_param,
                promoted.count,
                &promoted.entries,
                TableDescKind::Srv,
                RECORD_KIND_SRV,
            )
        };
    }
    for promoted in &binding.promoted_table_uavs {
        if promoted.table_slot != title_slot_u8 {
            continue;
        }
        // SAFETY: copies the recorded UAV descriptors of this live table into
        // the internal ring and binds the resulting table on `pc`.
        recorded_tables += unsafe {
            bind_recorded_table(
                host,
                &handles,
                pc,
                graphics,
                bind_host,
                heap,
                promoted.host_param,
                promoted.count,
                &promoted.entries,
                TableDescKind::Uav,
                RECORD_KIND_UAV,
            )
        };
    }
    for promoted in &binding.promoted_samplers {
        if promoted.table_slot != title_slot_u8 {
            continue;
        }
        let entries: Vec<(u32, u32)> = (0..promoted.count)
            .map(|i| (i, promoted.first_entry + i))
            .collect();
        // SAFETY: copies the recorded sampler descriptors of this live table
        // into the internal ring and binds the resulting table on `pc`.
        recorded_tables += unsafe {
            bind_recorded_table(
                host,
                &handles,
                pc,
                graphics,
                bind_host,
                heap,
                promoted.host_param,
                promoted.count,
                &entries,
                TableDescKind::Sampler,
                RECORD_KIND_SAMPLER,
            )
        };
    }

    check_device_removed("native_table_promoted", || {
        format!(
            "graphics={graphics} bind_host={bind_host} slot={title_slot} recorded_tables={recorded_tables} promoted_srvs={} promoted_uavs={} promoted_samplers={} host_root=0x{:x}",
            binding.promoted_table_srvs.len(),
            binding.promoted_table_uavs.len(),
            binding.promoted_samplers.len(),
            binding.host_root
        )
    });

    // Promoted static table CBVs/SRVs are root descriptors in the host root
    // signature and must be bound whenever the title binds their table.
    let mut promoted_cbv_count = 0u32;
    let mut promoted_srv_count = 0u32;
    let mut shift_updates: Vec<(u8, u32)> = Vec::new();
    for promoted in &binding.promoted_cbvs {
        if promoted.table_slot != title_slot_u8 {
            continue;
        }
        promoted_cbv_count += 1;
        let record = heap.and_then(|h| record_for_table_entry(h, promoted.entry));
        let va = record
            .filter(|record| record.kind == RECORD_KIND_CBV && record.aux_va != 0)
            .map_or(handles.zero_srv_gpu, |record| record.aux_va);
        if trace_mesh_hooks() && call_index <= 64 {
            logging::info(format_args!(
                "stage=native_promoted_cbv graphics={graphics} param={} entry={} va=0x{va:x} record={}",
                promoted.host_param,
                promoted.entry,
                record.is_some()
            ));
        }
        // SAFETY: live command list, valid root parameter and the record's
        // 256-byte-aligned host CBV VA (or the internal zero buffer).
        unsafe {
            plan_set_root_cbv(pc, graphics, bind_host, promoted.host_param, va);
        }
    }
    for promoted in &binding.promoted_srvs {
        if promoted.table_slot != title_slot_u8 {
            continue;
        }
        promoted_srv_count += 1;
        let needed = u64::from(promoted.max_bytes.max(16));
        let mut va = handles.zero_srv_gpu;
        let mut bias_dwords = 0u32;
        let record = heap.and_then(|h| record_for_table_entry(h, promoted.entry));
        if let Some(record) = record {
            if record.kind == RECORD_KIND_SRV
                && record.aux_va != 0
                && record.aux_va & 3 == 0
                && u64::from(record.aux_size) >= needed
            {
                let bias = record.aux_va & 15;
                va = record.aux_va - bias;
                bias_dwords = (bias >> 2) as u32;
            }
        }
        shift_updates.push((promoted.shift_index, bias_dwords));
        if trace_mesh_hooks() && call_index <= 64 {
            logging::info(format_args!(
                "stage=native_promoted_srv graphics={graphics} param={} entry={} va=0x{va:x} bias_dwords={bias_dwords} record={}",
                promoted.host_param, promoted.entry, record.is_some()
            ));
        }
        // SAFETY: live command list, valid root parameter and the record's
        // 16-byte-aligned host SRV VA (or the internal zero buffer).
        unsafe {
            plan_set_root_srv(pc, graphics, bind_host, promoted.host_param, va);
        }
    }
    if promoted_srv_count > 0 {
        if let Some(shifts_dword) = binding.promoted_srv_shifts_dword {
            let shifts = update_srv_shift_bits(pc, graphics, &shift_updates);
            // SAFETY: writes one dword of the host user-data root parameter.
            unsafe {
                plan_set_root_32bit_constant(pc, graphics, bind_host, 0, shifts, shifts_dword);
            }
        }
    }
    if trace_mesh_hooks() && call_index <= 64 && promoted_cbv_count + promoted_srv_count > 0 {
        logging::info(format_args!(
            "stage=native_root_table_promoted graphics={graphics} slot={title_slot} cbvs={promoted_cbv_count} srvs={promoted_srv_count} recorded_tables={recorded_tables} user_dwords={}",
            binding.user_dwords_total
        ));
    }
    check_device_removed("native_table_promoted_roots", || {
        format!(
            "graphics={graphics} bind_host={bind_host} slot={title_slot} promoted_cbvs={promoted_cbv_count} promoted_srvs={promoted_srv_count} shifts={}",
            shift_updates.len()
        )
    });

    if let Some(request) = resolved.table_list {
        // Table-list readers index the bound view heap by slot; materialize
        // each table entry's recorded descriptor at its title slot index so
        // `ResourceDescriptorHeap[slot]` sees a live view (or a null view when
        // the entry has no record).
        if let (Some(h), Some(base)) = (heap, request.base_slot) {
            if h.kind == 0 {
                let count = request.count.min(h.heap_count.saturating_sub(base));
                for offset in 0..count {
                    let record = record_for_table_entry(h, offset);
                    let dest_pc_cpu = h
                        .pc_cpu_start
                        .wrapping_add(u64::from(base + offset).saturating_mul(h.step));
                    let (src_cpu, kind) = match record {
                        Some(record)
                            if record.src_pc_cpu != 0
                                && record.src_pc_cpu != dest_pc_cpu
                                && (record.kind == RECORD_KIND_SRV
                                    || record.kind == RECORD_KIND_UAV) =>
                        {
                            (
                                record.src_pc_cpu,
                                if record.kind == RECORD_KIND_UAV {
                                    TableDescKind::Uav
                                } else {
                                    TableDescKind::Srv
                                },
                            )
                        }
                        _ => (
                            internal_null_cpu(&handles, &NullDescKind::Srv),
                            TableDescKind::Srv,
                        ),
                    };
                    // SAFETY: copies one descriptor between live view heaps
                    // of the same type.
                    unsafe {
                        copy_descriptors_simple(host, kind, dest_pc_cpu, src_cpu);
                    }
                }
            }
        }
        let list_key = (request.base_slot, request.count);
        let words = match request.base_slot {
            Some(base) => table_list_words(base, request.count),
            None => vec![0u32; request.count as usize],
        };
        // SAFETY: writes the slot list into the mapped table-list upload buffer.
        let value = match unsafe { write_table_list(&handles, &words, list_key) } {
            Some((_, value)) => {
                NATIVE_LIST_WRITES.fetch_add(1, Ordering::Relaxed);
                NATIVE_LIST_BYTES.fetch_add((words.len() * 4) as u64, Ordering::Relaxed);
                value
            }
            None => {
                NATIVE_LIST_OVERFLOW.fetch_add(1, Ordering::Relaxed);
                0
            }
        };
        for dword in &resolved.user_dwords {
            // SAFETY: writes one dword of the host user-data root parameter.
            unsafe {
                plan_set_root_32bit_constant(pc, graphics, bind_host, 0, value, *dword);
            }
        }
    } else if !resolved.user_dwords.is_empty() {
        for dword in &resolved.user_dwords {
            // SAFETY: clears the table offset when no list could be planned.
            unsafe {
                plan_set_root_32bit_constant(pc, graphics, bind_host, 0, 0, *dword);
            }
        }
    }

    check_device_removed("native_table_end", || {
        format!(
            "graphics={graphics} bind_host={bind_host} slot={title_slot} host_root=0x{:x}",
            binding.host_root
        )
    });
    if call_index.is_multiple_of(1024) {
        log_native_table_summary();
    }
    true
}

#[derive(Default)]
struct PlacedShadowCache {
    map: HashMap<(u64, u64), usize>,
    total_bytes: u64,
    capped: bool,
}

fn placed_shadow_cache() -> &'static Mutex<PlacedShadowCache> {
    static CACHE: OnceLock<Mutex<PlacedShadowCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(PlacedShadowCache::default()))
}

fn placed_shadow_refresh_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

// SAFETY: `resource` is a live upload buffer created by this module and the
// caller verified `source..source+len` is readable title memory.
unsafe fn refresh_shadow_bytes(resource: *mut c_void, source: u64, len: usize) -> bool {
    // SAFETY: refreshing the full buffer is the `offset = 0` case.
    unsafe { refresh_shadow_bytes_range(resource, 0, source, len) }
}

// SAFETY: `resource` is a live upload buffer created by this module and
// `offset..offset+len` lies inside its mapped size; the caller verified
// `source..source+len` is readable title memory.
unsafe fn refresh_shadow_bytes_range(
    resource: *mut c_void,
    offset: u64,
    source: u64,
    len: usize,
) -> bool {
    let Ok(offset) = usize::try_from(offset) else {
        return false;
    };
    if offset.checked_add(len).is_none() {
        return false;
    }
    // SAFETY: `resource` is a live upload buffer created by this module.
    let Some(data) = (unsafe { map_upload_write(resource) }) else {
        return false;
    };
    // SAFETY: caller verified `source..source+len` is readable title memory
    // and `offset..offset+len` lies inside the mapped upload resource.
    unsafe {
        ptr::copy_nonoverlapping(source as *const u8, data.add(offset), len);
        unmap_upload(resource);
    }
    true
}

// SAFETY: `host` is the live host state and `source..source+len` is verified
// readable before copying into an owned internal upload buffer.
unsafe fn placed_buffer_shadow(host: &HostState, source: u64, len: u64) -> Option<*mut c_void> {
    if len == 0 || len > MAX_PLACED_BUFFER_VIEW_BYTES || len > usize::MAX as u64 {
        return None;
    }
    let len_usize = len as usize;
    if !readable_range(source, len_usize) {
        return None;
    }
    let key = (source, len);
    let cached = {
        let cache = placed_shadow_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        cache.map.get(&key).copied()
    };
    let resource = if let Some(ptr) = cached {
        ptr as *mut c_void
    } else {
        // SAFETY: creates an owned upload buffer on the live host device.
        let created = unsafe {
            create_internal_buffer(
                host,
                len,
                true,
                false,
                mh_d3d12_raw::types::D3D12_RESOURCE_STATE_GENERIC_READ,
            )
        }?;
        let mut cache = placed_shadow_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let over_cap = cache.map.len() >= MAX_PLACED_SHADOW_ENTRIES
            || cache.total_bytes.saturating_add(len) > MAX_PLACED_SHADOW_BYTES;
        if over_cap {
            if !cache.capped {
                cache.capped = true;
                logging::warn(format_args!(
                    "stage=console_placed_view_shadow_capped cap_bytes={} used={} request={}",
                    MAX_PLACED_SHADOW_BYTES, cache.total_bytes, len
                ));
            }
            drop(cache);
            // SAFETY: this newly created resource is unreferenced.
            release_com_resource(created);
            return None;
        }
        if let Some(existing) = cache.map.get(&key).copied() {
            drop(cache);
            // SAFETY: unreferenced duplicate resource.
            release_com_resource(created);
            existing as *mut c_void
        } else {
            cache.total_bytes = cache.total_bytes.saturating_add(len);
            cache.map.insert(key, created as usize);
            created
        }
    };
    // Serialize Map/Unmap of shared shadow resources: the cached upload buffer
    // is keyed by (source, len) and may be refreshed by concurrent view
    // creations; D3D12 Map/Unmap is not thread-safe per resource.
    let _refresh = placed_shadow_refresh_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    // SAFETY: refreshes the cached upload buffer from verified readable title
    // memory.
    if !unsafe { refresh_shadow_bytes(resource, source, len_usize) } {
        return None;
    }
    Some(resource)
}

/// One live title-memory shadow upload buffer in `TitleShadowCache`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TitleShadowEntry {
    ptr: usize,
    va: u64,
    bytes: u64,
    last_use: u64,
}

/// Upload buffer evicted from the live cache but not yet released. Retired
/// buffers still count against the shadow budget and are released only after
/// all GPU queues are confirmed idle (`harvest_retired_title_shadows`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RetiredTitleShadow {
    ptr: usize,
    bytes: u64,
}

/// Outcome of a cache lookup/reservation attempt.
enum ShadowReserve {
    Hit(TitleShadowEntry),
    Reserved,
    Capped,
}

/// Bounded cache of upload buffers mirroring title CPU memory for GPU reads
/// (vertex/index buffers, CBV/SRV buffers and root CBV/SRV descriptors).
///
/// Budget invariant (always, including pending reservations and retired
/// buffers waiting for harvest):
/// `live_bytes + retired_bytes + pending_bytes <= MAX_TITLE_SHADOW_BYTES` and
/// `live_entries + retired_entries + pending_entries <= MAX_TITLE_SHADOW_ENTRIES`.
/// All methods here are plain bookkeeping with no COM calls so they are unit
/// testable; the caller creates/releases COM resources outside the lock.
#[derive(Default)]
struct TitleShadowCache {
    map: HashMap<(u64, u64), TitleShadowEntry>,
    live_bytes: u64,
    retired: Vec<RetiredTitleShadow>,
    retired_bytes: u64,
    pending_bytes: u64,
    pending_entries: usize,
    tick: u64,
}

impl TitleShadowCache {
    fn lookup(&mut self, key: (u64, u64)) -> Option<TitleShadowEntry> {
        let next = self.tick.wrapping_add(1);
        if let Some(entry) = self.map.get_mut(&key) {
            entry.last_use = next;
            self.tick = next;
            Some(*entry)
        } else {
            None
        }
    }

    fn within_budget(&self, add_bytes: u64, add_entries: usize) -> bool {
        self.live_bytes
            .saturating_add(self.retired_bytes)
            .saturating_add(self.pending_bytes)
            .saturating_add(add_bytes)
            <= MAX_TITLE_SHADOW_BYTES
            && self
                .map
                .len()
                .saturating_add(self.retired.len())
                .saturating_add(self.pending_entries)
                .saturating_add(add_entries)
                <= MAX_TITLE_SHADOW_ENTRIES
    }

    fn lru_victim_key(&self) -> Option<(u64, u64)> {
        self.map
            .iter()
            .min_by_key(|(&key, entry)| (entry.last_use, key))
            .map(|(&key, _)| key)
    }

    fn reserve_or_hit(&mut self, key: (u64, u64), bytes: u64) -> ShadowReserve {
        if let Some(entry) = self.lookup(key) {
            return ShadowReserve::Hit(entry);
        }
        if bytes == 0 || bytes > MAX_TITLE_SHADOW_BYTES || MAX_TITLE_SHADOW_ENTRIES == 0 {
            return ShadowReserve::Capped;
        }
        if self.within_budget(bytes, 1) {
            self.pending_bytes = self.pending_bytes.saturating_add(bytes);
            self.pending_entries = self.pending_entries.saturating_add(1);
            return ShadowReserve::Reserved;
        }
        // Over budget: move least-recently-used live entries to `retired` so
        // the next idle harvest frees room for this key. Retired bytes still
        // count against the budget, so this call cannot reserve now.
        let target_live_bytes = MAX_TITLE_SHADOW_BYTES
            .saturating_sub(bytes)
            .saturating_sub(self.pending_bytes);
        let target_live_entries = MAX_TITLE_SHADOW_ENTRIES
            .saturating_sub(1)
            .saturating_sub(self.pending_entries);
        while self.live_bytes > target_live_bytes || self.map.len() > target_live_entries {
            let Some(victim_key) = self.lru_victim_key() else {
                break;
            };
            let Some(victim) = self.map.remove(&victim_key) else {
                break;
            };
            self.live_bytes = self.live_bytes.saturating_sub(victim.bytes);
            self.retired_bytes = self.retired_bytes.saturating_add(victim.bytes);
            self.retired.push(RetiredTitleShadow {
                ptr: victim.ptr,
                bytes: victim.bytes,
            });
        }
        ShadowReserve::Capped
    }

    fn cancel_reservation(&mut self, bytes: u64) {
        self.pending_bytes = self.pending_bytes.saturating_sub(bytes);
        self.pending_entries = self.pending_entries.saturating_sub(1);
    }

    /// Commits a reservation created by `reserve_or_hit`. Returns `Ok` with
    /// the new entry, or `Err(existing)` if another thread inserted the same
    /// key while the COM buffer was being created.
    fn commit_reservation(
        &mut self,
        key: (u64, u64),
        bytes: u64,
        ptr: usize,
        va: u64,
    ) -> Result<TitleShadowEntry, TitleShadowEntry> {
        self.pending_bytes = self.pending_bytes.saturating_sub(bytes);
        self.pending_entries = self.pending_entries.saturating_sub(1);
        if let Some(entry) = self.lookup(key) {
            return Err(entry);
        }
        let next = self.tick.wrapping_add(1);
        self.tick = next;
        let entry = TitleShadowEntry {
            ptr,
            va,
            bytes,
            last_use: next,
        };
        self.live_bytes = self.live_bytes.saturating_add(bytes);
        self.map.insert(key, entry);
        Ok(entry)
    }

    /// Removes and returns every retired entry, subtracting its bytes from
    /// the retired accounting. The caller releases the COM resources after
    /// dropping the cache lock.
    fn take_retired(&mut self) -> Vec<RetiredTitleShadow> {
        let retired = std::mem::take(&mut self.retired);
        for entry in &retired {
            self.retired_bytes = self.retired_bytes.saturating_sub(entry.bytes);
        }
        retired
    }
}

fn title_shadow_cache() -> &'static Mutex<TitleShadowCache> {
    static CACHE: OnceLock<Mutex<TitleShadowCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(TitleShadowCache::default()))
}

pub(crate) fn has_retired_title_shadows() -> bool {
    let cache = title_shadow_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    !cache.retired.is_empty()
}

/// Diagnostic snapshot of the title shadow cache budget:
/// `(live_bytes, retired_bytes, pending_bytes, live, retired, pending)`.
pub(crate) fn title_shadow_budget_snapshot() -> (u64, u64, u64, usize, usize, usize) {
    let cache = title_shadow_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    (
        cache.live_bytes,
        cache.retired_bytes,
        cache.pending_bytes,
        cache.map.len(),
        cache.retired.len(),
        cache.pending_entries,
    )
}

/// Releases every retired title shadow buffer after the caller confirms all
/// GPU queues are idle.
pub(crate) unsafe fn harvest_retired_title_shadows() {
    // Serialize with in-flight Map/Unmap refreshes so no buffer can be
    // released while a shadow refresh could still reference it.
    let _refresh = placed_shadow_refresh_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let retired = {
        let mut cache = title_shadow_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        cache.take_retired()
    };
    for entry in retired {
        if entry.ptr != 0 {
            // SAFETY: `entry.ptr` is an upload buffer created by this module
            // and retired from the cache; all GPU queues are idle at harvest
            // so it is no longer referenced by any submit.
            release_com_resource(entry.ptr as *mut c_void);
        }
    }
}

/// Logs the first title-shadow cap rejection only.
fn log_title_shadow_capped(kind: &str, bytes: u64, cap: u64) {
    static LOGGED: AtomicBool = AtomicBool::new(false);
    if !LOGGED.swap(true, Ordering::Relaxed) {
        logging::warn(format_args!(
            "stage=title_shadow_capped kind={kind} bytes={bytes} cap={cap}"
        ));
    }
}

/// Maximum shadow length for a title buffer kind: CBVs stay within the
/// hardware 64 KiB CBV window, root SRVs use the short root window cap, and
/// other buffers use the per-entry cap.
fn title_shadow_kind_cap(kind: &str) -> u64 {
    if kind == "cbv" || kind == "root_cbv" {
        MAX_TITLE_CBV_SHADOW_BYTES
    } else if kind == "root_srv" {
        MAX_TITLE_ROOT_SRV_SHADOW_BYTES
    } else {
        MAX_TITLE_SHADOW_ENTRY_BYTES
    }
}

/// Shadow length for a root descriptor binding. Returns `(len, truncated)`.
/// `va_kind`: 0 = CBV (at most `cbv_cap`, rounded down to 256-byte CBV
/// granularity), 1 = SRV (at most `srv_cap`), 2 = UAV (never shadowed: the
/// GPU writes through the root view, so a CPU refresh would diverge).
fn title_root_shadow_len(
    va_kind: u32,
    remaining: u64,
    srv_cap: u64,
    cbv_cap: u64,
) -> Option<(u64, bool)> {
    match va_kind {
        0 => {
            let len = remaining.min(cbv_cap) & !255;
            (len != 0).then_some((len, false))
        }
        1 => {
            if remaining == 0 || srv_cap == 0 {
                return None;
            }
            let len = remaining.min(srv_cap);
            Some((len, remaining > srv_cap))
        }
        _ => None,
    }
}

/// Layout of a reusable root SRV shadow window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RootShadowWindow {
    resource_base: u64,
    resource_len: u64,
    delta: u64,
    copy_len: u64,
}

/// Pure layout math for a root SRV shadow window.
///
/// The window aligns down to `cap` (1 MiB) but never before the registered
/// backing base, and is sized to a fixed `2 * cap` extent (clamped to the
/// backing end) so every bind rotating inside the same 1 MiB block shares one
/// upload buffer and cache key `(resource_base, resource_len)`. The bound
/// root SRV gets `resource_base + delta`; only `copy_len` bytes starting at
/// the bound address are refreshed from title memory.
fn root_shadow_window(
    address: u64,
    backing_base: u64,
    backing_size: u64,
    cap: u64,
) -> Option<RootShadowWindow> {
    if address == 0 || backing_base == 0 || backing_size == 0 || cap == 0 {
        return None;
    }
    let backing_end = backing_base.checked_add(backing_size)?;
    if address < backing_base || address >= backing_end {
        return None;
    }
    let aligned = address - (address % cap);
    let resource_base = aligned.max(backing_base);
    let delta = address.checked_sub(resource_base)?;
    if delta >= cap {
        return None;
    }
    let remaining = backing_end.checked_sub(address)?;
    let copy_len = remaining.min(cap);
    let max_span = cap.checked_mul(2)?;
    let resource_len = backing_end.checked_sub(resource_base)?.min(max_span);
    if copy_len == 0 || delta.checked_add(copy_len)? > resource_len {
        return None;
    }
    Some(RootShadowWindow {
        resource_base,
        resource_len,
        delta,
        copy_len,
    })
}

struct TitleShadowLease {
    key: (u64, u64),
    resource: *mut c_void,
    gpu_va: u64,
}

// SAFETY: `host` holds the live host device; a new upload buffer is created
// only after the budget reserved its bytes and entry, and duplicates are
// released immediately while still unreferenced.
unsafe fn acquire_title_shadow_resource(
    host: &HostState,
    key: (u64, u64),
    bytes: u64,
    kind: &str,
) -> Option<TitleShadowLease> {
    let step = {
        let mut cache = title_shadow_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        cache.reserve_or_hit(key, bytes)
    };
    let (resource, gpu_va) = match step {
        ShadowReserve::Hit(entry) => (entry.ptr as *mut c_void, entry.va),
        ShadowReserve::Capped => {
            log_title_shadow_capped(kind, bytes, MAX_TITLE_SHADOW_BYTES);
            return None;
        }
        ShadowReserve::Reserved => {
            // SAFETY: creates an owned upload buffer on the live host device;
            // budget bytes/entry were reserved before this COM call.
            let created = match unsafe {
                create_internal_buffer(
                    host,
                    bytes,
                    true,
                    false,
                    mh_d3d12_raw::types::D3D12_RESOURCE_STATE_GENERIC_READ,
                )
            } {
                Some(created) => created,
                None => {
                    let mut cache = title_shadow_cache()
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    cache.cancel_reservation(bytes);
                    return None;
                }
            };
            // SAFETY: `created` is the live buffer just created above.
            let created_va = unsafe { resource_gpu_va(created) };
            if created_va == 0 {
                let mut cache = title_shadow_cache()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                cache.cancel_reservation(bytes);
                // This newly created resource is unreferenced.
                release_com_resource(created);
                return None;
            }
            let committed = {
                let mut cache = title_shadow_cache()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                cache.commit_reservation(key, bytes, created as usize, created_va)
            };
            match committed {
                Ok(entry) => (entry.ptr as *mut c_void, entry.va),
                Err(existing) => {
                    // Another thread inserted the same key while this buffer
                    // was being created; this duplicate was never bound.
                    release_com_resource(created);
                    (existing.ptr as *mut c_void, existing.va)
                }
            }
        }
    };
    Some(TitleShadowLease {
        key,
        resource,
        gpu_va,
    })
}

// SAFETY: `source..source+copy_len` must be readable title memory inside the
// cache window; only the requested subrange is refreshed and the lease is
// re-validated after serializing Map/Unmap so retired buffers cannot be
// released while in use.
unsafe fn shadow_title_range(
    host: &HostState,
    key: (u64, u64),
    resource_bytes: u64,
    kind: &str,
    source: u64,
    offset: u64,
    copy_len: u64,
) -> Option<u64> {
    let copy_usize = usize::try_from(copy_len).ok()?;
    if copy_usize == 0
        || copy_len > resource_bytes
        || offset.checked_add(copy_len)? > resource_bytes
    {
        return None;
    }
    if !readable_range(source, copy_usize) {
        return None;
    }
    for _ in 0..8 {
        // SAFETY: `host` is the live host device and the budget/caps were
        // validated by the caller before this acquisition.
        let lease = unsafe { acquire_title_shadow_resource(host, key, resource_bytes, kind) }?;
        // Serialize Map/Unmap of shared shadow resources: D3D12 Map/Unmap is
        // not thread-safe per resource and title memory is re-uploaded on
        // every bind so the GPU observes the latest CPU writes.
        let refresh = placed_shadow_refresh_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let still_live = {
            let cache = title_shadow_cache()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            cache
                .map
                .get(&lease.key)
                .is_some_and(|entry| entry.ptr == lease.resource as usize)
        };
        if !still_live {
            drop(refresh);
            continue;
        }
        // SAFETY: `lease.resource` is the live cached upload buffer for
        // `resource_bytes`, `offset..offset+copy_len` lies inside it and
        // `source..source+copy_len` was verified readable above. Retired
        // buffers cannot be released while `refresh` is held.
        if !unsafe {
            refresh_shadow_bytes_range(lease.resource, offset, source, copy_usize)
        } {
            return None;
        }
        return lease.gpu_va.checked_add(offset);
    }
    None
}

// SAFETY: `source..source+len` is verified readable title memory before any
// copy; cached upload buffers are owned by this module for process lifetime.
unsafe fn shadow_title_va(host: &HostState, source: u64, len: u64, kind: &str) -> Option<u64> {
    if source == 0 || len == 0 {
        return None;
    }
    let cap = title_shadow_kind_cap(kind);
    if len > cap || len > usize::MAX as u64 {
        log_title_shadow_capped(kind, len, cap);
        return None;
    }
    let len_usize = len as usize;
    let key = (source, len);
    // SAFETY: `source..source+len` names title memory; `shadow_title_range`
    // verifies process readability before copying.
    let gpu_va = unsafe { shadow_title_range(host, key, len, kind, source, 0, len) }?;
    if trace_mesh_hooks() {
        static DUMPED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        if DUMPED.fetch_add(1, Ordering::Relaxed) < 24 {
            let sample = len_usize.min(32);
            let mut bytes = [0u8; 32];
            // SAFETY: `source..source+len` was validated readable above and
            // `sample <= len`; `bytes` is a 32-byte local buffer.
            unsafe { ptr::copy_nonoverlapping(source as *const u8, bytes.as_mut_ptr(), sample) };
            let words: Vec<u32> = bytes[..sample]
                .as_chunks::<4>()
                .0
                .iter()
                .map(|c| u32::from_le_bytes(*c))
                .collect();
            logging::info(format_args!(
                "stage=title_shadow_sample kind={kind} source=0x{source:x} len={len} words={words:08x?}"
            ));
        }
    }
    Some(gpu_va)
}

/// Copies title-memory bytes into a bounded cached upload buffer and returns
/// the shadow buffer's host GPU virtual address.
///
/// Buffer views are capped at `MAX_TITLE_SHADOW_ENTRY_BYTES`, CBVs at
/// `MAX_TITLE_CBV_SHADOW_BYTES`; every bind refreshes the shadow from title
/// memory so repeated binds re-copy up to that cap.
/// # Safety
/// `source..source+len` must name title memory (CPU-readable in this process).
pub(crate) unsafe fn shadow_title_buffer_va(source: u64, len: u64, kind: &str) -> Option<u64> {
    if source == 0 || len == 0 {
        return None;
    }
    let host = host().ok()?;
    // SAFETY: caller contracts that `source..source+len` names title memory;
    // `shadow_title_va` verifies process readability before copying.
    unsafe { shadow_title_va(host, source, len, kind) }
}

/// Length that `shadow_root_va` would shadow for `address` at `va_kind`
/// (used for trace logging without repeating the capped warning).
pub(crate) fn title_va_shadow_span(address: u64, va_kind: u32) -> Option<u64> {
    let remaining = crate::mh_bridge::title_va_backing_remaining(address)?;
    if va_kind == 1 {
        if remaining == 0 || MAX_TITLE_ROOT_SRV_SHADOW_BYTES == 0 {
            return None;
        }
        Some(remaining.min(MAX_TITLE_ROOT_SRV_SHADOW_BYTES))
    } else {
        title_root_shadow_len(
            va_kind,
            remaining,
            MAX_TITLE_ROOT_SRV_SHADOW_BYTES,
            MAX_TITLE_CBV_SHADOW_BYTES,
        )
        .map(|(len, _)| len)
    }
}

/// Shadows the title-memory range backing a root CBV (kind 0) or SRV (kind 1)
/// into a cached host upload buffer. Root UAVs (kind 2) are never shadowed.
/// Root SRVs use a reusable 1 MiB-aligned window sized up to 2 MiB so binds
/// rotating through the same block share one upload buffer; only the bound
/// subrange is refreshed on each bind.
/// # Safety
/// `address` must be a title virtual address; the shadow range is derived
/// from its registered title backing and re-validated as readable before any
/// copy.
pub(crate) unsafe fn shadow_root_va(address: u64, va_kind: u32) -> Option<u64> {
    if address == 0 || va_kind > 1 {
        return None;
    }
    let host = host().ok()?;
    if va_kind == 0 {
        let remaining = crate::mh_bridge::title_va_backing_remaining(address)?;
        let (len, _truncated) = title_root_shadow_len(
            0,
            remaining,
            MAX_TITLE_ROOT_SRV_SHADOW_BYTES,
            MAX_TITLE_CBV_SHADOW_BYTES,
        )?;
        // SAFETY: `address..address+len` lies inside the registered backing
        // and `shadow_title_va` verifies readability before copying.
        return unsafe { shadow_title_va(host, address, len, "root_cbv") };
    }
    // `title_va_backing` returns the covering backing's base/size and retains
    // a temporary COM reference; only the numeric bounds are needed here.
    let info = crate::mh_bridge::title_va_backing(address)?;
    let backing_base = info.title_va;
    let backing_size = info.size;
    // SAFETY: `title_va_backing` retained one COM reference on the live
    // resource in `info.resource`; balance it now.
    release_com_resource(info.resource);
    let remaining = backing_base
        .checked_add(backing_size)?
        .checked_sub(address)?;
    if remaining > MAX_TITLE_ROOT_SRV_SHADOW_BYTES {
        static LOGGED: AtomicBool = AtomicBool::new(false);
        if !LOGGED.swap(true, Ordering::Relaxed) {
            logging::warn(format_args!(
                "stage=title_shadow_root_srv_capped address=0x{address:x} remaining={remaining} cap={MAX_TITLE_ROOT_SRV_SHADOW_BYTES}"
            ));
        }
    }
    let window = root_shadow_window(
        address,
        backing_base,
        backing_size,
        MAX_TITLE_ROOT_SRV_SHADOW_BYTES,
    )?;
    let key = (window.resource_base, window.resource_len);
    // SAFETY: `address..address+window.copy_len` lies inside the registered
    // title backing; `shadow_title_range` verifies readability and refreshes
    // only the bound subrange of the shared window upload buffer.
    unsafe {
        shadow_title_range(
            host,
            key,
            window.resource_len,
            "root_srv",
            address,
            window.delta,
            window.copy_len,
        )
    }
}

/// Logs a view description whose dimension, mip or array range disagrees with
/// the host resource's description (a PC `Create*View` violation that can
/// remove the device). Bounded diagnostic; does not alter the view.
fn log_view_resource_shape_mismatch(
    op: &str,
    resource: &mh_d3d12_raw::types::D3D12ResourceDesc,
    unordered: bool,
    words: &[u32; 10],
) {
    let dim = words[1];
    let depth = u32::from(resource.depth_or_array_size).max(1);
    let mips = u32::from(resource.mip_levels).max(1);
    let mismatch = if unordered {
        match dim {
            2 | 4 => words[2] >= mips,
            3 | 5 => {
                let first = words[3];
                let array_size = words[4];
                words[2] >= mips
                    || first >= depth
                    || (array_size > 0 && array_size > depth.saturating_sub(first))
            }
            8 => {
                let slice = depth >> words[2].min(31);
                words[2] >= mips || words[3] >= slice.max(1)
            }
            _ => false,
        }
    } else {
        let first_mip = words[4];
        let mip_levels = words[5];
        let mips_bad = first_mip >= mips || (mip_levels > 0 && mip_levels > mips - first_mip);
        match dim {
            // Texture2D on an array resource has no valid PC view.
            4 => mips_bad || (resource.dimension == 3 && depth > 1),
            // Texture1D / Texture2D / Texture3D.
            2 | 8 => mips_bad,
            // Texture1DArray / Texture2DArray.
            3 | 5 => {
                let first = words[6];
                let array_size = words[7];
                mips_bad
                    || first >= depth
                    || (array_size > 0 && array_size > depth.saturating_sub(first))
            }
            _ => false,
        }
    };
    if !mismatch {
        return;
    }
    static LOGGED: AtomicU64 = AtomicU64::new(0);
    if LOGGED.fetch_add(1, Ordering::Relaxed) < 16 {
        logging::warn(format_args!(
            "stage=view_resource_shape_mismatch op={op} unordered={unordered} view_dim={dim} res_dim={} w={} h={} depth={depth} mip={mips} fmt={} view_words={words:08x?}",
            resource.dimension, resource.width, resource.height, resource.format
        ));
    }
}

// SAFETY: `host` holds the live device/original vtable, `device` is the live
// host device and `desc_words`/`dest_cpu` come from validated console descriptions.
unsafe fn create_placed_view_descriptor(
    host: &HostState,
    device: *mut c_void,
    unordered: bool,
    mut resource: *mut c_void,
    desc_words: &[u32; 10],
    dest_cpu: u64,
) {
    atole_mh::notify_descriptor_mutated();
    crate::api_stats::bump(if unordered {
        &crate::api_stats::CREATE_UAV
    } else {
        &crate::api_stats::CREATE_SRV
    });
    record_dsv_dimensions(dest_cpu, None);
    let mut aligned = AlignedViewDescWords(*desc_words);
    if resource.is_null() {
        aligned = if unordered {
            AlignedViewDescWords(NULL_UAV_DESC.0)
        } else {
            AlignedViewDescWords(NULL_SRV_DESC.0)
        };
    } else {
        // SAFETY: `resource` is a live `ID3D12Resource*`.
        if let Some(res_desc) = unsafe { query_resource_desc(resource) } {
            log_view_resource_shape_mismatch(
                if unordered { "placed_uav" } else { "placed_srv" },
                &res_desc,
                unordered,
                &aligned.0,
            );
        }
    }
    check_device_removed(if unordered { "placed_uav_pre" } else { "placed_srv_pre" }, || {
        format!(
            "resource_null={} dest=0x{dest_cpu:x} desc={:08x?} after_shape_mismatch_check",
            resource.is_null(),
            aligned.0
        )
    });
    if unordered && !resource.is_null() {
        // SAFETY: `resource` is a live `ID3D12Resource*`.
        if let Some(res_desc) = unsafe { query_resource_desc(resource) } {
            let refused = current_target_format_refused_flags();
            let (ok, new_fmt) = uav_resource_compatible(
                res_desc.flags,
                res_desc.format,
                aligned.0[0],
                refused,
            );
            if ok {
                aligned.0[0] = new_fmt;
            } else {
                static LOGGED: AtomicBool = AtomicBool::new(false);
                if !LOGGED.swap(true, Ordering::Relaxed) {
                    logging::warn(format_args!(
                        "stage=placed_uav_view_incompatible_nulled res_fmt={} res_flags=0x{:x} view_fmt={}",
                        res_desc.format, res_desc.flags, aligned.0[0]
                    ));
                }
                resource = ptr::null_mut();
                aligned = AlignedViewDescWords(NULL_UAV_DESC.0);
            }
        }
    } else if !unordered && !resource.is_null() {
        // SAFETY: `resource` is a live `ID3D12Resource*`.
        if let Some(res_desc) = unsafe { query_resource_desc(resource) } {
            let refused = current_target_format_refused_flags();
            let (ok, new_fmt) = srv_resource_compatible(
                res_desc.flags,
                res_desc.format,
                aligned.0[0],
                refused,
            );
            if ok {
                aligned.0[0] = new_fmt;
            } else {
                static LOGGED: AtomicBool = AtomicBool::new(false);
                if !LOGGED.swap(true, Ordering::Relaxed) {
                    logging::warn(format_args!(
                        "stage=placed_srv_view_incompatible_nulled res_fmt={} res_flags=0x{:x} view_fmt={}",
                        res_desc.format, res_desc.flags, aligned.0[0]
                    ));
                }
                resource = ptr::null_mut();
                aligned = AlignedViewDescWords(NULL_SRV_DESC.0);
            }
        }
    }
    if unordered {
        // SAFETY: original_vtable[19] is the real CreateUnorderedAccessView.
        let create: unsafe extern "system" fn(
            *mut c_void,
            *mut c_void,
            *mut c_void,
            *const c_void,
            u64,
        ) = unsafe { std::mem::transmute(host.original_vtable[SLOT_CREATE_UNORDERED_ACCESS_VIEW]) };
        // SAFETY: valid PC resource (or null), 8-byte aligned 40-byte PC UAV
        // desc, and live dest.
        unsafe {
            create(
                device,
                resource,
                ptr::null_mut(),
                aligned.0.as_ptr().cast::<c_void>(),
                dest_cpu,
            );
        }
        check_device_removed("placed_uav", || {
            format!(
                "resource_null={} dest=0x{dest_cpu:x} desc={:08x?}",
                resource.is_null(),
                aligned.0
            )
        });
    } else {
        // SAFETY: original_vtable[18] is the real CreateShaderResourceView.
        let create: unsafe extern "system" fn(*mut c_void, *mut c_void, *const c_void, u64) =
            unsafe { std::mem::transmute(host.original_vtable[SLOT_CREATE_SHADER_RESOURCE_VIEW]) };
        // SAFETY: valid PC resource (or null), 8-byte aligned 40-byte PC SRV
        // desc, and live dest.
        unsafe {
            create(
                device,
                resource,
                aligned.0.as_ptr().cast::<c_void>(),
                dest_cpu,
            );
        }
        check_device_removed("placed_srv", || {
            let resource_desc = if resource.is_null() {
                "null".to_owned()
            } else {
                // SAFETY: `resource` is the live resource passed to the view.
                unsafe { query_resource_desc(resource) }
                    .map(|d| format!(
                        "fmt={} dim={} w={} h={} depth={} mips={} flags=0x{:x}",
                        d.format, d.dimension, d.width, d.height, d.depth_or_array_size, d.mip_levels, d.flags
                    ))
                    .unwrap_or_else(|| "unknown".to_owned())
            };
            format!(
                "resource_null={} dest=0x{dest_cpu:x} desc={:08x?} res=({resource_desc})",
                resource.is_null(),
                aligned.0
            )
        });
    }
}

enum PlacedViewOutcome {
    BoundBuffer,
    NullBuffer,
    BoundTexture,
    NullTexture,
}

// SAFETY: `host` holds live host/internal state; optional raw word slices are
// range-checked before parsing and handles are validated before use.
unsafe fn handle_placed_view(
    host: &HostState,
    device: *mut c_void,
    unordered: bool,
    resource_raw: Option<&[u32; 14]>,
    view_raw: Option<&[u32; 16]>,
    handle: u64,
) {
    let total = PLACED_VIEW_CALLS.fetch_add(1, Ordering::Relaxed) + 1;
    let specific = if unordered {
        PLACED_UAV_CALLS.fetch_add(1, Ordering::Relaxed)
    } else {
        PLACED_SRV_CALLS.fetch_add(1, Ordering::Relaxed)
    };
    let (Some(resource_words), Some(view_words)) = (resource_raw, view_raw) else {
        return;
    };
    if handle == 0 {
        return;
    }
    let Some(dest_cpu) = crate::console_heap::translate_cpu_handle_checked(handle) else {
        static LOGGED: AtomicBool = AtomicBool::new(false);
        if !LOGGED.swap(true, Ordering::Relaxed) {
            logging::warn(format_args!(
                "stage=console_placed_view_unmapped kind={} handle=0x{handle:x}",
                if unordered { "uav" } else { "srv" }
            ));
        }
        if unordered {
            PLACED_UAV_NULL.fetch_add(1, Ordering::Relaxed);
        } else {
            PLACED_SRV_NULL.fetch_add(1, Ordering::Relaxed);
        }
        return;
    };
    if !crate::console_heap::is_valid_pc_cpu_handle(dest_cpu) {
        static LOGGED: AtomicBool = AtomicBool::new(false);
        if !LOGGED.swap(true, Ordering::Relaxed) {
            logging::warn(format_args!(
                "stage=console_placed_view_dest_invalid kind={} handle=0x{handle:x} dest=0x{dest_cpu:x}",
                if unordered { "uav" } else { "srv" }
            ));
        }
        if unordered {
            PLACED_UAV_NULL.fetch_add(1, Ordering::Relaxed);
        } else {
            PLACED_SRV_NULL.fetch_add(1, Ordering::Relaxed);
        }
        return;
    }
    let normalized = normalize_placed_view_desc(unordered, view_words);
    let mut desc_words = [0u32; 10];
    desc_words.copy_from_slice(&normalized[..10]);
    desc_words = pc_placed_desc_words(desc_words);
    let is_buffer = resource_words[0] == 1;
    let trace_address = if is_buffer {
        0
    } else {
        u64::from(normalized[10]) | u64::from(normalized[11]) << 32
    };
    let mut record_aux_va = 0u64;
    let mut record_aux_size = 0u32;
    let outcome = if is_buffer {
        let _ = PLACED_BUFFER_CALLS.fetch_add(1, Ordering::Relaxed);
        let fields = placed_buffer_fields(unordered, &desc_words);
        let base = u64::from(normalized[10]) | u64::from(normalized[11]) << 32;
        let width = u64::from(resource_words[4]) | u64::from(resource_words[5]) << 32;
        let element = fields.element_bytes;
        let mut first = fields.first_element;
        let mut num = fields.num_elements;
        let mut valid = element > 0;
        if valid && width > 0 {
            let start = match first.checked_mul(element) {
                Some(start) if start < width => start,
                _ => {
                    valid = false;
                    0
                }
            };
            if valid {
                let available = (width - start) / element;
                if num == 0 || u64::from(num) > available {
                    num = available.min(u64::from(u32::MAX)) as u32;
                }
                if num == 0 {
                    valid = false;
                }
            }
        } else if width == 0 && (num == 0 || element == 0) {
            valid = false;
        }
        let mut shadow = None;
        if valid {
            if let Some(offset) = first.checked_mul(element) {
                if let Some(source) = base.checked_add(offset) {
                    if let Some(len) = u64::from(num).checked_mul(element) {
                        if readable_range(source, len.min(usize::MAX as u64) as usize) {
                            // SAFETY: range was checked readable; creates or
                            // refreshes a bounded cached upload shadow buffer.
                            shadow = unsafe { placed_buffer_shadow(host, source, len) };
                            if shadow.is_some() {
                                // Rebase the copied bytes at the start of the
                                // shadow buffer: view the whole shadow range
                                // with FirstElement 0.
                                first = 0;
                            }
                        }
                    }
                }
            }
        }
        if unordered {
            write_placed_buffer_range(true, &mut desc_words, first, num);
        } else {
            write_placed_buffer_range(false, &mut desc_words, first, num);
        }
        if let Some(resource) = shadow {
            // SAFETY: shadow is a live upload buffer covering the view bytes.
            record_aux_va = unsafe { resource_gpu_va(resource) };
            record_aux_size = u64::from(num)
                .saturating_mul(element)
                .min(u64::from(u32::MAX)) as u32;
            unsafe {
                create_placed_view_descriptor(
                    host,
                    device,
                    unordered,
                    resource,
                    &desc_words,
                    dest_cpu,
                );
            }
            if unordered {
                PLACED_UAV_BOUND.fetch_add(1, Ordering::Relaxed);
            } else {
                PLACED_SRV_BOUND.fetch_add(1, Ordering::Relaxed);
            }
            PlacedViewOutcome::BoundBuffer
        } else {
            // SAFETY: null-resource descriptor with the same description.
            unsafe {
                create_placed_view_descriptor(
                    host,
                    device,
                    unordered,
                    ptr::null_mut(),
                    &desc_words,
                    dest_cpu,
                );
            }
            if unordered {
                PLACED_UAV_NULL.fetch_add(1, Ordering::Relaxed);
            } else {
                PLACED_SRV_NULL.fetch_add(1, Ordering::Relaxed);
            }
            PlacedViewOutcome::NullBuffer
        }
    } else {
        let _ = PLACED_TEXTURE_CALLS.fetch_add(1, Ordering::Relaxed);
        let address = u64::from(normalized[10]) | u64::from(normalized[11]) << 32;
        let backing = crate::mh_bridge::title_va_backing(address).filter(|backing| {
            backing.dimension != mh_d3d12_raw::types::D3D12_RESOURCE_DIMENSION_BUFFER
        });
        if let Some(backing) = backing {
            if desc_words[0] == 0 {
                desc_words[0] = pc_format(resource_words[8]);
            }
            // SAFETY: backing.resource carries the owning reference returned
            // by `title_va_backing`; it stays alive across the view creation
            // call and is released right below.
            unsafe {
                create_placed_view_descriptor(
                    host,
                    device,
                    unordered,
                    backing.resource,
                    &desc_words,
                    dest_cpu,
                );
            }
            release_com_resource(backing.resource);
            if unordered {
                PLACED_UAV_BOUND.fetch_add(1, Ordering::Relaxed);
            } else {
                PLACED_SRV_BOUND.fetch_add(1, Ordering::Relaxed);
            }
            PlacedViewOutcome::BoundTexture
        } else {
            let mut shadow_bound = false;
            if !unordered && address != 0 {
                if desc_words[0] == 0 {
                    desc_words[0] = pc_format(resource_words[8]);
                }
                if let Some(shape) = crate::hle::xg::placed_texture_shape(resource_words) {
                    if crate::hle::xg::placed_texture_view_fits(
                        &shape,
                        desc_words[1],
                        &desc_words,
                    ) {
                        // SAFETY: `host` holds the live device/original vtable,
                        // `resource_words`/`shape` match the title texture at
                        // `address`, and the range is checked readable inside.
                        let shadow = unsafe {
                            ensure_placed_texture_shadow(
                                host,
                                address,
                                resource_words,
                                &shape,
                            )
                        };
                        if let Some(resource) = shadow {
                            // SAFETY: `resource` is the cached live host texture
                            // created for this title texture and `desc_words` was
                            // validated against its shape above.
                            unsafe {
                                create_placed_view_descriptor(
                                    host,
                                    device,
                                    unordered,
                                    resource,
                                    &desc_words,
                                    dest_cpu,
                                );
                            }
                            PLACED_SRV_BOUND.fetch_add(1, Ordering::Relaxed);
                            if trace_mesh_hooks() {
                                static SHADOW_LOGGED: std::sync::atomic::AtomicU32 =
                                    std::sync::atomic::AtomicU32::new(0);
                                if SHADOW_LOGGED.fetch_add(1, Ordering::Relaxed) < 16 {
                                    logging::info(format_args!(
                                        "stage=console_placed_view_shadow address=0x{address:x} dim={} fmt={} result=bound source=title_memory bytes={} mips={} slices={}",
                                        resource_words[0],
                                        resource_words[8],
                                        shape.plane_bytes,
                                        shape.mips,
                                        shape.slices
                                    ));
                                }
                            }
                            shadow_bound = true;
                        }
                    }
                }
            }
            if shadow_bound {
                PlacedViewOutcome::BoundTexture
            } else {
                if address != 0 {
                    let pending = PendingPlacedTextureView {
                        address,
                        unordered,
                        resource_words: *resource_words,
                        normalized,
                        handle,
                        dest_cpu,
                    };
                    let stored = {
                        let mut queue = pending_placed_texture_views()
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        enqueue_pending_placed_texture_view(
                            &mut queue,
                            pending,
                            MAX_PENDING_PLACED_TEXTURE_VIEWS,
                        )
                    };
                    if !stored {
                        static LOGGED_CAP: AtomicBool = AtomicBool::new(false);
                        if !LOGGED_CAP.swap(true, Ordering::Relaxed) {
                            logging::warn(format_args!(
                                "stage=console_placed_texture_view_pending_capped cap={}",
                                MAX_PENDING_PLACED_TEXTURE_VIEWS
                            ));
                        }
                    }
                    if trace_mesh_hooks() && stored {
                        static PENDING_LOGGED: std::sync::atomic::AtomicU32 =
                            std::sync::atomic::AtomicU32::new(0);
                        if PENDING_LOGGED.fetch_add(1, Ordering::Relaxed) < 16 {
                            logging::info(format_args!(
                                "stage=console_placed_view_pending address=0x{address:x} dim={} fmt={} dest=0x{dest_cpu:x}",
                                resource_words[0], resource_words[8]
                            ));
                        }
                    }
                }
                if desc_words[0] == 0 {
                    desc_words[0] = pc_format(resource_words[8]);
                }
                // SAFETY: null-resource descriptor with the same description.
                unsafe {
                    create_placed_view_descriptor(
                        host,
                        device,
                        unordered,
                        ptr::null_mut(),
                        &desc_words,
                        dest_cpu,
                    );
                }
                if unordered {
                    PLACED_UAV_NULL.fetch_add(1, Ordering::Relaxed);
                } else {
                    PLACED_SRV_NULL.fetch_add(1, Ordering::Relaxed);
                }
                PlacedViewOutcome::NullTexture
            }
        }
    };
    register_descriptor_record(
        handle,
        dest_cpu,
        HostRecord {
            kind: if unordered {
                RECORD_KIND_UAV
            } else {
                RECORD_KIND_SRV
            },
            src_pc_cpu: dest_cpu,
            aux_va: record_aux_va,
            aux_size: record_aux_size,
        },
    );
    if trace_mesh_hooks() && specific < 8 {
        let (result, resource_kind) = match outcome {
            PlacedViewOutcome::BoundBuffer => ("bound", "buffer"),
            PlacedViewOutcome::NullBuffer => ("null", "buffer"),
            PlacedViewOutcome::BoundTexture => ("bound", "texture"),
            PlacedViewOutcome::NullTexture => ("null", "texture"),
        };
        logging::info(format_args!(
            "stage=console_placed_view kind={} resource={} result={} handle=0x{handle:x} dest=0x{dest_cpu:x} address=0x{trace_address:x} dim={} fmt={}",
            if unordered { "uav" } else { "srv" },
            resource_kind,
            result,
            resource_words[0],
            resource_words[8]
        ));
    }
    if total.is_multiple_of(1024) {
        log_placed_summary();
    }
}

/// Replays placed texture views that were deferred because their title
/// backing was registered after the view was created. Serialized by a
/// dedicated lock; the pending queue lock is never held across backing
/// lookups or descriptor creation.
// SAFETY: `host` holds the live host device/original vtable and `device` is
// the live PC `ID3D12Device*`; `title_va` is the base title address of the
// non-buffer resource just registered by `register_title_va_backing`.
unsafe fn replay_pending_placed_texture_views(
    host: &HostState,
    device: *mut c_void,
    title_va: u64,
    dimension: u32,
) {
    let _serial = placed_texture_replay_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let pending = {
        let mut queue = pending_placed_texture_views()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *queue)
    };
    if pending.is_empty() {
        return;
    }
    let mut keep = Vec::new();
    for entry in pending {
        if !placed_texture_backing_matches(entry.address, title_va, dimension) {
            keep.push(entry);
            continue;
        }
        if crate::console_heap::translate_cpu_handle_checked(entry.handle) != Some(entry.dest_cpu)
            || !crate::console_heap::is_valid_pc_cpu_handle(entry.dest_cpu)
        {
            // The destination descriptor slot was repurposed or unmapped
            // while pending; dropping avoids clobbering the new owner.
            continue;
        }
        let Some(backing) = crate::mh_bridge::title_va_backing(entry.address) else {
            // Another backing in this range may still register later.
            keep.push(entry);
            continue;
        };
        if backing.dimension == mh_d3d12_raw::types::D3D12_RESOURCE_DIMENSION_BUFFER {
            // A buffer can never back a placed texture view.
            release_com_resource(backing.resource);
            continue;
        }
        let mut desc_words = [0u32; 10];
        desc_words.copy_from_slice(&entry.normalized[..10]);
        desc_words = pc_placed_desc_words(desc_words);
        if desc_words[0] == 0 {
            desc_words[0] = pc_format(entry.resource_words[8]);
        }
        // SAFETY: `backing.resource` is the live host resource behind the
        // owning reference returned by `title_va_backing`, `device` is the
        // live PC device and `dest_cpu` was validated as a live PC CPU
        // descriptor handle above. The reference is released right below.
        unsafe {
            create_placed_view_descriptor(
                host,
                device,
                entry.unordered,
                backing.resource,
                &desc_words,
                entry.dest_cpu,
            );
        }
        release_com_resource(backing.resource);
        register_descriptor_record(
            entry.handle,
            entry.dest_cpu,
            HostRecord {
                kind: if entry.unordered {
                    RECORD_KIND_UAV
                } else {
                    RECORD_KIND_SRV
                },
                src_pc_cpu: entry.dest_cpu,
                aux_va: 0,
                aux_size: 0,
            },
        );
        let replayed = PLACED_TEXTURE_REPLAYED.fetch_add(1, Ordering::Relaxed) + 1;
        if trace_mesh_hooks() && replayed <= 8 {
            logging::info(format_args!(
                "stage=console_placed_view_replay address=0x{:x} kind={} dest=0x{:x} result=bound",
                entry.address,
                if entry.unordered { "uav" } else { "srv" },
                entry.dest_cpu
            ));
        }
    }
    if !keep.is_empty() {
        let mut queue = pending_placed_texture_views()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        restore_pending_placed_texture_views(&mut queue, keep, MAX_PENDING_PLACED_TEXTURE_VIEWS);
    }
}

// SAFETY: `host` holds live host/internal state; optional sampler words are
// range-checked before reading and the descriptor handle is validated before use.
unsafe fn handle_sampler_x(
    host: &HostState,
    device: *mut c_void,
    words: Option<&[u32; 27]>,
    handle: u64,
) {
    let calls = SAMPLER_X_CALLS.fetch_add(1, Ordering::Relaxed) + 1;
    let Some(words) = words else {
        return;
    };
    if handle == 0 {
        return;
    }
    let Some(dest_cpu) = crate::console_heap::translate_cpu_handle_checked(handle) else {
        SAMPLER_X_UNMAPPED.fetch_add(1, Ordering::Relaxed);
        static LOGGED: AtomicBool = AtomicBool::new(false);
        if !LOGGED.swap(true, Ordering::Relaxed) {
            logging::warn(format_args!("stage=sampler_x_unmapped handle=0x{handle:x}"));
        }
        return;
    };
    if !crate::console_heap::is_valid_pc_cpu_handle(dest_cpu) {
        SAMPLER_X_UNMAPPED.fetch_add(1, Ordering::Relaxed);
        static LOGGED_DEST: AtomicBool = AtomicBool::new(false);
        if !LOGGED_DEST.swap(true, Ordering::Relaxed) {
            logging::warn(format_args!(
                "stage=sampler_x_invalid_dest handle=0x{handle:x} dest=0x{dest_cpu:x}"
            ));
        }
        return;
    }
    let desc = console_sampler_desc(words);
    // SAFETY: original_vtable[22] is the real CreateSampler.
    let create: unsafe extern "system" fn(*mut c_void, *const c_void, u64) =
        unsafe { std::mem::transmute(host.original_vtable[SLOT_CREATE_SAMPLER]) };
    // SAFETY: valid 52-byte PC sampler description and live dest descriptor.
    unsafe {
        create(
            device,
            (&desc as *const SamplerDesc).cast::<c_void>(),
            dest_cpu,
        );
    }
    register_descriptor_record(
        handle,
        dest_cpu,
        HostRecord {
            kind: RECORD_KIND_SAMPLER,
            src_pc_cpu: dest_cpu,
            aux_va: 0,
            aux_size: 0,
        },
    );
    let bound = SAMPLER_X_BOUND.fetch_add(1, Ordering::Relaxed) + 1;
    if trace_mesh_hooks() && bound <= 8 {
        logging::info(format_args!(
            "stage=sampler_x handle=0x{handle:x} dest=0x{dest_cpu:x} result=bound filter=0x{:x} max_aniso={}",
            desc.filter, desc.max_anisotropy
        ));
    }
    if calls.is_multiple_of(1024) {
        logging::info(format_args!(
            "stage=sampler_x_summary calls={} bound={} unmapped={}",
            calls,
            SAMPLER_X_BOUND.load(Ordering::Relaxed),
            SAMPLER_X_UNMAPPED.load(Ordering::Relaxed),
        ));
    }
}

fn create_root_signature_for_stages(
    host: &HostState,
    stages: &[(&HostShader, u32)],
    is_compute: bool,
) -> Result<ComPtr<ID3D12RootSignature>, String> {
    let mesh_shaders = host.probe.mesh_shader_tier != 0;
    let mut plan = build_root_signature_plan(stages, is_compute, mesh_shaders)?;
    match create_root_signature_from_plan(host, &plan) {
        Ok(root) => Ok(root),
        Err(err) if !host.probe.supports_sm66 => {
            // Harness without the Agility SDK export loads the OS D3D12
            // (SM 6.5), which rejects the SM 6.6 dynamic-resource flags.
            // Retry without them so synthetic tests still validate the plan.
            const HEAP_FLAGS: u32 = D3D12_ROOT_SIGNATURE_FLAG_CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED
                | D3D12_ROOT_SIGNATURE_FLAG_SAMPLER_HEAP_DIRECTLY_INDEXED;
            if plan.flags & HEAP_FLAGS == 0 {
                return Err(err);
            }
            plan.flags &= !HEAP_FLAGS;
            create_root_signature_from_plan(host, &plan).map_err(|retry| format!("{err}; retry: {retry}"))
        }
        Err(err) => Err(err),
    }
}

// ---------------------------------------------------------------------------
// Logging helpers
// ---------------------------------------------------------------------------

fn sanitize_reason(text: &str) -> String {
    let mut out = String::with_capacity(text.len().min(120));
    for ch in text.chars() {
        if out.len() >= 120 {
            break;
        }
        let ch = if ch.is_ascii_alphanumeric()
            || matches!(ch, '_' | '-' | '.' | ':' | '(' | ')' | ',' | '+' | '[' | ']' | '/' | '\'')
        {
            ch
        } else {
            '_'
        };
        out.push(ch);
    }
    if out.is_empty() {
        "unknown".to_owned()
    } else {
        out
    }
}

fn log_summary(host: &HostState) {
    let counters = {
        let runtime = host.runtime.lock().unwrap_or_else(|e| e.into_inner());
        runtime.counters
    };
    logging::info(format_args!(
        "stage=shaders_summary translated={} replaced={} guarded={} miss={} cached={} cache_store_failures={}",
        counters.translated,
        counters.replaced,
        counters.guarded,
        counters.miss,
        counters.cached,
        counters.cache_store_failures,
    ));
    log_heap_vram_summary(host.probe.adapter.adapter_luid);
}

fn log_pso_failure_and_summary(
    host: &HostState,
    hash_hex: &str,
    stage_name: &str,
    hr: HRESULT,
    cause: &str,
) {
    let count = {
        let mut runtime = host.runtime.lock().unwrap_or_else(|e| e.into_inner());
        runtime.counters.pso_failed += 1;
        runtime.counters.pso_failed
    };
    logging::warn(format_args!(
        "stage=pso_failed hash={hash_hex} stage={stage_name} hr=0x{:08x} cause=\"{}\" count={count}",
        hr as u32,
        sanitize_reason(cause),
    ));
    log_summary(host);
}

static TRACE_DEVICE_REMOVAL: OnceLock<bool> = OnceLock::new();
static REMOVAL_TRACE_LOGGED: AtomicBool = AtomicBool::new(false);

pub(crate) fn trace_device_removal_enabled() -> bool {
    *TRACE_DEVICE_REMOVAL.get_or_init(|| {
        std::env::var_os("ATOLE_TRACE_DEVICE_REMOVAL").is_some_and(|v| v != "0" && !v.is_empty())
    })
}

fn current_device_removed_reason(host: &HostState) -> i32 {
    let Some(&slot) = host.original_vtable.get(37) else {
        return 0;
    };
    if slot == 0 {
        return 0;
    }
    // SAFETY: slot 37 is ID3D12Device::GetDeviceRemovedReason and
    // host.device is the live PC device.
    let get_reason: unsafe extern "system" fn(*mut c_void) -> HRESULT =
        unsafe { std::mem::transmute(slot) };
    // SAFETY: `get_reason` is the saved GetDeviceRemovedReason slot and
    // `host.device` is the live host device.
    unsafe { get_reason(host.device.as_ptr().cast::<c_void>()) }
}

/// Opt-in diagnostic (`ATOLE_TRACE_DEVICE_REMOVAL=1`): checks
/// `GetDeviceRemovedReason` at candidate D3D12 call sites and logs the first
/// context after which the device reports a removal reason. Zero cost when
/// unset.
pub(crate) fn check_device_removed(context: &str, details: impl FnOnce() -> String) {
    if !trace_device_removal_enabled() || REMOVAL_TRACE_LOGGED.load(Ordering::Relaxed) {
        return;
    }
    let Ok(host) = host() else {
        return;
    };
    let reason = current_device_removed_reason(host);
    if reason == 0 {
        return;
    }
    if REMOVAL_TRACE_LOGGED.swap(true, Ordering::Relaxed) {
        return;
    }
    let tid = unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() };
    logging::warn(format_args!(
        "stage=device_removed_trace context={context} reason=0x{:08x} tid={tid} {}",
        reason as u32,
        details()
    ));
}

pub(crate) fn log_device_removed_reason(hr: i32) {
    const DXGI_ERROR_DEVICE_REMOVED: i32 = 0x887A_0005_u32 as i32;
    if hr != DXGI_ERROR_DEVICE_REMOVED {
        return;
    }
    static LOGGED: AtomicBool = AtomicBool::new(false);
    if LOGGED.swap(true, Ordering::Relaxed) {
        return;
    }
    let Ok(host) = host() else {
        return;
    };
    let Some(&slot) = host.original_vtable.get(37) else {
        return;
    };
    if slot == 0 {
        return;
    }
    // SAFETY: slot 37 of the real PC ID3D12Device is GetDeviceRemovedReason,
    // and host.device is a live device.
    let get_reason: unsafe extern "system" fn(*mut c_void) -> HRESULT =
        unsafe { std::mem::transmute(slot) };
    // SAFETY: `get_reason` is the saved GetDeviceRemovedReason slot and
    // `host.device` is the live host device.
    let reason = unsafe { get_reason(host.device.as_ptr().cast::<c_void>()) };
    logging::warn(format_args!(
        "stage=device_removed_reason hr=0x{:08x}",
        reason as u32
    ));
    if std::env::var_os("ATOLE_D3D12_DEBUG").is_some() {
        for message in crate::dxil_validation::info_queue_messages(host.device.as_ptr().cast::<c_void>()) {
            logging::warn(format_args!("stage=device_removed_iq {message}"));
        }
    }
}

/// Opt-in diagnostic: dumps the host device's `ID3D12InfoQueue` messages when
/// the debug layer raises a validation exception before the process unwinds,
/// recording the first offending call. Zero cost unless the diagnostic env
/// vars are set.
pub(crate) fn dump_debug_layer_messages(context: &str) {
    if !trace_device_removal_enabled() && std::env::var_os("ATOLE_D3D12_DEBUG").is_none() {
        return;
    }
    let Ok(host) = host() else {
        return;
    };
    for message in crate::dxil_validation::info_queue_messages(host.device.as_ptr().cast::<c_void>()) {
        logging::warn(format_args!("stage=debug_layer_dump context={context} {message}"));
    }
}

/// Title `SFI0`/watchdog activity pulse byte (title RVA `0x71b6331`).
///
/// The title's hang detector treats this one-shot flag as progress and resets
/// its 30-second no-progress watchdog. Console PSO creation is much slower on
/// the host driver (amdxc compiles fresh pipeline variants for seconds), so
/// the loader's own progress pulses can pause for >30 s while PSO workers are
/// still completing work. Pulsing the flag after each *successful* PSO keeps
/// the watchdog armed for real stalls (no successful PSOs -> no pulses).
fn pulse_title_progress() {
    const TITLE_WATCHDOG_PULSE_RVA: usize = 0x71b6331;
    let Some(base) = crate::hle::runtime::main_image() else {
        return;
    };
    let Some(flag) = base.checked_add(TITLE_WATCHDOG_PULSE_RVA) else {
        return;
    };
    let image_end = crate::hle::events::image_end_from_headers(base);
    if image_end == 0 || flag >= image_end || !writable_range(flag as u64, 1) {
        static SKIPPED: AtomicBool = AtomicBool::new(false);
        if !SKIPPED.swap(true, Ordering::Relaxed) {
            logging::warn(format_args!(
                "stage=title_progress_pulse_skipped reason=image_bounds rva=0x{TITLE_WATCHDOG_PULSE_RVA:x} base=0x{base:x} end=0x{image_end:x}"
            ));
        }
        return;
    }
    // SAFETY: `flag` was checked inside the mapped title image's PE
    // `SizeOfImage` range and `writable_range` verified the page is committed
    // and writable for this process.
    unsafe { std::ptr::write_volatile(flag as *mut u8, 1) };
}

static TITLE_HANG_PAUSE_DEPTH: AtomicUsize = AtomicUsize::new(0);
static TITLE_HANG_PAUSE_PREV: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// Pure ref-counted enter step for the title hang-detector pause byte.
///
/// # Safety
/// If `flag` is `Some(ptr)`, `ptr` must be valid, writable, and aligned for a
/// single `u8` access.
unsafe fn hang_pause_enter(
    depth: &AtomicUsize,
    prev: &std::sync::atomic::AtomicU8,
    flag: Option<*mut u8>,
) {
    if depth.fetch_add(1, Ordering::AcqRel) == 0 {
        if let Some(ptr) = flag {
            // SAFETY: caller verified `ptr` points to a writable `u8`.
            let old = unsafe { std::ptr::read_volatile(ptr) };
            prev.store(old, Ordering::Release);
            if old == 0 {
                // SAFETY: caller verified `ptr` points to a writable `u8`.
                unsafe { std::ptr::write_volatile(ptr, 1) };
            }
        }
    }
}

/// Pure ref-counted exit step for the title hang-detector pause byte.
///
/// # Safety
/// If `flag` is `Some(ptr)`, `ptr` must be valid, writable, and aligned for a
/// single `u8` access.
unsafe fn hang_pause_exit(
    depth: &AtomicUsize,
    prev: &std::sync::atomic::AtomicU8,
    flag: Option<*mut u8>,
) {
    if depth.fetch_sub(1, Ordering::AcqRel) == 1 {
        if let Some(ptr) = flag {
            if prev.load(Ordering::Acquire) == 0 {
                // SAFETY: caller verified `ptr` points to a writable `u8`.
                unsafe { std::ptr::write_volatile(ptr, 0) };
            }
        }
    }
}

fn title_hang_pause_flag_ptr() -> Option<*mut u8> {
    const TITLE_WATCHDOG_PAUSE_RVA: usize = 0x71b6330;
    let base = crate::hle::runtime::main_image()?;
    let flag = base.checked_add(TITLE_WATCHDOG_PAUSE_RVA)?;
    let image_end = crate::hle::events::image_end_from_headers(base);
    if image_end == 0 || flag >= image_end || !writable_range(flag as u64, 1) {
        return None;
    }
    Some(flag as *mut u8)
}

/// RAII guard that sets title hang-detector pause byte (`0x71b6330`) while
/// host shader translation or PSO compilation runs, preventing false
/// per-thread heartbeat trips (`0x2215c35`).
pub(crate) struct TitleHangDetectorPauseGuard {
    flag: Option<*mut u8>,
}

impl TitleHangDetectorPauseGuard {
    pub(crate) fn enter() -> Self {
        let flag = title_hang_pause_flag_ptr();
        // SAFETY: `title_hang_pause_flag_ptr` checks PE bounds and `writable_range`.
        unsafe { hang_pause_enter(&TITLE_HANG_PAUSE_DEPTH, &TITLE_HANG_PAUSE_PREV, flag) };
        Self { flag }
    }
}

impl Drop for TitleHangDetectorPauseGuard {
    fn drop(&mut self) {
        // SAFETY: `self.flag` came from `title_hang_pause_flag_ptr`.
        unsafe { hang_pause_exit(&TITLE_HANG_PAUSE_DEPTH, &TITLE_HANG_PAUSE_PREV, self.flag) };
    }
}

fn log_pso_created_and_summary(host: &HostState, kind: &str) {
    let count = {
        let mut runtime = host.runtime.lock().unwrap_or_else(|e| e.into_inner());
        runtime.counters.pso_created += 1;
        runtime.counters.pso_created
    };
    pulse_title_progress();
    check_device_removed("pso_created", || format!("kind={kind} count={count}"));
    // The summary is informational; writing it (and locking the runtime
    // counters) for every one of the title's tens of thousands of PSOs
    // serialised the PSO workers on the hot path. Keep it periodic.
    if count <= 4 || count.is_multiple_of(1024) {
        logging::info(format_args!(
            "stage=pso_created kind={kind} count={count}"
        ));
        log_summary(host);
    }
}

// ---------------------------------------------------------------------------
// Shader translation, replacement and cache
// ---------------------------------------------------------------------------

fn stage_code(stage: &str) -> u8 {
    match stage {
        "vertex" => 0,
        "pixel" => 1,
        "compute" => 2,
        "mesh" => 3,
        "hull" => 4,
        "domain" => 5,
        "geometry" => 6,
        _ => 7,
    }
}

fn parse_first_native(bytes: &[u8]) -> Option<larp_shader::NativeProgram> {
    let container = larp_shader::Container::parse(bytes).ok()?;
    let dxil = container.part(larp_shader::FourCC::DXIL)?;
    let programs = larp_shader::native_programs(dxil.data).ok()?;
    programs.into_iter().find(|program| {
        matches!(
            program.stage,
            HwStage::Vs | HwStage::Ps | HwStage::Cs | HwStage::Ms
        )
    })
}

/// Logs the wave32-replacement refusal at most once; the per-translation
/// counters still record every refusal.
fn log_wave32_replacement_refused(hash_hex: &str, stage: &str, count: u64) {
    static LOGGED: AtomicBool = AtomicBool::new(false);
    if !LOGGED.swap(true, Ordering::Relaxed) {
        logging::warn(format_args!(
            "stage=replace_refused_wave32 hash={hash_hex} stage={stage} reason=\"{}\" count={count}",
            sanitize_reason(WAVE32_UNSUPPORTED_REASON)
        ));
    }
}

fn translate_shader(stage: &str, bytes: &[u8], host: &HostState) -> Result<HostShader, String> {
    let hash = blake3::hash(bytes);
    translate_shader_hashed(stage, bytes, &hash, host)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PsBaryAction {
    None,
    /// Unused `SV_Barycentrics` declaration stripped; the sanitized DXIL is
    /// safe to persist in the shader cache.
    Sanitized,
    /// Shader really reads `SV_Barycentrics` on a device without support; a
    /// minimal fallback PS was substituted for this process only (the cache
    /// keeps the original shader so a future emulation/policy can recover it).
    Fallback,
}

/// Makes a pixel shader compatible with a host that lacks barycentrics
/// support (Vega 8): strips an unused `SV_Barycentrics` declaration, or falls
/// back to a minimal PS when the shader really reads it (D3D12 would reject
/// the PSO with `E_INVALIDARG`).
fn sanitize_pixel_shader_barycentrics(
    host: &HostState,
    hash: &[u8; 32],
    hash_hex: &str,
    stage: &str,
    shader: &mut HostShader,
    source: &str,
) -> PsBaryAction {
    if stage != "pixel" || host.barycentrics_supported {
        return PsBaryAction::None;
    }
    if !atole_mh::cache::ps_requires_barycentrics(&shader.dxil) {
        return PsBaryAction::None;
    }
    let tried = || {
        static TRIED: OnceLock<Mutex<std::collections::HashSet<[u8; 32]>>> = OnceLock::new();
        TRIED.get_or_init(|| Mutex::new(std::collections::HashSet::new()))
    };
    let already_tried = tried()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(hash);
    if !already_tried {
        if let Some(sanitized) = atole_mh::cache::sanitize_ps_barycentrics_bytes(&shader.dxil) {
            let old_len = shader.dxil.len();
            shader.dxil = sanitized.to_vec();
            static LOGGED: AtomicU64 = AtomicU64::new(0);
            if LOGGED.fetch_add(1, Ordering::Relaxed) < 12 {
                logging::info(format_args!(
                    "stage=ps_barycentrics_sanitized hash={hash_hex} source={source} old_len={old_len} new_len={}",
                    shader.dxil.len()
                ));
            }
            return PsBaryAction::Sanitized;
        }
        // Remember used-barycentrics shaders (and sanitizer failures) so
        // repeated PSO variants do not re-run the DXC round trip.
        tried()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(*hash);
    }
    if let Some(fallback) = atole_mh::cache::fallback_ps_barycentrics_bytes() {
        let old_len = shader.dxil.len();
        shader.dxil = fallback.to_vec();
        static LOGGED_FALLBACK: AtomicU64 = AtomicU64::new(0);
        if LOGGED_FALLBACK.fetch_add(1, Ordering::Relaxed) < 12 {
            logging::warn(format_args!(
                "stage=ps_barycentrics_fallback hash={hash_hex} source={source} old_len={old_len} new_len={}",
                shader.dxil.len()
            ));
        }
        return PsBaryAction::Fallback;
    }
    PsBaryAction::None
}

fn translate_shader_hashed(
    stage: &str,
    bytes: &[u8],
    hash: &blake3::Hash,
    host: &HostState,
) -> Result<HostShader, String> {
    let _hang_guard = TitleHangDetectorPauseGuard::enter();
    let hash_bytes: [u8; 32] = *hash.as_bytes();
    let hash_hex = shader_hash_hex(hash);
    let key = ShaderCacheKey::new(
        hash_bytes,
        stage_code(stage),
        host.probe.adapter.driver_fingerprint,
        current_agility_version(),
        host.atole_flags,
    );
    let opts = ApplyOptions {
        no_dxr: host.policy.no_dxr,
        guarded_allowed: atole_amd_fallback::guarded_replacement_allowed(&host.policy),
    };

    let mut runtime = host.runtime.lock().unwrap_or_else(|e| e.into_inner());
    let RuntimeState {
        replacements,
        cache,
        counters,
    } = &mut *runtime;

    // Cache lookup first: a hit returns the fully serialized HostShader
    // (post-translation, post-replacement) without re-running the translator.
    let mut cached_host: Option<HostShader> = None;
    if let Some(cache) = cache.as_mut() {
        if let Some(payload) = cache.get(&key) {
            match decode_host_shader(&payload) {
                Ok(shader) => cached_host = Some(shader),
                Err(_) => {
                    logging::warn(format_args!(
                        "stage=shader_cache_invalid hash={hash_hex} stage={stage}"
                    ));
                }
            }
        }
    }
    if let Some(mut shader) = cached_host {
        let bary_action = sanitize_pixel_shader_barycentrics(
            host,
            &hash_bytes,
            &hash_hex,
            stage,
            &mut shader,
            "cache",
        );
        if bary_action == PsBaryAction::Sanitized {
            // Persist the sanitized DXIL so later runs do not redo the
            // sanitize round trip for this shader. Fallback substitutions keep
            // the original cached entry.
            if let Some(cache) = cache.as_mut() {
                let payload = encode_host_shader(&shader);
                if cache.put(key.clone(), &payload).is_err() {
                    counters.cache_store_failures =
                        counters.cache_store_failures.saturating_add(1);
                    if counters.cache_store_failures <= 8
                        || counters.cache_store_failures.is_multiple_of(256)
                    {
                        logging::warn(format_args!(
                            "stage=shader_cache_store_failed hash={hash_hex} stage={stage} count={}",
                            counters.cache_store_failures
                        ));
                    }
                }
            }
        }
        counters.cached += 1;
        // Hot path: called for every shader of every PSO while the runtime
        // lock is held. Avoid a synchronous log write per cache hit; the
        // counters are still reported in the periodic shaders_summary.
        if counters.cached <= 8 || counters.cached.is_multiple_of(1024) {
            logging::info(format_args!(
                "stage=shader_cached hash={hash_hex} stage={stage}"
            ));
        }
        return Ok(shader);
    }

    let guarded = atole_shader_replace::is_guarded_shader(&hash_hex);
    match larp_shader::emit::translate(bytes) {
        Ok(mut shader) => {
            let mut replaced = false;
            let mut miss = false;
            let mut refused = false;
            if let Some(replacements) = replacements.as_ref() {
                match replacements.apply(&hash_hex, stage, &mut shader, &opts) {
                    ApplyOutcome::Replaced { miss: is_miss, .. } => {
                        replaced = true;
                        miss = is_miss;
                        counters.replaced += 1;
                        if is_miss {
                            counters.miss += 1;
                        }
                    }
                    ApplyOutcome::Refused(reason) => {
                        refused = true;
                        counters.refused += 1;
                        if reason == WAVE32_UNSUPPORTED_REASON {
                            log_wave32_replacement_refused(&hash_hex, stage, counters.refused);
                        } else {
                            logging::warn(format_args!(
                                "stage=shader_replace_refused hash={hash_hex} stage={stage} reason=\"{}\" count={}",
                                sanitize_reason(&reason),
                                counters.refused,
                            ));
                        }
                    }
                    ApplyOutcome::NotPresent => {}
                }
            }
            if guarded {
                counters.guarded += 1;
            }
            let bary_action = sanitize_pixel_shader_barycentrics(
                host,
                &hash_bytes,
                &hash_hex,
                stage,
                &mut shader,
                "translated",
            );
            counters.translated += 1;
            if counters.translated <= 16 || counters.translated.is_multiple_of(256) {
                logging::info(format_args!(
                    "stage=shader_translated hash={hash_hex} stage={stage} translated=1 replaced={} guarded={} miss={} refused={} count={}",
                    u8::from(replaced),
                    u8::from(guarded),
                    u8::from(miss),
                    u8::from(refused),
                    counters.translated,
                ));
            }
            let store_failed = if bary_action == PsBaryAction::Fallback {
                false
            } else {
                let payload = encode_host_shader(&shader);
                match cache.as_mut() {
                    Some(cache) => cache.put(key, &payload).is_err(),
                    None => false,
                }
            };
            if store_failed {
                counters.cache_store_failures += 1;
                if counters.cache_store_failures <= 8
                    || counters.cache_store_failures.is_multiple_of(256)
                {
                    logging::warn(format_args!(
                        "stage=shader_cache_store_failed hash={hash_hex} stage={stage} count={}",
                        counters.cache_store_failures
                    ));
                }
            }
            Ok(shader)
        }
        Err(err) => {
            // Untranslated programs may still use a replacement that carries
            // an `.interface` sidecar describing its bindings.
            let mut recovered: Option<(HostShader, bool)> = None;
            if let Some(replacements) = replacements.as_ref() {
                if let Some(native) = parse_first_native(bytes) {
                    if let Some(mut shader) =
                        replacements.without_translation(&hash_hex, stage, &native, &opts)
                    {
                        match replacements.apply(&hash_hex, stage, &mut shader, &opts) {
                            ApplyOutcome::Replaced { miss: is_miss, .. } => {
                                counters.replaced += 1;
                                if is_miss {
                                    counters.miss += 1;
                                }
                                recovered = Some((shader, is_miss));
                            }
                            ApplyOutcome::Refused(reason) => {
                                counters.refused += 1;
                                if reason == WAVE32_UNSUPPORTED_REASON {
                                    log_wave32_replacement_refused(
                                        &hash_hex,
                                        stage,
                                        counters.refused,
                                    );
                                } else {
                                    logging::warn(format_args!(
                                        "stage=shader_replace_refused hash={hash_hex} stage={stage} reason=\"{}\" count={}",
                                        sanitize_reason(&reason),
                                        counters.refused,
                                    ));
                                }
                            }
                            ApplyOutcome::NotPresent => {}
                        }
                    } else {
                        replacements.untranslated(&hash_hex, stage, &opts);
                    }
                }
            }
            if let Some((mut shader, miss)) = recovered {
                if guarded {
                    counters.guarded += 1;
                }
                let bary_action = sanitize_pixel_shader_barycentrics(
                    host,
                    &hash_bytes,
                    &hash_hex,
                    stage,
                    &mut shader,
                    "without_translation",
                );
                counters.translated += 1;
                if counters.translated <= 16 || counters.translated.is_multiple_of(256) {
                    logging::info(format_args!(
                        "stage=shader_translated hash={hash_hex} stage={stage} translated=1 replaced=1 guarded={} miss={} via=without_translation count={}",
                        u8::from(guarded),
                        u8::from(miss),
                        counters.translated,
                    ));
                }
                let store_failed = if bary_action == PsBaryAction::Fallback {
                    false
                } else {
                    let payload = encode_host_shader(&shader);
                    match cache.as_mut() {
                        Some(cache) => cache.put(key, &payload).is_err(),
                        None => false,
                    }
                };
                if store_failed {
                    counters.cache_store_failures += 1;
                    if counters.cache_store_failures <= 8
                        || counters.cache_store_failures.is_multiple_of(256)
                    {
                        logging::warn(format_args!(
                            "stage=shader_cache_store_failed hash={hash_hex} stage={stage} count={}",
                            counters.cache_store_failures
                        ));
                    }
                }
                return Ok(shader);
            }
            let reason = err.to_string();
            logging::warn(format_args!(
                "stage=shader_untranslated hash={hash_hex} stage={stage} reason=\"{}\"",
                sanitize_reason(&reason)
            ));
            Err(reason)
        }
    }
}

// ---------------------------------------------------------------------------
// Device vtable hooks
// ---------------------------------------------------------------------------

struct StageInput<'a> {
    label: &'static str,
    visibility: u32,
    bytes: &'a [u8],
    hash: blake3::Hash,
    hash_hex: String,
}

fn make_stage_input<'a>(
    label: &'static str,
    visibility: u32,
    bytecode: ShaderBytecode,
) -> Option<StageInput<'a>> {
    if bytecode.p_shader_bytecode.is_null() || bytecode.bytecode_length == 0 {
        return None;
    }
    // SAFETY: the D3D12 caller keeps `pShaderBytecode` alive for the whole
    // Create*PipelineState call; the length is provided by the same caller.
    let bytes = unsafe {
        std::slice::from_raw_parts(
            bytecode.p_shader_bytecode.cast::<u8>(),
            bytecode.bytecode_length,
        )
    };
    let hash = blake3::hash(bytes);
    let hash_hex = shader_hash_hex(&hash);
    Some(StageInput {
        label,
        visibility,
        bytes,
        hash,
        hash_hex,
    })
}

struct TranslatedStage {
    label: &'static str,
    visibility: u32,
    host: HostShader,
}

fn clear_out(out: *mut *mut c_void) {
    if !out.is_null() {
        // SAFETY: the caller supplied a valid out pointer.
        unsafe { out.write(ptr::null_mut()) };
    }
}

fn graphics_pso_impl(
    this: *mut c_void,
    desc: *const GraphicsPipelineStateDesc,
    riid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    if this.is_null() || desc.is_null() || riid.is_null() || out.is_null() {
        clear_out(out);
        return E_INVALIDARG;
    }
    clear_out(out);
    let host = match host() {
        Ok(host) => host,
        Err(_) => return E_FAIL,
    };
    // SAFETY: `desc` is a valid graphics PSO description for this call.
    let mut local = unsafe { ptr::read(desc) };
    rewrite_graphics_pso_formats(&mut local);
    let console_topology = graphics_pso_topology_type(&local);
    let pc_topology = map_console_primitive_topology_type_logged(console_topology);
    if pc_topology != console_topology {
        set_graphics_pso_topology_type(&mut local, pc_topology);
    }

    let mut inputs: Vec<StageInput<'_>> = Vec::new();
    if let Some(input) = make_stage_input("vertex", D3D12_SHADER_VISIBILITY_VERTEX, local.vs) {
        inputs.push(input);
    }
    if let Some(input) = make_stage_input("pixel", D3D12_SHADER_VISIBILITY_PIXEL, local.ps) {
        inputs.push(input);
    }
    if let Some(input) = make_stage_input("domain", D3D12_SHADER_VISIBILITY_DOMAIN, local.ds) {
        inputs.push(input);
    }
    if let Some(input) = make_stage_input("hull", D3D12_SHADER_VISIBILITY_HULL, local.hs) {
        inputs.push(input);
    }
    if let Some(input) = make_stage_input("geometry", D3D12_SHADER_VISIBILITY_GEOMETRY, local.gs) {
        inputs.push(input);
    }
    let first_hash = inputs
        .first()
        .map(|input| input.hash_hex.clone())
        .unwrap_or_else(|| "0000000000000000".to_owned());

    let mut translated: Vec<TranslatedStage> = Vec::with_capacity(inputs.len());
    for input in &inputs {
        match translate_shader_hashed(input.label, input.bytes, &input.hash, host) {
            Ok(shader) => translated.push(TranslatedStage {
                label: input.label,
                visibility: input.visibility,
                host: shader,
            }),
            Err(reason) => {
                log_pso_failure_and_summary(
                    host,
                    &input.hash_hex,
                    input.label,
                    E_INVALIDARG,
                    &reason,
                );
                return E_INVALIDARG;
            }
        }
    }

    let root = if translated.is_empty() {
        None
    } else {
        let stages: Vec<(&HostShader, u32)> = translated
            .iter()
            .map(|stage| (&stage.host, stage.visibility))
            .collect();
        match create_root_signature_for_stages(host, &stages, false) {
            Ok(root) => Some(root),
            Err(reason) => {
                logging::warn(format_args!(
                    "stage=root_sig_failed hash={first_hash} stage=graphics reason=\"{}\"",
                    sanitize_reason(&reason)
                ));
                log_pso_failure_and_summary(
                    host,
                    &first_hash,
                    "graphics",
                    E_INVALIDARG,
                    "root_signature_failed",
                );
                return E_INVALIDARG;
            }
        }
    };

    if let Some(root) = &root {
        local.p_root_signature = root.as_ptr().cast::<c_void>() as *const c_void;
    }
    for stage in &translated {
        if stage.host.dxil.is_empty() {
            log_pso_failure_and_summary(
                host,
                &first_hash,
                "graphics",
                E_INVALIDARG,
                "empty_dxil",
            );
            return E_INVALIDARG;
        }
        let bytecode = ShaderBytecode {
            p_shader_bytecode: stage.host.dxil.as_ptr().cast::<c_void>(),
            bytecode_length: stage.host.dxil.len(),
        };
        match stage.label {
            "vertex" => local.vs = bytecode,
            "pixel" => local.ps = bytecode,
            "domain" => local.ds = bytecode,
            "hull" => local.hs = bytecode,
            "geometry" => local.gs = bytecode,
            _ => {}
        }
    }

    let vs_dxil = translated
        .iter()
        .find(|s| s.label == "vertex")
        .map(|s| s.host.dxil.as_slice());
    let ps_dxil = translated
        .iter()
        .find(|s| s.label == "pixel")
        .map(|s| s.host.dxil.as_slice());
    let rect_gs = build_rect_list_gs_if_needed(
        console_topology,
        local.gs.bytecode_length != 0,
        vs_dxil,
        ps_dxil,
    );
    if let Some(gs_bytes) = rect_gs.as_ref() {
        local.gs = ShaderBytecode {
            p_shader_bytecode: gs_bytes.as_ptr().cast::<c_void>(),
            bytecode_length: gs_bytes.len(),
        };
        static LOGGED: AtomicBool = AtomicBool::new(false);
        if !LOGGED.swap(true, Ordering::Relaxed) {
            logging::info(format_args!(
                "stage=rect_gs_attached gs_len={} hash={first_hash}",
                gs_bytes.len()
            ));
        }
    }

    let original: unsafe extern "system" fn(
        *mut c_void,
        *const GraphicsPipelineStateDesc,
        *const GUID,
        *mut *mut c_void,
    ) -> HRESULT = unsafe { std::mem::transmute(host.orig_graphics_pso) };
    // SAFETY: `this` is the real device, `local` is a full valid descriptor
    // pointing at translated DXIL buffers, optional `rect_gs`, and our root
    // signature that all stay alive until this call returns.
    let mut hr = unsafe { original(this, &local as *const _, riid, out) };
    if hr < 0 && rect_gs.is_some() {
        static RETRY_LOGS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        if RETRY_LOGS.fetch_add(1, Ordering::Relaxed) < 8 {
            logging::warn(format_args!(
                "stage=rect_gs_pso_retry hash={first_hash} hr=0x{:08x}",
                hr as u32
            ));
        }
        local.gs = ShaderBytecode {
            p_shader_bytecode: ptr::null(),
            bytecode_length: 0,
        };
        // SAFETY: same live device and descriptor without the synthesized GS.
        hr = unsafe { original(this, &local as *const _, riid, out) };
    }
    if hr < 0 {
        log_device_removed_reason(hr);
        log_pso_failure_and_summary(
            host,
            &first_hash,
            "graphics",
            hr,
            "CreateGraphicsPipelineState",
        );
        return hr;
    }
    if let Some(root) = root {
        if !out.is_null() {
            // SAFETY: original succeeded and `out` is the caller's out pointer.
            let pso = unsafe { *out };
            if !pso.is_null() {
                let stages: Vec<(&HostShader, u32)> = translated
                    .iter()
                    .map(|stage| (&stage.host, stage.visibility))
                    .collect();
                let trace_stages = if trace_mesh_hooks() {
                    inputs
                        .iter()
                        .map(|input| (input.hash_hex.clone(), input.label, input.visibility))
                        .collect()
                } else {
                    Vec::new()
                };
                register_pso_root_binding(pso, &stages, root, false, trace_stages);
            }
        }
    }
    log_pso_created_and_summary(host, "graphics");
    hr
}

fn compute_pso_impl(
    this: *mut c_void,
    desc: *const ComputePipelineStateDesc,
    riid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    if this.is_null() || desc.is_null() || riid.is_null() || out.is_null() {
        clear_out(out);
        return E_INVALIDARG;
    }
    clear_out(out);
    let host = match host() {
        Ok(host) => host,
        Err(_) => return E_FAIL,
    };
    // SAFETY: `desc` is a valid compute PSO description for this call.
    let mut local = unsafe { ptr::read(desc) };

    let input = make_stage_input("compute", D3D12_SHADER_VISIBILITY_ALL, local.cs);
    let Some(input) = input else {
        // No shader bytecode: let the real device reject or accept as usual.
        let original: unsafe extern "system" fn(
            *mut c_void,
            *const ComputePipelineStateDesc,
            *const GUID,
            *mut *mut c_void,
        ) -> HRESULT = unsafe { std::mem::transmute(host.orig_compute_pso) };
        // SAFETY: arguments are forwarded unchanged.
        let hr = unsafe { original(this, desc, riid, out) };
        if hr < 0 {
            log_pso_failure_and_summary(
                host,
                "0000000000000000",
                "compute",
                hr,
                "CreateComputePipelineState",
            );
        } else {
            log_pso_created_and_summary(host, "compute");
        }
        return hr;
    };

    let shader = match translate_shader("compute", input.bytes, host) {
        Ok(shader) => shader,
        Err(reason) => {
            log_pso_failure_and_summary(
                host,
                &input.hash_hex,
                "compute",
                E_INVALIDARG,
                &reason,
            );
            return E_INVALIDARG;
        }
    };
    if shader.dxil.is_empty() {
        log_pso_failure_and_summary(
            host,
            &input.hash_hex,
            "compute",
            E_INVALIDARG,
            "empty_dxil",
        );
        return E_INVALIDARG;
    }
    let root = match create_root_signature_for_stages(
        host,
        &[(&shader, D3D12_SHADER_VISIBILITY_ALL)],
        true,
    ) {
        Ok(root) => root,
        Err(reason) => {
            logging::warn(format_args!(
                "stage=root_sig_failed hash={} stage=compute reason=\"{}\"",
                input.hash_hex,
                sanitize_reason(&reason)
            ));
            log_pso_failure_and_summary(
                host,
                &input.hash_hex,
                "compute",
                E_INVALIDARG,
                "root_signature_failed",
            );
            return E_INVALIDARG;
        }
    };

    local.p_root_signature = root.as_ptr().cast::<c_void>() as *const c_void;
    local.cs = ShaderBytecode {
        p_shader_bytecode: shader.dxil.as_ptr().cast::<c_void>(),
        bytecode_length: shader.dxil.len(),
    };

    let original: unsafe extern "system" fn(
        *mut c_void,
        *const ComputePipelineStateDesc,
        *const GUID,
        *mut *mut c_void,
    ) -> HRESULT = unsafe { std::mem::transmute(host.orig_compute_pso) };
    // SAFETY: `local` points at live translated DXIL and root signature.
    let hr = unsafe { original(this, &local as *const _, riid, out) };
    if hr < 0 {
        log_device_removed_reason(hr);
        if std::env::var_os("ATOLE_D3D12_DEBUG").is_some() {
            for message in crate::dxil_validation::info_queue_messages(this) {
                logging::warn(format_args!("stage=pso_debug {message}"));
            }
        }
        log_pso_failure_and_summary(
            host,
            &input.hash_hex,
            "compute",
            hr,
            "CreateComputePipelineState",
        );
        return hr;
    }
    if !out.is_null() {
        // SAFETY: original succeeded and `out` is the caller's out pointer.
        let pso = unsafe { *out };
        if !pso.is_null() {
            let trace_stages = if trace_mesh_hooks() {
                vec![(input.hash_hex.clone(), input.label, input.visibility)]
            } else {
                Vec::new()
            };
            register_pso_root_binding(
                pso,
                &[(&shader, D3D12_SHADER_VISIBILITY_ALL)],
                root,
                true,
                trace_stages,
            );
        }
    }
    log_pso_created_and_summary(host, "compute");
    hr
}

#[derive(Clone, Copy)]
struct ConsoleStreamItem {
    typ: u32,
    ptr: *const u8,
    size: usize,
}

/// Console pipeline stream subobject sizes (`refs/vodka/crates/larp-gpu/src/pipeline.rs`
/// `subobject`): 0..=22 match PC, console AS/MS are 23/24 (PC 24/25).
fn console_stream_subobj_size(kind: u32) -> usize {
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

/// Parses a console `D3D12_PIPELINE_STATE_STREAM_DESC` into 8-byte-aligned
/// subobjects. Returns `None` for null/malformed/unknown-sized streams.
unsafe fn parse_console_stream(
    desc: *const D3D12PipelineStateStreamDesc,
) -> Option<Vec<ConsoleStreamItem>> {
    let d = unsafe { desc.as_ref() }?;
    if d.p_pipeline_state_subobject_stream.is_null() || d.size_in_bytes == 0 {
        return None;
    }
    let base = d.p_pipeline_state_subobject_stream as *const u8;
    let total = d.size_in_bytes;
    let mut off = 0usize;
    let mut items = Vec::new();
    while off < total {
        if total - off < 4 || items.len() >= 256 {
            return None;
        }
        // SAFETY: `off + 4 <= total` lies in the caller's readable stream.
        let typ = unsafe { base.add(off).cast::<u32>().read_unaligned() };
        let size = console_stream_subobj_size(typ);
        if size == 0 || size > total - off {
            return None;
        }
        // SAFETY: `off + size <= total`.
        items.push(ConsoleStreamItem {
            typ,
            ptr: unsafe { base.add(off) },
            size,
        });
        off += size;
    }
    (off == total).then_some(items)
}

fn append_stream_words(words: &mut Vec<u64>, bytes: &[u8]) {
    let (chunks, _) = bytes.as_chunks::<8>();
    for chunk in chunks {
        words.push(u64::from_le_bytes(*chunk));
    }
}

fn shader_stage_for_type(typ: u32) -> Option<(&'static str, u32)> {
    match typ {
        1 => Some(("vertex", D3D12_SHADER_VISIBILITY_VERTEX)),
        2 => Some(("pixel", D3D12_SHADER_VISIBILITY_PIXEL)),
        3 => Some(("domain", D3D12_SHADER_VISIBILITY_DOMAIN)),
        4 => Some(("hull", D3D12_SHADER_VISIBILITY_HULL)),
        5 => Some(("geometry", D3D12_SHADER_VISIBILITY_GEOMETRY)),
        6 => Some(("compute", D3D12_SHADER_VISIBILITY_ALL)),
        // Console stream subobject kinds 23 (AS) / 24 (MS).
        23 => Some(("amplification", D3D12_SHADER_VISIBILITY_AMPLIFICATION)),
        24 => Some(("mesh", D3D12_SHADER_VISIBILITY_MESH)),
        _ => None,
    }
}

/// Translates a console Mesh/Amplification pipeline-state stream (AS=23, MS=24)
/// into a PC stream with translated DXIL stages (PC AS=24, MS=25), a host root
/// signature built from the real stages and the original pixel shader (so the
/// `v0.10.16` FALLBACK VS linkage alignment sees the title's real ISG1), and
/// routes it through the in-process mesh bridge.
unsafe fn pipeline_stream_mesh_impl(
    host: &HostState,
    this: *mut c_void,
    items: &[ConsoleStreamItem],
    riid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    let mut first_hash_hex = "0000000000000000".to_owned();
    let mut translated: Vec<TranslatedStage> = Vec::new();
    let mut item_shader: Vec<Option<usize>> = vec![None; items.len()];
    for (idx, it) in items.iter().enumerate() {
        let Some((label, visibility)) = shader_stage_for_type(it.typ) else {
            continue;
        };
        if it.size < 24 {
            logging::warn(format_args!(
                "stage=console_mesh_pso_invalid_shader type={} size={}",
                it.typ, it.size
            ));
            return E_INVALIDARG;
        }
        let mut bc = ShaderBytecode {
            p_shader_bytecode: ptr::null(),
            bytecode_length: 0,
        };
        // SAFETY: a shader subobject has `D3D12_SHADER_BYTECODE` at +8 and the
        // caller stream keeps it alive for the whole call.
        unsafe {
            ptr::copy_nonoverlapping(
                it.ptr.add(8),
                &mut bc as *mut ShaderBytecode as *mut u8,
                size_of::<ShaderBytecode>(),
            );
        }
        let Some(input) = make_stage_input(label, visibility, bc) else {
            continue;
        };
        if first_hash_hex == "0000000000000000" {
            first_hash_hex = input.hash_hex.clone();
        }
        match translate_shader_hashed(input.label, input.bytes, &input.hash, host) {
            Ok(shader) => {
                if shader.dxil.is_empty() {
                    log_pso_failure_and_summary(
                        host,
                        &input.hash_hex,
                        input.label,
                        E_INVALIDARG,
                        "empty_dxil",
                    );
                    return E_INVALIDARG;
                }
                let shader_idx = translated.len();
                translated.push(TranslatedStage {
                    label: input.label,
                    visibility: input.visibility,
                    host: shader,
                });
                item_shader[idx] = Some(shader_idx);
            }
            Err(reason) => {
                logging::warn(format_args!(
                    "stage=console_mesh_shader_untranslated hash={} stage={} reason=\"{}\"",
                    input.hash_hex,
                    input.label,
                    sanitize_reason(&reason)
                ));
                log_pso_failure_and_summary(
                    host,
                    &input.hash_hex,
                    input.label,
                    E_INVALIDARG,
                    &reason,
                );
                return E_INVALIDARG;
            }
        }
    }
    let Some(ms_idx) = items
        .iter()
        .enumerate()
        .find_map(|(i, it)| (it.typ == 24).then_some(item_shader[i]).flatten())
    else {
        logging::warn(format_args!(
            "stage=console_mesh_pso_missing_ms items={}",
            items.len()
        ));
        return E_INVALIDARG;
    };
    let _ = ms_idx;
    let stages: Vec<(&HostShader, u32)> = translated
        .iter()
        .map(|stage| (&stage.host, stage.visibility))
        .collect();
    let root = match create_root_signature_for_stages(host, &stages, false) {
        Ok(root) => root,
        Err(reason) => {
            logging::warn(format_args!(
                "stage=root_sig_failed hash={first_hash_hex} stage=mesh reason=\"{}\"",
                sanitize_reason(&reason)
            ));
            log_pso_failure_and_summary(
                host,
                &first_hash_hex,
                "mesh",
                E_INVALIDARG,
                "root_signature_failed",
            );
            return E_INVALIDARG;
        }
    };
    let root_ptr = root.as_ptr() as usize as u64;
    let mut words: Vec<u64> = Vec::new();
    let mut wrote_root = false;
    for (idx, it) in items.iter().enumerate() {
        // SAFETY: `parse_console_stream` validated `it.ptr..it.ptr+it.size`.
        let raw = unsafe { std::slice::from_raw_parts(it.ptr, it.size) };
        if let Some(shader_idx) = item_shader[idx] {
            let shader = &translated[shader_idx].host;
            let pc_type = match it.typ {
                23 => 24u32, // AS
                24 => 25u32, // MS
                other => other,
            };
            let mut sub = [0u8; 24];
            sub[0..4].copy_from_slice(&pc_type.to_le_bytes());
            let p = shader.dxil.as_ptr() as usize as u64;
            let n = shader.dxil.len() as u64;
            sub[8..16].copy_from_slice(&p.to_le_bytes());
            sub[16..24].copy_from_slice(&n.to_le_bytes());
            append_stream_words(&mut words, &sub);
        } else if it.typ == 0 && it.size >= 16 {
            let mut sub = raw.to_vec();
            sub[8..16].copy_from_slice(&root_ptr.to_le_bytes());
            append_stream_words(&mut words, &sub);
            wrote_root = true;
        } else if it.typ == 14 {
            let mut sub = raw.to_vec();
            if rewrite_console_topology_subobject(&mut sub) {
                append_stream_words(&mut words, &sub);
            } else {
                append_stream_words(&mut words, raw);
            }
        } else if it.typ == 15 || it.typ == 16 {
            let mut sub = raw.to_vec();
            if rewrite_console_format_subobject(&mut sub) {
                append_stream_words(&mut words, &sub);
            } else {
                append_stream_words(&mut words, raw);
            }
        } else {
            append_stream_words(&mut words, raw);
        }
    }
    if !wrote_root {
        let mut sub = [0u8; 16];
        sub[0..4].copy_from_slice(&0u32.to_le_bytes());
        sub[8..16].copy_from_slice(&root_ptr.to_le_bytes());
        append_stream_words(&mut words, &sub);
    }
    let pc_desc = D3D12PipelineStateStreamDesc {
        size_in_bytes: words.len() * 8,
        p_pipeline_state_subobject_stream: words.as_mut_ptr().cast(),
    };
    // SAFETY: `words` and the translated DXIL/root signature buffers stay alive
    // across the synchronous bridge call; the bridge routes the MS stream to
    // `atole-mh` and never calls a native mesh PSO creation.
    let hr = unsafe { mh_bridge::handle_create_pipeline_state(this, &pc_desc, riid, out) };
    if hr >= 0 && !out.is_null() {
        // SAFETY: successful creation wrote the game-visible mesh PSO handle.
        let pso = unsafe { *out };
        if !pso.is_null() {
            // Register the synthesized host layout as this mesh PSO's root
            // binding so title root-signature/root-parameter calls translate
            // into the synthesized host root signature for both host state
            // and `atole-mh` dispatch state. Without it the title root
            // signature pointer never matches the PSO stream's host root
            // signature and `DispatchMesh` skips with
            // `pso_rejected_or_rs_mismatch`.
            register_pso_root_binding(pso, &stages, root, false, Vec::new());
        }
    }
    hr
}

/// Console device slot 86 `CreatePipelineState` stream: translates console
/// graphics/compute streams (console shader bytecode -> host DXIL and a host
/// root signature) and remaps console AS/MS subobjects 23/24 to PC 24/25 for
/// `atole-mh` mesh pipelines.
unsafe fn pipeline_stream_impl(
    this: *mut c_void,
    desc: *const D3D12PipelineStateStreamDesc,
    riid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    if this.is_null() || desc.is_null() || riid.is_null() || out.is_null() {
        clear_out(out);
        return E_INVALIDARG;
    }
    clear_out(out);
    let host = match host() {
        Ok(host) => host,
        Err(_) => return E_FAIL,
    };
    // SAFETY: `desc` is a valid stream descriptor for this call.
    let items = match unsafe { parse_console_stream(desc) } {
        Some(items) => items,
        None => {
            logging::warn(format_args!("stage=console_pso_stream_invalid"));
            return E_INVALIDARG;
        }
    };
    if items.iter().any(|it| it.typ == 23 || it.typ == 24) {
        // Console AS/MS stream: translate stages, build/register the host root
        // signature and shift to PC AS=24 / MS=25 before the mesh bridge.
        return unsafe { pipeline_stream_mesh_impl(host, this, &items, riid, out) };
    }

    let mut shaders: Vec<HostShader> = Vec::new();
    let mut visibilities: Vec<u32> = Vec::new();
    let mut trace_stages: Vec<(String, &'static str, u32)> = Vec::new();
    let mut item_shader: Vec<Option<usize>> = vec![None; items.len()];
    let mut first_hash_hex = "0000000000000000".to_owned();
    let mut has_graphics_stage = false;
    for (idx, it) in items.iter().enumerate() {
        let Some((label, visibility)) = shader_stage_for_type(it.typ) else {
            continue;
        };
        if it.size < 24 {
            logging::warn(format_args!(
                "stage=console_pso_stream_invalid shader_type={} size={}",
                it.typ, it.size
            ));
            return E_INVALIDARG;
        }
        let mut bc = ShaderBytecode {
            p_shader_bytecode: ptr::null(),
            bytecode_length: 0,
        };
        // SAFETY: a shader subobject has `D3D12_SHADER_BYTECODE` at +8.
        unsafe {
            ptr::copy_nonoverlapping(
                it.ptr.add(8),
                &mut bc as *mut ShaderBytecode as *mut u8,
                size_of::<ShaderBytecode>(),
            );
        }
        let Some(input) = make_stage_input(label, visibility, bc) else {
            continue;
        };
        if idx == 0 || first_hash_hex == "0000000000000000" {
            first_hash_hex = input.hash_hex.clone();
        }
        let shader = match translate_shader_hashed(input.label, input.bytes, &input.hash, host) {
            Ok(shader) => shader,
            Err(reason) => {
                log_pso_failure_and_summary(
                    host,
                    &input.hash_hex,
                    input.label,
                    E_INVALIDARG,
                    &reason,
                );
                return E_INVALIDARG;
            }
        };
        if shader.dxil.is_empty() {
            log_pso_failure_and_summary(
                host,
                &input.hash_hex,
                input.label,
                E_INVALIDARG,
                "empty_dxil",
            );
            return E_INVALIDARG;
        }
        if it.typ != 6 {
            has_graphics_stage = true;
        }
        if trace_mesh_hooks() {
            trace_stages.push((input.hash_hex.clone(), input.label, visibility));
        }
        let shader_idx = shaders.len();
        shaders.push(shader);
        visibilities.push(visibility);
        item_shader[idx] = Some(shader_idx);
    }
    if shaders.is_empty() {
        logging::warn(format_args!("stage=console_pso_stream_no_shaders"));
        return E_INVALIDARG;
    }
    let is_compute = !has_graphics_stage;
    let kind = if is_compute { "compute" } else { "graphics" };
    let stages: Vec<(&HostShader, u32)> = shaders
        .iter()
        .zip(visibilities.iter())
        .map(|(shader, visibility)| (shader, *visibility))
        .collect();
    let root = match create_root_signature_for_stages(host, &stages, is_compute) {
        Ok(root) => root,
        Err(reason) => {
            logging::warn(format_args!(
                "stage=root_sig_failed hash={first_hash_hex} stage={} reason=\"{}\"",
                if is_compute { "compute" } else { "graphics" },
                sanitize_reason(&reason)
            ));
            log_pso_failure_and_summary(
                host,
                &first_hash_hex,
                if is_compute { "compute" } else { "graphics" },
                E_INVALIDARG,
                "root_signature_failed",
            );
            return E_INVALIDARG;
        }
    };
    let console_topology = items
        .iter()
        .find(|it| it.typ == 14 && it.size >= 8)
        .map(|it| {
            // SAFETY: `parse_console_stream` validated `it.ptr..it.ptr+it.size`.
            let raw = unsafe { std::slice::from_raw_parts(it.ptr, it.size) };
            u32::from_le_bytes(raw[4..8].try_into().expect("4 bytes"))
        })
        .unwrap_or(0);
    let has_gs = items
        .iter()
        .enumerate()
        .any(|(i, it)| it.typ == 5 && item_shader[i].is_some());
    let vs_dxil = shaders
        .iter()
        .zip(visibilities.iter())
        .find(|(_, &v)| v == D3D12_SHADER_VISIBILITY_VERTEX)
        .map(|(s, _)| s.dxil.as_slice());
    let ps_dxil = shaders
        .iter()
        .zip(visibilities.iter())
        .find(|(_, &v)| v == D3D12_SHADER_VISIBILITY_PIXEL)
        .map(|(s, _)| s.dxil.as_slice());
    let rect_gs = if !is_compute {
        build_rect_list_gs_if_needed(console_topology, has_gs, vs_dxil, ps_dxil)
    } else {
        None
    };
    let root_ptr = root.as_ptr() as usize as u64;
    let mut words: Vec<u64> = Vec::new();
    let mut wrote_root = false;
    let mut wrote_rect_gs = false;
    let mut rect_gs_word_offset: Option<usize> = None;
    for (idx, it) in items.iter().enumerate() {
        // SAFETY: `it.ptr..it.ptr+it.size` is inside the caller's stream.
        let raw = unsafe { std::slice::from_raw_parts(it.ptr, it.size) };
        if it.typ == 0 && it.size >= 16 {
            let mut sub = raw.to_vec();
            sub[8..16].copy_from_slice(&root_ptr.to_le_bytes());
            append_stream_words(&mut words, &sub);
            wrote_root = true;
        } else if let Some(shader_idx) = item_shader[idx] {
            let shader = &shaders[shader_idx];
            let mut sub = [0u8; 24];
            sub[0..4].copy_from_slice(&it.typ.to_le_bytes());
            let p = shader.dxil.as_ptr() as usize as u64;
            let n = shader.dxil.len() as u64;
            sub[8..16].copy_from_slice(&p.to_le_bytes());
            sub[16..24].copy_from_slice(&n.to_le_bytes());
            append_stream_words(&mut words, &sub);
        } else if it.typ == 5 && item_shader[idx].is_none() {
            if let Some(gs_bytes) = rect_gs.as_ref() {
                rect_gs_word_offset = Some(words.len());
                let mut sub = [0u8; 24];
                sub[0..4].copy_from_slice(&5u32.to_le_bytes());
                let p = gs_bytes.as_ptr() as usize as u64;
                let n = gs_bytes.len() as u64;
                sub[8..16].copy_from_slice(&p.to_le_bytes());
                sub[16..24].copy_from_slice(&n.to_le_bytes());
                append_stream_words(&mut words, &sub);
                wrote_rect_gs = true;
            } else {
                append_stream_words(&mut words, raw);
            }
        } else if it.typ == 14 {
            let mut sub = raw.to_vec();
            if rewrite_console_topology_subobject(&mut sub) {
                append_stream_words(&mut words, &sub);
            } else {
                append_stream_words(&mut words, raw);
            }
        } else if it.typ == 15 || it.typ == 16 {
            let mut sub = raw.to_vec();
            if rewrite_console_format_subobject(&mut sub) {
                append_stream_words(&mut words, &sub);
            } else {
                append_stream_words(&mut words, raw);
            }
        } else {
            append_stream_words(&mut words, raw);
        }
    }
    if !wrote_rect_gs {
        if let Some(gs_bytes) = rect_gs.as_ref() {
            rect_gs_word_offset = Some(words.len());
            let mut sub = [0u8; 24];
            sub[0..4].copy_from_slice(&5u32.to_le_bytes());
            let p = gs_bytes.as_ptr() as usize as u64;
            let n = gs_bytes.len() as u64;
            sub[8..16].copy_from_slice(&p.to_le_bytes());
            sub[16..24].copy_from_slice(&n.to_le_bytes());
            append_stream_words(&mut words, &sub);
        }
    }
    if rect_gs_word_offset.is_some() {
        static RECT_GS_STREAM_ATTACHED: AtomicU64 = AtomicU64::new(0);
        let count = RECT_GS_STREAM_ATTACHED.fetch_add(1, Ordering::Relaxed) + 1;
        if matches!(count, 1 | 10 | 100) || count.is_multiple_of(500) {
            logging::info(format_args!(
                "stage=rect_gs_attached kind=stream count={count} gs_len={} hash={first_hash_hex}",
                rect_gs.as_ref().map_or(0, Vec::len)
            ));
        }
    }
    if !wrote_root {
        let mut sub = [0u8; 16];
        sub[0..4].copy_from_slice(&0u32.to_le_bytes());
        sub[8..16].copy_from_slice(&root_ptr.to_le_bytes());
        append_stream_words(&mut words, &sub);
    }
    let pc_desc = D3D12PipelineStateStreamDesc {
        size_in_bytes: words.len() * 8,
        p_pipeline_state_subobject_stream: words.as_mut_ptr().cast(),
    };
    let original: unsafe extern "system" fn(
        *mut c_void,
        *const D3D12PipelineStateStreamDesc,
        *const GUID,
        *mut *mut c_void,
    ) -> HRESULT = unsafe { std::mem::transmute(host.original_vtable[SLOT_CREATE_PIPELINE_STATE]) };
    // SAFETY: all pointed-to buffers (`words`, translated DXIL, optional
    // `rect_gs`, root signature) stay alive across the synchronous call.
    let mut hr = unsafe { original(this, &pc_desc, riid, out) };
    if hr < 0 {
        if let Some(gs_word_off) = rect_gs_word_offset {
            static RETRY_LOGS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            if RETRY_LOGS.fetch_add(1, Ordering::Relaxed) < 8 {
                logging::warn(format_args!(
                    "stage=rect_gs_pso_retry kind=stream hash={first_hash_hex} hr=0x{:08x}",
                    hr as u32
                ));
            }
            words[gs_word_off + 1] = 0;
            words[gs_word_off + 2] = 0;
            // SAFETY: same live device and stream with the GS bytecode cleared.
            hr = unsafe { original(this, &pc_desc, riid, out) };
        }
    }
    if hr < 0 {
        log_device_removed_reason(hr);
        if std::env::var_os("ATOLE_D3D12_DEBUG").is_some() {
            for message in crate::dxil_validation::info_queue_messages(this) {
                logging::warn(format_args!("stage=pso_debug {message}"));
            }
        }
        static STREAM_FAIL_DIAGS: AtomicU64 = AtomicU64::new(0);
        if STREAM_FAIL_DIAGS.fetch_add(1, Ordering::Relaxed) < 6 {
            if std::env::var_os("ATOLE_DUMP_FAILED_DXIL").is_some() {
                for (idx, shader) in shaders.iter().enumerate() {
                    let path = std::path::Path::new("logs").join(format!(
                        "failed_{first_hash_hex}_{idx}_{:?}.dxil",
                        shader.stage
                    ));
                    let _ = std::fs::write(&path, &shader.dxil);
                }
            }
            logging::warn(format_args!(
                "stage=pso_stream_diag hash={first_hash_hex} kind={kind} items={}",
                items.len()
            ));
            for (idx, it) in items.iter().enumerate() {
                if it.ptr.is_null()
                    || it.size == 0
                    || !readable_range(it.ptr as u64, it.size)
                {
                    logging::warn(format_args!(
                        "stage=pso_stream_item idx={idx} typ={} size={} skipped=unreadable",
                        it.typ, it.size
                    ));
                    continue;
                }
                // SAFETY: readable_range validated `it.ptr..it.ptr+it.size`.
                let raw = unsafe { std::slice::from_raw_parts(it.ptr, it.size) };
                let max_words = if it.size <= 64 { 32 } else { 8 };
                let words: Vec<String> = raw
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .take(max_words)
                    .map(|chunk| format!("{:08x}", u32::from_le_bytes(*chunk)))
                    .collect();
                logging::warn(format_args!(
                    "stage=pso_stream_item idx={idx} typ={} size={} words=[{}]",
                    it.typ,
                    it.size,
                    words.join(",")
                ));
                if it.typ == 12 && it.size >= 24 {
                    // Console input layout payload is at +8: pointer + count.
                    // SAFETY: `it.size >= 24` and the item range was validated
                    // readable above.
                    let layout = unsafe { it.ptr.add(8) };
                    // SAFETY: layout payload covers pointer at +0 and count at
                    // +8 within the validated stream item.
                    let elements =
                        unsafe { (layout as *const usize).read_unaligned() } as *const u8;
                    // SAFETY: same validated layout payload.
                    let count = unsafe { (layout.add(8) as *const u32).read_unaligned() };
                    for el in 0..count.min(8) {
                        let Some(el_addr) = (elements as usize).checked_add(el as usize * 32)
                        else {
                            continue;
                        };
                        if elements.is_null()
                            || !readable_range(el_addr as u64, 32usize)
                        {
                            logging::warn(format_args!(
                                "stage=pso_stream_input idx={el} skipped=unreadable"
                            ));
                            continue;
                        }
                        // SAFETY: readable_range validated 32 bytes at raw_el.
                        let raw_el = el_addr as *const u8;
                        // SAFETY: raw_el has 32 validated bytes; first word is
                        // the semantic-name pointer.
                        let sem_ptr =
                            unsafe { (raw_el as *const usize).read_unaligned() } as *const u8;
                        let semantic = if sem_ptr.is_null() {
                            String::new()
                        } else {
                            let mut len = 0usize;
                            while len < 64 {
                                let Some(byte_addr) = (sem_ptr as usize).checked_add(len) else {
                                    break;
                                };
                                if !readable_range(byte_addr as u64, 1) {
                                    break;
                                }
                                // SAFETY: readable_range validated this byte.
                                if unsafe { *(byte_addr as *const u8) } == 0 {
                                    break;
                                }
                                len += 1;
                            }
                            if len == 0 {
                                String::new()
                            } else {
                                // SAFETY: every byte in `sem_ptr..sem_ptr+len`
                                // was validated readable above.
                                let bytes =
                                    unsafe { std::slice::from_raw_parts(sem_ptr, len) };
                                String::from_utf8_lossy(bytes).into_owned()
                            }
                        };
                        // SAFETY: raw_el has 32 validated bytes; the six u32
                        // semantic fields lie at +8..+32.
                        let fields =
                            unsafe { (raw_el.add(8) as *const [u32; 6]).read_unaligned() };
                        logging::warn(format_args!(
                            "stage=pso_stream_input idx={el} sem=\"{semantic}\" sem_index={} format={} slot={} offset={} class={} step={}",
                            fields[0], fields[1], fields[2], fields[3], fields[4], fields[5]
                        ));
                    }
                }
            }
            if let Ok(plan) = build_root_signature_plan(&stages, is_compute, host.probe.mesh_shader_tier != 0) {
                for line in describe_root_signature_plan(&plan) {
                    logging::warn(format_args!("stage=pso_stream_plan {line}"));
                }
            }
        }
        log_pso_failure_and_summary(host, &first_hash_hex, kind, hr, "CreatePipelineState");
    } else {
        if !out.is_null() && !(*out).is_null() {
            // SAFETY: `out` is a valid out pointer written by the original call.
            let pso = unsafe { *out };
            register_pso_root_binding(pso, &stages, root, is_compute, trace_stages);
        }
        log_pso_created_and_summary(host, kind);
    }
    hr
}

unsafe extern "system" fn hook_create_pipeline_state_console(
    this: *mut c_void,
    desc: *const c_void,
    riid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    let _hang_guard = TitleHangDetectorPauseGuard::enter();
    match std::panic::catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: args obey the console device `CreatePipelineState` contract.
        unsafe {
            pipeline_stream_impl(
                this,
                desc as *const D3D12PipelineStateStreamDesc,
                riid,
                out,
            )
        }
    })) {
        Ok(hr) => hr,
        Err(_) => {
            logging::error(format_args!("stage=pso_panic kind=stream_console"));
            E_FAIL
        }
    }
}

unsafe extern "system" fn hook_create_graphics_pipeline_state(
    this: *mut c_void,
    desc: *const GraphicsPipelineStateDesc,
    riid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    let _hang_guard = TitleHangDetectorPauseGuard::enter();
    match std::panic::catch_unwind(AssertUnwindSafe(|| {
        graphics_pso_impl(this, desc, riid, out)
    })) {
        Ok(hr) => hr,
        Err(_) => {
            logging::error(format_args!("stage=pso_panic kind=graphics"));
            E_FAIL
        }
    }
}

unsafe extern "system" fn hook_create_compute_pipeline_state(
    this: *mut c_void,
    desc: *const ComputePipelineStateDesc,
    riid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    let _hang_guard = TitleHangDetectorPauseGuard::enter();
    match std::panic::catch_unwind(AssertUnwindSafe(|| {
        compute_pso_impl(this, desc, riid, out)
    })) {
        Ok(hr) => hr,
        Err(_) => {
            logging::error(format_args!("stage=pso_panic kind=compute"));
            E_FAIL
        }
    }
}

/// Slot 26 (`GetCustomHeapProperties`): the console ABI returns the
/// 20-byte heap-properties struct via a hidden pointer in RCX and passes the
/// device in RDX, while PC `D3D12Core.dll` expects `this` in RCX and the
/// hidden return pointer in RDX. Swapping the first two arguments forwards to
/// the real host method and gives the title host heap properties.
unsafe extern "system" fn hook_get_custom_heap_properties(
    out: *mut c_void,
    this: *mut c_void,
    node_mask: u32,
    heap_type: u32,
) -> *mut c_void {
    if out.is_null() || this.is_null() {
        return out;
    }
    let host = match host() {
        Ok(host) => host,
        Err(_) => return out,
    };
    let original: unsafe extern "system" fn(
        *mut c_void,
        *mut c_void,
        u32,
        u32,
    ) -> *mut c_void = unsafe { std::mem::transmute(host.orig_custom_heap_properties) };
    // SAFETY: the title passed a writable 20-byte out buffer in `out` and the
    // real device object in `this`; `original` is the PC method expecting
    // (this, out, nodeMask, heapType) and returns the out pointer.
    let result = unsafe { original(this, out, node_mask, heap_type) };
    if trace_device_slots_enabled() {
        // SAFETY: the title passes a writable 20-byte D3D12_HEAP_PROPERTIES.
        let words = unsafe { *(out as *const [u32; 5]) };
        logging::info(format_args!(
            "stage=device_hook_custom_heap_properties out=0x{:x} this=0x{:x} node_mask={} heap_type={} result=0x{:x} words={:08x},{:08x},{:08x},{:08x},{:08x}",
            out as usize,
            this as usize,
            node_mask,
            heap_type,
            result as usize,
            words[0],
            words[1],
            words[2],
            words[3],
            words[4]
        ));
    }
    result
}

/// Slot 48: the console layout places `CreateCommandQueueX` here, while PC
/// `ID3D12Device3` puts `OpenExistingHeapFromAddress` in the same slot.
/// The console description is `{kind, flags, engine_or_pipe, queue}`; the PC
/// description is `{type, priority, flags, nodeMask}`. Translate and forward
/// to the real PC `CreateCommandQueue` (slot 8) so the title receives a real
/// host queue object.
#[repr(C)]
#[derive(Clone, Copy)]
struct ConsoleCommandQueueDescX {
    kind: u32,
    flags: u32,
    engine_or_pipe: u32,
    queue: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct PcCommandQueueDesc {
    typ: u32,
    priority: i32,
    flags: u32,
    node_mask: u32,
}

unsafe extern "system" fn hook_create_command_queue_x(
    this: *mut c_void,
    desc: *const ConsoleCommandQueueDescX,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    if this.is_null() || desc.is_null() || iid.is_null() || out.is_null() {
        clear_out(out);
        return E_INVALIDARG;
    }
    clear_out(out);
    let host = match host() {
        Ok(host) => host,
        Err(_) => return E_FAIL,
    };
    // SAFETY: the title passes a readable console queue description.
    let console = unsafe { *desc };
    let pc = PcCommandQueueDesc {
        typ: console.kind,
        priority: 0,
        flags: console.flags,
        node_mask: 1,
    };
    if trace_device_slots_enabled() {
        logging::info(format_args!(
            "stage=device_hook_create_command_queue_x kind={} flags={} engine_or_pipe={} queue={}",
            console.kind, console.flags, console.engine_or_pipe, console.queue
        ));
    }
    let original: unsafe extern "system" fn(
        *mut c_void,
        *const c_void,
        *const GUID,
        *mut *mut c_void,
    ) -> HRESULT = unsafe { std::mem::transmute(host.orig_create_command_queue) };
    // SAFETY: `this` is the real device, `pc` is a valid PC queue desc,
    // `iid` and `out` are the caller's pointers. The returned object is wrapped
    // in the console 38-slot queue COM object (newer/older layout).
    let hr = unsafe {
        console_queue::create_command_queue(
            this,
            &pc as *const _ as *const c_void,
            iid,
            out,
            original,
        )
    };
    if trace_device_slots_enabled() {
        logging::info(format_args!(
            "stage=device_hook_create_command_queue_x_result hr=0x{:08x} out=0x{:x}",
            hr as u32,
            // SAFETY: `out` was checked non-null at entry and remains writable.
            unsafe { *out as usize }
        ));
    }
    hr
}

fn log_create_command_queue_result(hr: HRESULT, out: *mut *mut c_void) {
    if trace_device_slots_enabled() {
        logging::info(format_args!(
            "stage=device_hook_create_command_queue_result hr=0x{:08x} out=0x{:x}",
            hr as u32,
            if out.is_null() {
                0
            } else {
                // SAFETY: `out` is the caller's writable out pointer.
                (unsafe { *out }) as usize
            }
        ));
    }
}

/// Slot 8 `CreateCommandQueue`: same PC/console ABI, so only logs under
/// `ATOLE_TRACE_DEVICE_SLOTS` and forwards to the real method.
unsafe extern "system" fn hook_create_command_allocator(
    this: *mut c_void,
    kind: u32,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    let host = match host() {
        Ok(host) => host,
        Err(_) => return E_FAIL,
    };
    clear_out(out);
    let original: unsafe extern "system" fn(
        *mut c_void,
        u32,
        *const GUID,
        *mut *mut c_void,
    ) -> HRESULT = unsafe { std::mem::transmute(host.original_vtable[SLOT_CREATE_COMMAND_ALLOCATOR]) };
    // SAFETY: forwards the caller's CreateCommandAllocator arguments to the real PC device.
    let hr = unsafe { original(this, kind, iid, out) };
    if trace_mesh_hooks() || trace_device_slots_enabled() {
        static LOGGED: AtomicU64 = AtomicU64::new(0);
        if LOGGED.fetch_add(1, Ordering::Relaxed) < 16 {
            let created = if !out.is_null() {
                // SAFETY: `out` was checked non-null and the call succeeded if hr >= 0.
                unsafe { *out }
            } else {
                ptr::null_mut()
            };
            logging::info(format_args!(
                "stage=create_command_allocator hr=0x{:08x} kind={} out=0x{:x}",
                hr as u32,
                kind,
                created as usize
            ));
        }
    }
    hr
}

unsafe extern "system" fn hook_create_command_queue(
    this: *mut c_void,
    desc: *const PcCommandQueueDesc,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    let host = match host() {
        Ok(host) => host,
        Err(_) => return E_FAIL,
    };
    if trace_device_slots_enabled() {
        let (typ, priority, flags, node_mask) = if desc.is_null() {
            (0, 0, 0, 0)
        } else {
            // SAFETY: callers pass a readable PC queue description.
            let d = unsafe { *desc };
            (d.typ, d.priority, d.flags, d.node_mask)
        };
        logging::info(format_args!(
            "stage=device_hook_create_command_queue typ={typ} priority={priority} flags={flags} node_mask={node_mask}"
        ));
    }
    let original: unsafe extern "system" fn(
        *mut c_void,
        *const c_void,
        *const GUID,
        *mut *mut c_void,
    ) -> HRESULT = unsafe { std::mem::transmute(host.orig_create_command_queue) };
    // SAFETY: args are forwarded unchanged to the real slot 8 method and the
    // returned PC queue is wrapped in the console queue COM object.
    let hr = unsafe {
        console_queue::create_command_queue(
            this,
            desc as *const c_void,
            iid,
            out,
            original,
        )
    };
    log_create_command_queue_result(hr, out);
    hr
}

/// Console slots 57/67 unknown pipeline methods (refs/vodka
// SAFETY: called from console device slots 57/67; pointer arguments are
// validated before dereference and the original slot is forwarded only during
// DXGI swap-chain creation on this thread.
unsafe fn console_unknown_pipeline_slot(
    slot: usize,
    this: *mut c_void,
    a1: *mut c_void,
    a2: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    if crate::presenter::in_swapchain_device_call() {
        if let Some(orig) = original_device_slot(slot) {
            // SAFETY: DXGI invokes the true PC interface slot on this thread;
            // the saved original entry has the matching 4-argument ABI for
            // slots 57/67 (CreateLifetimeTracker / protected-session create).
            let original: unsafe extern "system" fn(
                *mut c_void,
                *mut c_void,
                *const GUID,
                *mut *mut c_void,
            ) -> HRESULT = unsafe { std::mem::transmute(orig) };
            logging::info(format_args!(
                "stage=dxgi_device_forward slot={slot} this=0x{:x} a1=0x{:x} a2=0x{:x} out=0x{:x}",
                this as usize, a1 as usize, a2 as usize, out as usize
            ));
            // SAFETY: `original` is the saved real slot for this live device and
            // `this`/`a1`/`a2`/`out` are the caller's live arguments.
            let hr = unsafe { original(this, a1, a2, out) };
            let result = if hr >= 0 && !out.is_null() {
                // SAFETY: `out` was checked non-null and the successful call
                // wrote a valid COM pointer (or null) into it.
                unsafe { *out as usize }
            } else {
                0
            };
            logging::info(format_args!(
                "stage=dxgi_device_forward_done slot={slot} hr=0x{:08x} result=0x{result:x}",
                hr as u32
            ));
            return hr;
        }
    }
    if !out.is_null() {
        // SAFETY: caller's writable COM out pointer.
        unsafe { *out = ptr::null_mut() };
    }
    static LOGGED: AtomicU64 = AtomicU64::new(0);
    if LOGGED.fetch_add(1, Ordering::Relaxed) < 8 {
        logging::warn(format_args!(
            "stage=console_unknown_pipeline slot={slot} a1=0x{:x} a2=0x{:x} a3=0x{:x}",
            a1 as usize, a2 as usize, out as usize
        ));
    }
    windows_sys::Win32::Foundation::E_NOTIMPL
}

/// `unknown_pipeline`): fail closed with `E_NOTIMPL`.
// SAFETY: COM hook for console device slot 57; forwards the caller's live
// arguments to `console_unknown_pipeline_slot`, which validates them.
unsafe extern "system" fn hook_console_unknown_pipeline_57(
    this: *mut c_void,
    a1: *mut c_void,
    a2: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    // SAFETY: forwards the caller's arguments/out pointer unchanged.
    unsafe { console_unknown_pipeline_slot(57, this, a1, a2, out) }
}

// SAFETY: COM hook for console device slot 67; forwards the caller's live
// arguments to `console_unknown_pipeline_slot`, which validates them.
unsafe extern "system" fn hook_console_unknown_pipeline_67(
    this: *mut c_void,
    a1: *mut c_void,
    a2: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    // SAFETY: forwards the caller's arguments/out pointer unchanged.
    unsafe { console_unknown_pipeline_slot(67, this, a1, a2, out) }
}

/// Console slot 61 `CreateSamplerX` (27-dword console sampler description):
/// translates the console sampler fields to a PC `D3D12_SAMPLER_DESC` and
/// creates the sampler at the translated title descriptor slot.
unsafe extern "system" fn hook_console_create_sampler_x(
    this: *mut c_void,
    desc: *const [u32; 27],
    handle: u64,
) {
    let host = match host() {
        Ok(host) => host,
        Err(_) => return,
    };
    let words = if desc.is_null() {
        None
    } else {
        // SAFETY: non-null 27-dword console sampler description.
        Some(unsafe { *desc })
    };
    // SAFETY: `this` is the live PC device; the handler validates the target
    // descriptor handle before writing.
    unsafe { handle_sampler_x(host, this, words.as_ref(), handle) };
}

/// Console slot 62 `CreateComputePipelineStateX`: forward the leading compute
/// description to the PC method, ignoring the console extension tail.
unsafe extern "system" fn hook_console_create_compute_x(
    this: *mut c_void,
    desc: *const c_void,
    extensions: u32,
    extended: *const u8,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    if trace_mesh_hooks() {
        let source = desc.cast::<ComputePipelineStateDesc>();
        // SAFETY: caller passes a readable console compute description.
        let raw = unsafe { source.as_ref() }.map(|d| {
            (
                d.p_root_signature as usize,
                d.cs.p_shader_bytecode as usize,
                d.cs.bytecode_length,
            )
        });
        let id = unsafe { iid.as_ref() }.map(|g| (g.data1, g.data2, g.data3));
        let words = if desc.is_null() {
            None
        } else {
            // SAFETY: caller passes a readable 56-byte console compute desc
            // followed by its extension tail.
            Some(unsafe { *(desc as *const [u32; 14]) })
        };
        logging::info(format_args!(
            "stage=trace_pipeline op=create_compute_x extensions={extensions} extended=0x{:x} desc={raw:?} words={words:08x?} iid={id:?}",
            extended as usize
        ));
    }
    // Console `CreateComputePipelineStateX` keeps the leading PC compute
    // description and appends console extensions. Route through our PC
    // compute hook so console shader bytecode is translated and cached rather
    // than handed raw to the host D3D12 runtime.
    compute_pso_impl(
        this,
        desc.cast::<ComputePipelineStateDesc>(),
        iid,
        out,
    )
}

/// Console slots 70/71 `CreatePlacedShaderResourceView`/`...UnorderedAccessView`:
/// views over title-placed memory, materialized as UPLOAD shadow buffers for
/// placed buffer views or views of the registered host texture for placed
/// texture views (null descriptor when the bytes/backing are unavailable).
unsafe extern "system" fn hook_console_create_placed_srv(
    this: *mut c_void,
    resource_desc: *const [u32; 14],
    view_desc: *const [u32; 16],
    handle: u64,
) {
    let host = match host() {
        Ok(host) => host,
        Err(_) => return,
    };
    let rwords = if resource_desc.is_null() {
        None
    } else {
        // SAFETY: non-null 14-dword console resource description.
        Some(unsafe { *resource_desc })
    };
    let vwords = if view_desc.is_null() {
        None
    } else {
        // SAFETY: non-null 16-dword console view description.
        Some(unsafe { *view_desc })
    };
    // SAFETY: `this` is the live PC device; the handler validates title VAs
    // and the destination descriptor handle.
    unsafe { handle_placed_view(host, this, false, rwords.as_ref(), vwords.as_ref(), handle) };
}

/// Console slot 71 `CreatePlacedUnorderedAccessView` (see slot 70).
unsafe extern "system" fn hook_console_create_placed_uav(
    this: *mut c_void,
    resource_desc: *const [u32; 14],
    view_desc: *const [u32; 16],
    handle: u64,
) {
    let host = match host() {
        Ok(host) => host,
        Err(_) => return,
    };
    let rwords = if resource_desc.is_null() {
        None
    } else {
        // SAFETY: non-null 14-dword console resource description.
        Some(unsafe { *resource_desc })
    };
    let vwords = if view_desc.is_null() {
        None
    } else {
        // SAFETY: non-null 16-dword console view description.
        Some(unsafe { *view_desc })
    };
    // SAFETY: `this` is the live PC device; the handler validates title VAs
    // and the destination descriptor handle.
    unsafe { handle_placed_view(host, this, true, rwords.as_ref(), vwords.as_ref(), handle) };
}

fn barrier_layout_to_state(layout: u32) -> u32 {
    match layout {
        2 => 0x4,   // RENDER_TARGET
        3 => 0x8,   // UNORDERED_ACCESS
        4 => 0x10,  // DEPTH_WRITE
        5 => 0x20,  // DEPTH_READ
        6 => 0x80,  // PIXEL_SHADER_RESOURCE
        7 => 0x800, // COPY_SOURCE
        8 => 0x400, // COPY_DEST
        _ => 0,
    }
}

/// Logs the distinct large 2D resources created by the title (render target
/// dimension evidence for resolution verification). Bounded to 32 entries.
fn log_large_texture_target(source: &'static str, desc: &mh_d3d12_raw::types::D3D12ResourceDesc) {
    // D3D12_RESOURCE_DIMENSION_TEXTURE2D = 3.
    if desc.dimension != 3 {
        return;
    }
    if desc.width < 640 || desc.height < 360 || desc.width > 8192 || desc.height > 8192 {
        return;
    }
    type TargetKey = (u64, u32, u32, u16, u32);
    static SEEN: std::sync::OnceLock<Mutex<Vec<TargetKey>>> = std::sync::OnceLock::new();
    let seen = SEEN.get_or_init(|| Mutex::new(Vec::new()));
    let mut seen = seen.lock().unwrap_or_else(|e| e.into_inner());
    let key = (desc.width, desc.height, desc.format, desc.mip_levels, desc.flags);
    if seen.len() >= 32 || seen.contains(&key) {
        return;
    }
    seen.push(key);
    logging::info(format_args!(
        "stage=render_target_created source={source} width={} height={} format={} mips={} depth={} flags=0x{:x}",
        desc.width,
        desc.height,
        desc.format,
        desc.mip_levels,
        desc.depth_or_array_size,
        desc.flags
    ));
}

/// Console slot 127 `CreateCommittedResource3`: forwards to PC
/// `CreateCommittedResource` with console-only flags masked and the enhanced
/// barrier layout mapped to a legacy initial state.
#[allow(clippy::too_many_arguments)]
unsafe extern "system" fn hook_console_create_committed3(
    this: *mut c_void,
    heap: *const mh_d3d12_raw::types::D3D12HeapProperties,
    heap_flags: u32,
    desc: *const mh_d3d12_raw::types::D3D12ResourceDesc,
    layout: u32,
    clear: *const c_void,
    protected: *mut c_void,
    castable_count: u32,
    castable: *const u32,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    let host = match host() {
        Ok(host) => host,
        Err(_) => return E_FAIL,
    };
    let original: unsafe extern "system" fn(
        *mut c_void,
        *const mh_d3d12_raw::types::D3D12HeapProperties,
        u32,
        *const mh_d3d12_raw::types::D3D12ResourceDesc,
        u32,
        *const c_void,
        *const GUID,
        *mut *mut c_void,
    ) -> HRESULT = unsafe { std::mem::transmute(host.orig_create_committed_resource) };
    if out.is_null() {
        // SAFETY: caller's writable COM out pointer.
        unsafe { *out = ptr::null_mut() };
    } else {
        crate::api_stats::bump(&crate::api_stats::CREATE_COMMITTED);
    }
    let sanitized = if desc.is_null() {
        None
    } else {
        // SAFETY: caller passes a readable resource description.
        let mut d = unsafe { *desc };
        sanitize_resource_desc(&mut d);
        Some(d)
    };
    let desc_ptr = sanitized.as_ref().map_or(desc, std::ptr::from_ref);
    if let Some(d) = sanitized.as_ref() {
        log_large_texture_target("committed3", d);
    }
    let state = barrier_layout_to_state(layout);
    if trace_mesh_hooks() {
        logging::info(format_args!(
            "stage=trace_resource op=create_committed3 heap=0x{:x} props={:?} heap_flags=0x{heap_flags:x} layout={layout}->{state} desc={:?} clear=0x{:x} castable_count={castable_count} castable=0x{:x} protected=0x{:x}",
            heap as usize,
            heap.as_ref().map(|p| (p.typ, p.cpu_page_property, p.memory_pool_preference, p.creation_node_mask, p.visible_node_mask)),
            sanitized.map(|d| (d.dimension, d.width, d.height, d.depth_or_array_size, d.mip_levels, d.format, d.flags)),
            clear as usize,
            castable as usize,
            protected as usize
        ));
    }
    // Mask console-only heap flags to none for the PC runtime.
    let heap_flags_h = 0u32;
    let _ = heap_flags;
    let (mut hr, heap_choice) = if let Some(sanitized) = sanitized.as_ref() {
        static LOGGED: AtomicBool = AtomicBool::new(false);
        // SAFETY: forwarded to the PC CreateCommittedResource with sanitized
        // descriptions and a legacy initial state.
        unsafe {
            create_committed_resource_cpu_mappable(
                original,
                this,
                heap,
                heap_flags_h,
                sanitized,
                state,
                clear,
                iid,
                out,
                "committed3",
                &LOGGED,
            )
        }
    } else {
        // SAFETY: forwarded to the PC CreateCommittedResource with sanitized
        // descriptions and a legacy initial state.
        (
            unsafe { original(this, heap, heap_flags_h, desc_ptr, state, clear, iid, out) },
            ConsoleHeapChoice::Default,
        )
    };
    if hr >= 0 && !out.is_null() {
        // The raw console description sizes the title-allocator reservation.
        match unsafe { allocate_title_resource_memory(this, heap, desc) } {
            Err(error) => {
                // SAFETY: original succeeded and returned a live host resource in `out`.
                release_com_resource(unsafe { *out });
                // SAFETY: out is writable.
                unsafe { *out = ptr::null_mut() };
                hr = error;
            }
            Ok(allocation) => {
                let created = unsafe { *out };
                if !created.is_null() {
                    let requested_heap = unsafe { heap.as_ref() }
                        .map_or(mh_d3d12_raw::types::D3D12_HEAP_TYPE_DEFAULT, |p| p.typ);
                    let final_heap = final_heap_type_for_telemetry(requested_heap, heap_choice);
                    if let Some(d) = sanitized.as_ref() {
                        // SAFETY: `this` is the live host device and `d` is valid.
                        let bytes = unsafe { resource_allocation_info(this, d) }
                            .map_or(d.width, |info| info.size_in_bytes);
                        record_heap_allocation(final_heap, bytes);
                    }
                    if let Some(allocation) = allocation {
                        record_title_resource_allocation(created as usize, allocation);
                        // SAFETY: `created` is the live title resource created above.
                        unsafe { install_tracked_resource_release_hook(created) };
                    }
                    if let Some(d) = sanitized.as_ref() {
                        if is_tracked_buffer_desc(d) {
                            let gpu_va = unsafe { resource_gpu_va(created) };
                            // SAFETY: `created` is the live resource created above.
                            unsafe {
                                register_title_tracked_buffer(
                                    created,
                                    gpu_va,
                                    d.width,
                                    final_heap
                                        == mh_d3d12_raw::types::D3D12_HEAP_TYPE_UPLOAD,
                                );
                            }
                        }
                    }
                }
            }
        }
    }
    if trace_mesh_hooks() || hr < 0 {
        let gpu_va = if hr >= 0 && !out.is_null() {
            unsafe { resource_gpu_va(*out) }
        } else {
            0
        };
        logging::info(format_args!(
            "stage=trace_resource op=create_committed3_done hr=0x{:08x} out=0x{:x} gpu_va=0x{gpu_va:x}",
            hr as u32,
            if out.is_null() { 0 } else { (unsafe { *out }) as usize }
        ));
    }
    check_device_removed("create_committed3", || {
        format!("hr=0x{:08x}", hr as u32)
    });
    hr
}

/// Fail-closed default for console-only device slots that are not yet hooked.
unsafe extern "system" fn hook_console_device_unimplemented(
    _this: *mut c_void,
    a1: usize,
    a2: usize,
    a3: usize,
    a4: usize,
) -> isize {
    static LOGGED: AtomicBool = AtomicBool::new(false);
    if !LOGGED.swap(true, Ordering::Relaxed) {
        logging::warn(format_args!(
            "stage=console_device_slot_unimplemented a1=0x{a1:x} a2=0x{a2:x} a3=0x{a3:x} a4=0x{a4:x}"
        ));
    }
    E_NOTIMPL as isize
}

/// Console slot 69 debug error filter (refs/vodka `object::ignore`).
unsafe extern "system" fn hook_console_debug_filter() -> HRESULT {
    windows_sys::Win32::Foundation::S_OK
}

/// Console-registered page pools (64 KiB pages the title can map by index).
/// Handles are index plus one, matching `refs/victory-rx580`.
static CONSOLE_PAGE_POOLS: Mutex<Vec<Option<(u64, u32)>>> = Mutex::new(Vec::new());

/// Console slot 74 `RegisterPagePoolX(address, page_count, handle_out)`.
unsafe extern "system" fn hook_console_register_page_pool(
    _this: *mut c_void,
    address: u64,
    pages: u32,
    out: *mut usize,
) -> HRESULT {
    const PAGE_BYTES: u64 = 64 * 1024;
    if out.is_null() || pages == 0 || address == 0 || !address.is_multiple_of(PAGE_BYTES) {
        return E_INVALIDARG;
    }
    let mut pools = CONSOLE_PAGE_POOLS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let handle = pools.len() + 1;
    pools.push(Some((address, pages)));
    // SAFETY: checked non-null; the title passes room for a handle.
    unsafe { out.write(handle) };
    logging::info(format_args!(
        "stage=page_pool_registered address=0x{address:x} pages={pages} bytes={} handle={handle}",
        u64::from(pages) * PAGE_BYTES
    ));
    windows_sys::Win32::Foundation::S_OK
}

/// Console slot 75 `UnregisterPagePoolX(handle)`.
unsafe extern "system" fn hook_console_unregister_page_pool(
    _this: *mut c_void,
    handle: usize,
) -> HRESULT {
    let mut pools = CONSOLE_PAGE_POOLS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    match handle
        .checked_sub(1)
        .and_then(|index| pools.get_mut(index))
    {
        Some(pool @ Some(_)) => {
            *pool = None;
            logging::info(format_args!(
                "stage=page_pool_unregistered handle={handle} remaining={}",
                pools.iter().filter(|p| p.is_some()).count()
            ));
            windows_sys::Win32::Foundation::S_OK
        }
        _ => E_INVALIDARG,
    }
}

/// Console slot 133 `CreateResourceAtAddress` (Xbox virtual-address-backed
/// resource). Logged and refused until a resource-address virtualization layer
/// exists; never jump past the table.
unsafe extern "system" fn hook_console_create_at_address(
    this: *mut c_void,
    address: u64,
    desc: *const c_void,
    layout: u32,
    clear: *const c_void,
    _iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    if !out.is_null() {
        // SAFETY: `out` is the caller's writable COM out pointer.
        unsafe { *out = ptr::null_mut() };
    }
    if this.is_null() || desc.is_null() || out.is_null() {
        return E_INVALIDARG;
    }
    crate::api_stats::bump(&crate::api_stats::CREATE_AT_ADDRESS);
    let host = match host() {
        Ok(host) => host,
        Err(_) => return E_FAIL,
    };
    // Console resource description matches the PC 56-byte layout.
    // SAFETY: caller passes a readable resource description.
    let mut d = unsafe { *(desc as *const mh_d3d12_raw::types::D3D12ResourceDesc) };
    let raw_desc = d;
    let console_flags = d.flags;
    let raw_console_layout = d.layout;
    if trace_mesh_hooks() {
        static CALLS: AtomicU64 = AtomicU64::new(0);
        if CALLS.fetch_add(1, Ordering::Relaxed) < 64 {
            logging::info(format_args!(
                "stage=console_create_at_address_call address=0x{address:x} dim={} width={} height={} mips={} fmt={} flags=0x{console_flags:x} layout={layout}",
                d.dimension, d.width, d.height, d.mip_levels, d.format
            ));
        }
    }
    // Host only accepts PC resource flags/layouts; drop console-only encodings.
    sanitize_resource_desc(&mut d);
    log_large_texture_target("at_address", &d);
    // SAFETY: `this` is the live hooked host device for this call and the
    // raw description is a valid local console description.
    let lazy_commit_bytes =
        match unsafe { console_resource_allocation_info(this, &raw_desc) } {
            Some(info) => info.size_in_bytes as usize,
            None if d.dimension
                == mh_d3d12_raw::types::D3D12_RESOURCE_DIMENSION_BUFFER =>
            {
                d.width as usize
            }
            None => {
                logging::warn(format_args!(
                    "stage=console_at_address_allocation_info_failed address=0x{address:x} dim={} width={}",
                    d.dimension, d.width
                ));
                return windows_sys::Win32::Foundation::E_OUTOFMEMORY;
            }
        };
    if !crate::memory::ensure_lazy_commit_range(address as usize, lazy_commit_bytes) {
        logging::warn(format_args!(
            "stage=console_at_address_lazy_commit_failed address=0x{address:x} bytes={lazy_commit_bytes}"
        ));
        return windows_sys::Win32::Foundation::E_OUTOFMEMORY;
    }
    let mapped_clear = remap_clear_value(clear, d.format, d.flags);
    let clear_ptr = mapped_clear
        .as_ref()
        .map_or(clear, |cv| (cv as *const AlignedClearValue).cast::<c_void>());
    let mut upload_desc = d;
    let linear_texture = raw_console_layout == 0x100 || raw_console_layout == 1;
    let heap_choice = choose_console_resource_heap_for_origin(
        &mut upload_desc,
        mh_d3d12_raw::types::D3D12_HEAP_TYPE_DEFAULT,
        mh_d3d12_raw::types::D3D12_RESOURCE_STATE_COMMON,
        ConsoleResourceOrigin::CreateAtAddress { linear_texture },
    );
    let original: unsafe extern "system" fn(
        *mut c_void,
        *const mh_d3d12_raw::types::D3D12HeapProperties,
        u32,
        *const mh_d3d12_raw::types::D3D12ResourceDesc,
        u32,
        *const c_void,
        *const GUID,
        *mut *mut c_void,
    ) -> HRESULT = unsafe { std::mem::transmute(host.orig_create_committed_resource) };
    let mut created = ptr::null_mut();
    let mut final_desc = d;
    let mut used_kind = "default";
    let hr = if let Some((transfer_heap, transfer_state, kind)) = cpu_mappable_heap(heap_choice) {
        static LOGGED: AtomicBool = AtomicBool::new(false);
        if !LOGGED.swap(true, Ordering::Relaxed) {
            logging::info(format_args!(
                "stage=console_at_address_heap kind={kind} path=create_at_address"
            ));
        }
        final_desc = upload_desc;
        // SAFETY: `this` is the real PC device, `transfer_heap`/`upload_desc`
        // are valid host CPU-visible heap descriptions and `created` is a
        // writable out pointer. The console resource IID is replaced by the
        // host ID3D12Resource IID.
        let mut hr = unsafe {
            original(
                this,
                &transfer_heap,
                0,
                &upload_desc,
                transfer_state,
                clear_ptr,
                &mh_d3d12_raw::guids::IID_ID3D12_RESOURCE,
                &mut created,
            )
        };
        if hr >= 0 {
            used_kind = kind;
        } else {
            logging::warn(format_args!(
                "stage=console_at_address_fallback hr=0x{:08x} address=0x{address:x} dim={} width={}",
                hr as u32, d.dimension, d.width
            ));
            created = ptr::null_mut();
            let heap = default_heap_properties();
            final_desc = d;
            // SAFETY: fallback to the real default-heap committed resource
            // with the sanitized description and a fresh out pointer.
            hr = unsafe {
                original(
                    this,
                    &heap,
                    0,
                    &d,
                    mh_d3d12_raw::types::D3D12_RESOURCE_STATE_COMMON,
                    clear_ptr,
                    &mh_d3d12_raw::guids::IID_ID3D12_RESOURCE,
                    &mut created,
                )
            };
        }
        hr
    } else {
        let heap = default_heap_properties();
        // SAFETY: `this` is the real PC device, `heap`/`d` are valid host
        // descriptions and `created` is a writable out pointer. The console
        // resource IID is replaced by the host ID3D12Resource IID.
        unsafe {
            original(
                this,
                &heap,
                0,
                &d,
                mh_d3d12_raw::types::D3D12_RESOURCE_STATE_COMMON,
                clear_ptr,
                &mh_d3d12_raw::guids::IID_ID3D12_RESOURCE,
                &mut created,
            )
        }
    };
    if hr >= 0 && !created.is_null() {
        if used_kind == "uma" {
            // SAFETY: created is the live CPU-visible UMA texture.
            unsafe { wrap_mapped_texture(created, &final_desc, address) };
        }
        // SAFETY: `created` is the live resource just created by this device
        // and the raw description is a readable local console description.
        let backing_size = match unsafe { console_resource_allocation_info(this, &raw_desc) } {
            Some(info) => info.size_in_bytes,
            None if final_desc.dimension
                == mh_d3d12_raw::types::D3D12_RESOURCE_DIMENSION_BUFFER =>
            {
                final_desc.width
            }
            None => {
                logging::warn(format_args!(
                    "stage=console_at_address_backing_info_failed address=0x{address:x} dim={} width={}",
                    final_desc.dimension, final_desc.width
                ));
                release_com_resource(created);
                return windows_sys::Win32::Foundation::E_OUTOFMEMORY;
            }
        };
        let final_heap_type = match used_kind {
            "upload" => mh_d3d12_raw::types::D3D12_HEAP_TYPE_UPLOAD,
            "uma" => mh_d3d12_raw::types::D3D12_HEAP_TYPE_CUSTOM,
            _ => mh_d3d12_raw::types::D3D12_HEAP_TYPE_DEFAULT,
        };
        if used_kind == "default" {
            // SAFETY: `created` is a live `DEFAULT`-heap resource backed by
            // title virtual memory `[address, address + backing_size)`.
            unsafe {
                wrap_title_va_mapped_resource(
                    created,
                    address,
                    backing_size,
                    final_desc.dimension,
                    linear_texture,
                );
            }
        }
        record_heap_allocation(final_heap_type, backing_size);
        // SAFETY: `out` is the caller's writable out pointer.
        unsafe { *out = created };
        // SAFETY: `created` is a live resource; the registry takes its own
        // owning COM reference.
        crate::mh_bridge::register_title_va_backing(
            address,
            backing_size,
            created,
            &final_desc,
        );
        // SAFETY: `created` is the live resource just created; the chained
        // Release hook balances the registry reference once the title drops
        // the resource, for textures as well as buffers.
        unsafe { install_tracked_resource_release_hook(created) };
        if is_tracked_buffer_desc(&final_desc) {
            // Tracked buffers are keyed by the title VA (root args use it),
            // with the final heap classification (possibly rewritten upload).
            // SAFETY: `created` is the live buffer resource just created.
            unsafe {
                register_title_tracked_buffer(
                    created,
                    address,
                    final_desc.width,
                    used_kind == "upload",
                );
            }
        }
        // SAFETY: `host` is the live host state, `this` is the live PC device
        // and `created` is the live resource registered above. Replay only
        // matches pending placed texture views when the exact base address
        // belongs to a non-buffer resource.
        unsafe {
            replay_pending_placed_texture_views(host, this, address, final_desc.dimension);
        }
        check_device_removed("create_at_address", || {
            format!(
                "address=0x{address:x} dim={} width={} height={} mips={} fmt={} heap={used_kind}",
                final_desc.dimension,
                final_desc.width,
                final_desc.height,
                final_desc.mip_levels,
                final_desc.format
            )
        });
        if trace_mesh_hooks() {
            logging::info(format_args!(
                "stage=console_create_at_address_ok address=0x{address:x} width={} height={} mips={} fmt={} dim={} flags=0x{console_flags:x} layout={layout} out=0x{:x} gpu_va=0x{:x} heap={}",
                final_desc.width,
                final_desc.height,
                final_desc.mip_levels,
                final_desc.format,
                final_desc.dimension,
                created as usize,
                // SAFETY: `created` is the non-null live resource created above.
                unsafe { resource_gpu_va(created) },
                used_kind
            ));
        }
        return windows_sys::Win32::Foundation::S_OK;
    }
    log_device_removed_reason(hr);
    logging::warn(format_args!(
        "stage=console_create_at_address_failed hr=0x{:08x} address=0x{address:x} dim={} width={} flags=0x{console_flags:x}",
        hr as u32, final_desc.dimension, final_desc.width
    ));
    hr
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct AllocationInfo {
    size_in_bytes: u64,
    alignment: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct AllocationInfo1 {
    offset: u64,
    alignment: u64,
    size: u64,
}

/// Console allocation info for a raw console description: the console
/// footprint when known (`refs/vodka` `resource::footprint`), else the host
/// device's own allocation info.
unsafe fn console_resource_allocation_info(
    this: *mut c_void,
    raw: &mh_d3d12_raw::types::D3D12ResourceDesc,
) -> Option<AllocationInfo> {
    let desc = crate::hle::xg::resource_desc_from_raw(raw);
    if let Some((size_in_bytes, alignment)) = crate::hle::xg::allocation_footprint(&desc) {
        return Some(AllocationInfo {
            size_in_bytes,
            alignment,
        });
    }
    // SAFETY: `this` is the live host device and `raw` is a readable resource
    // description; `resource_allocation_info` sanitizes its own copy.
    unsafe { resource_allocation_info(this, raw as *const _) }
}

fn log_console_allocation_info_unknown(
    op: &str,
    descs: &[crate::hle::xg::ResourceDesc],
) {
    static LOGGED: AtomicU64 = AtomicU64::new(0);
    if LOGGED.fetch_add(1, Ordering::Relaxed) < 8 {
        let first = descs.first().map(|d| {
            (
                d.dimension,
                d.width,
                d.height,
                d.depth_or_array,
                d.mips,
                d.format,
                d.layout,
                d.flags,
            )
        });
        logging::warn(format_args!(
            "stage=console_allocation_info_unknown op={op} count={} first={first:?}",
            descs.len()
        ));
    }
}

/// Console slot 108 `GetResourceAllocationInfo2`: returns the console
/// footprint of the described resources placed one after another (the same
/// contract as `refs/vodka` `resource::allocation_info2`), telling where each
/// goes through `each`.
unsafe extern "system" fn hook_console_get_resource_allocation_info2(
    out: *mut AllocationInfo,
    this: *mut c_void,
    visible_node_mask: u32,
    count: u32,
    descs: *const mh_d3d12_raw::types::D3D12ResourceDesc1,
    each: *mut AllocationInfo1,
) -> *mut AllocationInfo {
    let _ = (this, visible_node_mask);
    if out.is_null() {
        return out;
    }
    crate::api_stats::bump(&crate::api_stats::ALLOC_INFO);
    let list: Vec<mh_d3d12_raw::types::D3D12ResourceDesc1> = if descs.is_null() || count == 0 {
        Vec::new()
    } else {
        // SAFETY: caller passes `count` readable console resource descriptions.
        unsafe { std::slice::from_raw_parts(descs, count as usize) }.to_vec()
    };
    let console: Vec<crate::hle::xg::ResourceDesc> = list
        .iter()
        .map(crate::hle::xg::resource_desc_from_raw1)
        .collect();
    match crate::hle::xg::place_allocations(&console) {
        Some(placed) => {
            if !each.is_null() {
                for (i, one) in placed.each.iter().enumerate() {
                    // SAFETY: caller passes `count` writable placement entries.
                    unsafe {
                        *each.add(i) = AllocationInfo1 {
                            offset: one.offset,
                            alignment: one.alignment,
                            size: one.size,
                        }
                    };
                }
            }
            // SAFETY: `out` was checked non-null.
            unsafe {
                *out = AllocationInfo {
                    size_in_bytes: placed.size,
                    alignment: placed.alignment,
                }
            };
            if trace_mesh_hooks() {
                static LOGGED: AtomicU64 = AtomicU64::new(0);
                if LOGGED.fetch_add(1, Ordering::Relaxed) < 16 {
                    logging::info(format_args!(
                        "stage=console_allocation_info op=alloc_info2 count={} size={} alignment=0x{:x}",
                        console.len(),
                        placed.size,
                        placed.alignment
                    ));
                }
            }
        }
        None => {
            log_console_allocation_info_unknown("alloc_info2", &console);
            if !each.is_null() {
                for i in 0..console.len() {
                    // SAFETY: `i < count`, inside the caller's array.
                    unsafe {
                        *each.add(i) = AllocationInfo1 {
                            offset: u64::MAX,
                            alignment: 0,
                            size: u64::MAX,
                        }
                    };
                }
            }
            // SAFETY: `out` was checked non-null.
            unsafe {
                *out = AllocationInfo {
                    size_in_bytes: u64::MAX,
                    alignment: 0,
                }
            };
        }
    }
    out
}

/// Bytes and alignment of a committed resource, as the host sees it.
unsafe fn resource_allocation_info(
    this: *mut c_void,
    desc: *const mh_d3d12_raw::types::D3D12ResourceDesc,
) -> Option<AllocationInfo> {
    let host = host().ok()?;
    let desc = unsafe { desc.as_ref() }?;
    let mut sanitized = *desc;
    sanitize_resource_desc(&mut sanitized);
    let original: unsafe extern "system" fn(
        *mut c_void,
        *mut AllocationInfo,
        u32,
        u32,
        *const mh_d3d12_raw::types::D3D12ResourceDesc,
    ) = unsafe {
        std::mem::transmute(host.original_vtable[SLOT_GET_RESOURCE_ALLOCATION_INFO])
    };
    let mut info = AllocationInfo::default();
    // SAFETY: single-node host; slot 25 is PC GetResourceAllocationInfo with
    // the hidden sret pointer in rdx and `VisibleMask = 1`.
    unsafe { original(this, &mut info, 1, 1, &sanitized) };
    if info.size_in_bytes == u64::MAX && sanitized.flags != 0 {
        let mut stripped = sanitized;
        stripped.flags = 0;
        let mut retry = AllocationInfo::default();
        // SAFETY: same live device and description with PC-compatible flags.
        unsafe { original(this, &mut retry, 1, 1, &stripped) };
        if retry.size_in_bytes != u64::MAX && retry.size_in_bytes != 0 {
            info = retry;
        }
    }
    (info.size_in_bytes != 0 && info.size_in_bytes != u64::MAX && info.alignment != 0)
        .then_some(info)
}

/// Matches the console runtime's resource allocation attributes: allocator id
/// (bits 16-23, graphics allocator 128), page size (bits 14-15), alignment as
/// log2 (bits 24-28) and memory type (bits 29-32).
fn resource_allocator_attributes(info: AllocationInfo, heap_kind: u32) -> u64 {
    const GRAPHICS_ALLOCATOR: u64 = 128 << 16;
    const DEFAULT_HEAP: u32 = 1;
    let pages: u64 = if info.size_in_bytes >= 2 << 20 { 2 } else { 1 };
    let memory: u64 = if heap_kind == DEFAULT_HEAP { 1 } else { 3 };
    let alignment = u64::from(info.alignment.max(1).trailing_zeros());
    GRAPHICS_ALLOCATOR | (pages << 14) | (alignment << 24) | (memory << 29)
}

/// Title-allocator reservation still owned by a live title resource.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TitleResourceAllocation {
    ptr: usize,
    attributes: u64,
}

/// Maps each live title resource pointer to the title-allocator reservations
/// created for it. Entries are removed and freed from the resource's chained
/// `Release` hook when its final reference goes away.
fn title_resource_allocations(
) -> &'static std::sync::Mutex<HashMap<usize, Vec<TitleResourceAllocation>>> {
    static ALLOCATIONS: std::sync::OnceLock<
        std::sync::Mutex<HashMap<usize, Vec<TitleResourceAllocation>>>,
    > = std::sync::OnceLock::new();
    ALLOCATIONS.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

fn insert_title_resource_allocation_into(
    map: &mut HashMap<usize, Vec<TitleResourceAllocation>>,
    resource: usize,
    allocation: TitleResourceAllocation,
) {
    if resource == 0 || allocation.ptr == 0 {
        return;
    }
    map.entry(resource).or_default().push(allocation);
}

fn take_title_resource_allocations_from(
    map: &mut HashMap<usize, Vec<TitleResourceAllocation>>,
    resource: usize,
) -> Vec<TitleResourceAllocation> {
    map.remove(&resource).unwrap_or_default()
}

fn record_title_resource_allocation(resource: usize, allocation: TitleResourceAllocation) {
    if resource == 0 || allocation.ptr == 0 {
        return;
    }
    insert_title_resource_allocation_into(
        &mut title_resource_allocations()
            .lock()
            .unwrap_or_else(|e| e.into_inner()),
        resource,
        allocation,
    );
}

/// Frees every title-allocator reservation associated with `resource` and
/// returns how many were released. Called once from the chained `Release`
/// finalization, outside all registry locks.
fn free_title_resource_allocations_for(resource: usize) -> usize {
    let taken = {
        let mut map = title_resource_allocations()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        take_title_resource_allocations_from(&mut map, resource)
    };
    let count = taken.len();
    for allocation in taken {
        crate::hle::xmem::XMemFree(allocation.ptr as *mut c_void, allocation.attributes);
    }
    count
}

fn release_com_resource(resource: *mut c_void) {
    if resource.is_null() {
        return;
    }
    // SAFETY: a successful D3D12 creation returned a live COM object whose
    // first word is its vtable; slot 2 is IUnknown::Release.
    unsafe {
        let vtbl = *(resource as *const *const usize);
        if !vtbl.is_null() {
            let release: unsafe extern "system" fn(*mut c_void) -> u32 =
                std::mem::transmute(*vtbl.add(2));
            release(resource);
        }
    }
}

/// Reserves the title-allocator memory for a committed resource, mirroring
/// the console runtime. `desc` is the title's raw console description (the
/// console footprint sizes the reservation, as on the console). Returns
/// `Err(E_OUTOFMEMORY)` if the title allocator refuses the allocation (the
/// caller releases the host resource).
unsafe fn allocate_title_resource_memory(
    this: *mut c_void,
    heap: *const mh_d3d12_raw::types::D3D12HeapProperties,
    desc: *const mh_d3d12_raw::types::D3D12ResourceDesc,
) -> Result<Option<TitleResourceAllocation>, HRESULT> {
    // SAFETY: `desc` is the caller's readable console description (or null).
    let Some(raw) = (unsafe { desc.as_ref() }) else {
        return Ok(None);
    };
    // SAFETY: `this` is the live hooked host device.
    let Some(info) = (unsafe { console_resource_allocation_info(this, raw) }) else {
        return Ok(None);
    };
    let heap_kind = unsafe { heap.as_ref() }.map_or(1, |p| p.typ);
    let attributes = resource_allocator_attributes(info, heap_kind);
    // SAFETY: the title allocator routine is bound through HLE XMemAlloc; its
    // arguments are the resource footprint and console attributes.
    let ptr = CrateXMemAlloc(info.size_in_bytes as usize, attributes);
    if ptr.is_null() {
        logging::warn(format_args!(
            "stage=title_resource_memory_failed size={} align=0x{:x} attributes=0x{attributes:x}",
            info.size_in_bytes, info.alignment
        ));
        return Err(windows_sys::Win32::Foundation::E_OUTOFMEMORY);
    }
    if trace_mesh_hooks() {
        logging::info(format_args!(
            "stage=title_resource_memory ptr=0x{:x} size={} align=0x{:x} attributes=0x{attributes:x}",
            ptr as usize, info.size_in_bytes, info.alignment
        ));
    }
    Ok(Some(TitleResourceAllocation {
        ptr: ptr as usize,
        attributes,
    }))
}

use crate::hle::xmem::XMemAlloc as CrateXMemAlloc;

/// Slot 25 `GetResourceAllocationInfo`: returns the console footprint of the
/// described resources placed one after another (`refs/vodka`
/// `resource::allocation_info`) through the hidden sret pointer in `rcx`.
unsafe extern "system" fn hook_get_resource_allocation_info(
    out: *mut AllocationInfo,
    this: *mut c_void,
    visible_node_mask: u32,
    count: u32,
    descs: *const mh_d3d12_raw::types::D3D12ResourceDesc,
) {
    let _ = (this, visible_node_mask);
    if out.is_null() {
        return;
    }
    let list: Vec<mh_d3d12_raw::types::D3D12ResourceDesc> = if descs.is_null() || count == 0 {
        Vec::new()
    } else {
        // SAFETY: caller passes `count` readable console resource descriptions.
        unsafe { std::slice::from_raw_parts(descs, count as usize) }.to_vec()
    };
    crate::api_stats::bump(&crate::api_stats::ALLOC_INFO);
    let console: Vec<crate::hle::xg::ResourceDesc> = list
        .iter()
        .map(crate::hle::xg::resource_desc_from_raw)
        .collect();
    match crate::hle::xg::place_allocations(&console) {
        Some(placed) => {
            // SAFETY: `out` was checked non-null.
            unsafe {
                *out = AllocationInfo {
                    size_in_bytes: placed.size,
                    alignment: placed.alignment,
                }
            };
            if trace_mesh_hooks() {
                static LOGGED: AtomicU64 = AtomicU64::new(0);
                if LOGGED.fetch_add(1, Ordering::Relaxed) < 16 {
                    logging::info(format_args!(
                        "stage=console_allocation_info op=alloc_info count={} size={} alignment=0x{:x}",
                        console.len(),
                        placed.size,
                        placed.alignment
                    ));
                }
            }
        }
        None => {
            log_console_allocation_info_unknown("alloc_info", &console);
            // SAFETY: `out` was checked non-null.
            unsafe {
                *out = AllocationInfo {
                    size_in_bytes: u64::MAX,
                    alignment: 0,
                }
            };
        }
    }
}

/// Slot 27 `CreateCommittedResource`: logs arguments and forwards.
unsafe extern "system" fn hook_create_committed_resource(
    this: *mut c_void,
    heap: *const mh_d3d12_raw::types::D3D12HeapProperties,
    heap_flags: u32,
    desc: *const mh_d3d12_raw::types::D3D12ResourceDesc,
    initial_state: u32,
    clear: *const c_void,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    crate::api_stats::bump(&crate::api_stats::CREATE_COMMITTED);
    let host = match host() {
        Ok(host) => host,
        Err(_) => return E_FAIL,
    };
    let original: unsafe extern "system" fn(
        *mut c_void,
        *const mh_d3d12_raw::types::D3D12HeapProperties,
        u32,
        *const mh_d3d12_raw::types::D3D12ResourceDesc,
        u32,
        *const c_void,
        *const GUID,
        *mut *mut c_void,
    ) -> HRESULT =
        unsafe { std::mem::transmute(host.original_vtable[SLOT_CREATE_COMMITTED_RESOURCE]) };
    if trace_mesh_hooks() {
        let hp = unsafe { heap.as_ref() };
        let d = unsafe { desc.as_ref() };
        logging::info(format_args!(
            "stage=trace_resource op=create_committed heap_kind={:?} heap_flags=0x{heap_flags:x} dim={:?} w={:?} h={:?} fmt={:?} flags={:?} state={initial_state} clear=0x{:x}",
            hp.map(|h| h.typ),
            d.map(|d| d.dimension),
            d.map(|d| d.width),
            d.map(|d| d.height),
            d.map(|d| d.format),
            d.map(|d| d.flags),
            clear as usize
        ));
    }
    let sanitized = if desc.is_null() {
        None
    } else {
        // SAFETY: caller passes a readable resource description.
        let mut d = unsafe { *desc };
        sanitize_resource_desc(&mut d);
        Some(d)
    };
    let desc_ptr = sanitized.as_ref().map_or(desc, std::ptr::from_ref);
    if let Some(d) = sanitized.as_ref() {
        log_large_texture_target("committed", d);
    }
    let (mut hr, heap_choice) = if let Some(sanitized) = sanitized.as_ref() {
        static LOGGED: AtomicBool = AtomicBool::new(false);
        // SAFETY: `original` is the real committed-resource method and all
        // pointers follow its contract.
        unsafe {
            create_committed_resource_cpu_mappable(
                original,
                this,
                heap,
                heap_flags,
                sanitized,
                initial_state,
                clear,
                iid,
                out,
                "committed",
                &LOGGED,
            )
        }
    } else {
        // SAFETY: arguments are forwarded unchanged.
        (
            unsafe {
                original(
                    this,
                    heap,
                    heap_flags,
                    desc_ptr,
                    initial_state,
                    clear,
                    iid,
                    out,
                )
            },
            ConsoleHeapChoice::Default,
        )
    };
    if hr >= 0 && !out.is_null() {
        // The raw console description sizes the title-allocator reservation.
        match unsafe { allocate_title_resource_memory(this, heap, desc) } {
            Err(error) => {
                // SAFETY: original succeeded and returned a live host resource in `out`.
                release_com_resource(unsafe { *out });
                // SAFETY: out is writable.
                unsafe { *out = ptr::null_mut() };
                hr = error;
            }
            Ok(allocation) => {
                let created = unsafe { *out };
                if !created.is_null() {
                    let requested_heap = unsafe { heap.as_ref() }
                        .map_or(mh_d3d12_raw::types::D3D12_HEAP_TYPE_DEFAULT, |p| p.typ);
                    let final_heap = final_heap_type_for_telemetry(requested_heap, heap_choice);
                    if let Some(d) = sanitized.as_ref() {
                        // SAFETY: `this` is the live host device and `d` is valid.
                        let bytes = unsafe { resource_allocation_info(this, d) }
                            .map_or(d.width, |info| info.size_in_bytes);
                        record_heap_allocation(final_heap, bytes);
                    }
                    if let Some(allocation) = allocation {
                        record_title_resource_allocation(created as usize, allocation);
                        // SAFETY: `created` is the live title resource created above.
                        unsafe { install_tracked_resource_release_hook(created) };
                    }
                    if let Some(d) = sanitized.as_ref() {
                        if is_tracked_buffer_desc(d) {
                            let gpu_va = unsafe { resource_gpu_va(created) };
                            // SAFETY: `created` is the live resource created above.
                            unsafe {
                                register_title_tracked_buffer(
                                    created,
                                    gpu_va,
                                    d.width,
                                    final_heap
                                        == mh_d3d12_raw::types::D3D12_HEAP_TYPE_UPLOAD,
                                );
                            }
                        }
                    }
                }
            }
        }
    }
    if trace_mesh_hooks() || hr < 0 {
        let gpu_va = if hr >= 0 && !out.is_null() {
            unsafe { resource_gpu_va(*out) }
        } else {
            0
        };
        logging::info(format_args!(
            "stage=trace_resource op=create_committed_done hr=0x{:08x} out=0x{:x} gpu_va=0x{gpu_va:x}",
            hr as u32,
            if out.is_null() { 0 } else { (unsafe { *out }) as usize }
        ));
    }
    if hr < 0 {
        log_device_removed_reason(hr);
    } else {
        if !out.is_null() {
            // SAFETY: original succeeded and filled `out` with a live resource.
            unsafe { wrap_map_probe_diag(*out, sanitized.as_ref(), "committed") };
        }
        check_device_removed("create_committed", || {
            format!(
                "out=0x{:x}",
                if out.is_null() { 0 } else { (unsafe { *out }) as usize }
            )
        });
    }
    hr
}

/// Slot 28 `CreateHeap`: logs the console/PC heap description and forwards.
unsafe extern "system" fn hook_create_heap(
    this: *mut c_void,
    desc: *const mh_d3d12_raw::types::D3D12HeapDesc,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    let host = match host() {
        Ok(host) => host,
        Err(_) => return E_FAIL,
    };
    let original: unsafe extern "system" fn(
        *mut c_void,
        *const mh_d3d12_raw::types::D3D12HeapDesc,
        *const GUID,
        *mut *mut c_void,
    ) -> HRESULT = unsafe { std::mem::transmute(host.original_vtable[SLOT_CREATE_HEAP]) };
    if trace_mesh_hooks() {
        if let Some(d) = unsafe { desc.as_ref() } {
            logging::info(format_args!(
                "stage=trace_resource op=create_heap size={} kind={} cpu_pages={} pool={} align=0x{:x} flags=0x{:x}",
                d.size_in_bytes,
                d.properties.typ,
                d.properties.cpu_page_property,
                d.properties.memory_pool_preference,
                d.alignment,
                d.flags
            ));
        } else {
            logging::info(format_args!("stage=trace_resource op=create_heap desc=null"));
        }
    }
    let hr = unsafe { original(this, desc, iid, out) };
    if trace_mesh_hooks() || hr < 0 {
        logging::info(format_args!(
            "stage=trace_resource op=create_heap_done hr=0x{:08x} out=0x{:x}",
            hr as u32,
            if out.is_null() { 0 } else { (unsafe { *out }) as usize }
        ));
    }
    check_device_removed("create_heap", || format!("hr=0x{:08x}", hr as u32));
    hr
}

/// Slot 29 `CreatePlacedResource`: logs the heap/offset/description and
/// forwards. The trailing arguments follow the PC ABI.
unsafe extern "system" fn hook_create_placed_resource(
    this: *mut c_void,
    heap: *mut c_void,
    offset: u64,
    desc: *const mh_d3d12_raw::types::D3D12ResourceDesc,
    initial_state: u32,
    clear: *const c_void,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    let host = match host() {
        Ok(host) => host,
        Err(_) => return E_FAIL,
    };
    let original: unsafe extern "system" fn(
        *mut c_void,
        *mut c_void,
        u64,
        *const mh_d3d12_raw::types::D3D12ResourceDesc,
        u32,
        *const c_void,
        *const GUID,
        *mut *mut c_void,
    ) -> HRESULT =
        unsafe { std::mem::transmute(host.original_vtable[SLOT_CREATE_PLACED_RESOURCE]) };
    if trace_mesh_hooks() {
        if let Some(d) = unsafe { desc.as_ref() } {
            logging::info(format_args!(
                "stage=trace_resource op=create_placed heap=0x{:x} offset=0x{:x} dim={} w={} h={} depth={} mip={} fmt=0x{:x} flags=0x{:x} state={} clear=0x{:x} iid=0x{:x}",
                heap as usize,
                offset,
                d.dimension,
                d.width,
                d.height,
                d.depth_or_array_size,
                d.mip_levels,
                d.format,
                d.flags,
                initial_state,
                clear as usize,
                iid as usize
            ));
        } else {
            logging::info(format_args!(
                "stage=trace_resource op=create_placed heap=0x{:x} offset=0x{:x} desc=null",
                heap as usize, offset
            ));
        }
    }
    let sanitized = if desc.is_null() {
        None
    } else {
        // SAFETY: caller passes a readable resource description.
        let mut d = unsafe { *desc };
        sanitize_resource_desc(&mut d);
        Some(d)
    };
    let desc_ptr = sanitized.as_ref().map_or(desc, std::ptr::from_ref);
    if let Some(d) = sanitized.as_ref() {
        log_large_texture_target("placed", d);
    }
    // Keep the title's placement semantics: a placed resource must stay on
    // its host heap at the requested offset (aliasing and heap VAs depend on
    // it); CPU-visibility rewrites are only applied to committed resources.
    // SAFETY: `this` is the live device, `heap`/`desc_ptr` are the caller's
    // heap and sanitized description, and the remaining arguments match the
    // PC CreatePlacedResource contract.
    let hr = unsafe { original(this, heap, offset, desc_ptr, initial_state, clear, iid, out) };
    if hr >= 0 && !out.is_null() {
        if let Some(d) = sanitized.as_ref() {
            if is_tracked_buffer_desc(d) {
                // SAFETY: `heap` is the live placement heap and `out` holds
                // the resource created on it.
                let heap_type = unsafe { heap_type_from_heap(heap) };
                let created = unsafe { *out };
                let gpu_va = unsafe { resource_gpu_va(created) };
                // SAFETY: `created` is the live placed buffer resource.
                unsafe {
                    register_title_tracked_buffer(
                        created,
                        gpu_va,
                        d.width,
                        heap_type == mh_d3d12_raw::types::D3D12_HEAP_TYPE_UPLOAD,
                    );
                }
            }
        }
    }
    if trace_mesh_hooks() || hr < 0 {
        logging::info(format_args!(
            "stage=trace_resource op=create_placed_done hr=0x{:08x} out=0x{:x}",
            hr as u32,
            if out.is_null() { 0 } else { (unsafe { *out }) as usize }
        ));
    }
    if hr >= 0 && !out.is_null() {
        // SAFETY: original succeeded and filled `out` with a live resource.
        unsafe { wrap_map_probe_diag(*out, sanitized.as_ref(), "placed") };
    }
    hr
}

/// PC/console slot 14 `CreateDescriptorHeap` (same ABI); logs the descriptor
/// under `ATOLE_TRACE_MESH_HOOKS` and any failure.
#[repr(C)]
#[derive(Clone, Copy)]
struct DescriptorHeapDesc {
    typ: u32,
    num_descriptors: u32,
    flags: u32,
    node_mask: u32,
}

unsafe extern "system" fn hook_create_descriptor_heap(
    this: *mut c_void,
    desc: *const DescriptorHeapDesc,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    let host = match host() {
        Ok(host) => host,
        Err(_) => return E_FAIL,
    };
    let original: unsafe extern "system" fn(
        *mut c_void,
        *const DescriptorHeapDesc,
        *const GUID,
        *mut *mut c_void,
    ) -> HRESULT = unsafe { std::mem::transmute(host.original_vtable[SLOT_CREATE_DESCRIPTOR_HEAP]) };
    let orig_create_void: unsafe extern "system" fn(
        *mut c_void,
        *const c_void,
        *const GUID,
        *mut *mut c_void,
    ) -> HRESULT = unsafe { std::mem::transmute(original) };
    let d = if desc.is_null() {
        None
    } else {
        // SAFETY: callers pass a readable descriptor heap description.
        Some(unsafe { *desc })
    };
    // Newer console titles append a `Placement` (address, size) after the
    // 16-byte heap description (refs/vodka descriptor.rs). Honor its address
    // as the CPU handle base the title expects only when the size matches the
    // heap's byte size; otherwise the trailing words are stale/uninitialized
    // stack data from a caller that passed only the plain description.
    let (raw_placement, placement_size) = if d.is_some() && crate::console_list::newer_layout() {
        let tail = (desc as usize).saturating_add(16);
        if readable_range(tail as u64, 16) {
            // SAFETY: readable_range verified the 16 trailing bytes of the
            // newer console 32-byte descriptor are committed and readable.
            unsafe {
                (
                    *(tail as *const u64),
                    *(tail as *const u64).add(1),
                )
            }
        } else {
            (0, 0)
        }
    } else {
        (0, 0)
    };
    let increment = match d {
        Some(desc) => {
            let get_inc: unsafe extern "system" fn(*mut c_void, u32) -> u32 =
                unsafe { std::mem::transmute(host.original_vtable[SLOT_GET_DESCRIPTOR_INCREMENT_SIZE]) };
            // SAFETY: real device method invoked with the descriptor type.
            unsafe { get_inc(this, desc.typ) }
        }
        None => 0,
    };
    let expected_bytes = d.map_or(0, |x| {
        u64::from(x.num_descriptors).saturating_mul(u64::from(increment.max(1)))
    });
    let placement_address = if raw_placement != 0 && placement_size == expected_bytes {
        raw_placement
    } else {
        0
    };
    // SAFETY: forwarded to the real CreateDescriptorHeap with the caller's args,
    // wrapped in the console-ABI heap object (handles returned in `rax`).
    let hr = unsafe {
        crate::console_heap::create_descriptor_heap(
            this,
            desc.cast::<c_void>(),
            iid,
            out,
            placement_address,
            increment,
            orig_create_void,
        )
    };
    if hr < 0 || trace_mesh_hooks() {
        logging::info(format_args!(
            "stage=create_descriptor_heap hr=0x{:08x} type={} count={} flags=0x{:x} node_mask={} placement=0x{:x} raw_placement=0x{raw_placement:x} psize=0x{placement_size:x} expected=0x{expected_bytes:x} increment={} out=0x{:x}",
            hr as u32,
            d.map_or(0, |x| x.typ),
            d.map_or(0, |x| x.num_descriptors),
            d.map_or(0, |x| x.flags),
            d.map_or(0, |x| x.node_mask),
            placement_address,
            increment,
            if out.is_null() { 0 } else { (unsafe { *out }) as usize }
        ));
    }
    check_device_removed("create_descriptor_heap", || {
        format!(
            "type={} count={} placement=0x{placement_address:x} raw_placement=0x{raw_placement:x} psize=0x{placement_size:x} expected=0x{expected_bytes:x} increment={increment} hr=0x{:08x}",
            d.map_or(0, |x| x.typ),
            d.map_or(0, |x| x.num_descriptors),
            hr as u32
        )
    });
    hr
}

pub(crate) fn readable_range(addr: u64, len: usize) -> bool {
    if addr == 0 || len == 0 {
        return false;
    }
    let Some(end) = (addr as usize).checked_add(len) else {
        return false;
    };
    let _ = end;
    if crate::memory::fast_range_readable(addr as usize, len) {
        return true;
    }
    // Not all pages are accessible yet: commit registered lazy XMem ranges
    // on demand, then retry the fast residency check.
    if !crate::memory::ensure_lazy_commit_range(addr as usize, len) {
        return false;
    }
    crate::memory::fast_range_readable(addr as usize, len)
}

fn writable_range(addr: u64, len: usize) -> bool {
    if addr == 0 || len == 0 {
        return false;
    }
    use windows_sys::Win32::System::Memory::{
        VirtualQuery, MEMORY_BASIC_INFORMATION, MEM_COMMIT, PAGE_GUARD, PAGE_NOACCESS,
    };
    const WRITABLE: u32 = 0x04 | 0x08 | 0x40 | 0x80;
    let Some(end) = (addr as usize).checked_add(len) else {
        return false;
    };
    if !crate::memory::ensure_lazy_commit_range(addr as usize, len) {
        return false;
    }
    let mut cursor = addr as usize;
    while cursor < end {
        let mut info = MEMORY_BASIC_INFORMATION::default();
        // SAFETY: VirtualQuery only inspects the process address range.
        let written = unsafe {
            VirtualQuery(
                cursor as *const c_void,
                &mut info,
                size_of::<MEMORY_BASIC_INFORMATION>(),
            )
        };
        if written == 0
            || info.State & MEM_COMMIT == 0
            || info.Protect & (PAGE_NOACCESS | PAGE_GUARD) != 0
            || info.Protect & WRITABLE == 0
        {
            return false;
        }
        let base = info.BaseAddress as usize;
        let Some(region_end) = base.checked_add(info.RegionSize) else {
            return false;
        };
        if region_end <= cursor {
            return false;
        }
        cursor = region_end.min(end);
    }
    true
}

// ---------------------------------------------------------------------------
// Title descriptor records
// ---------------------------------------------------------------------------
//
// The title fills its descriptor tables in its own placement memory: its
// table-fill code copies whole 32-byte view slots (16-byte sampler slots)
// around, without calling the runtime copy methods. Each descriptor we create
// therefore writes a small record header at the start of the title's slot; the
// title's copies carry it to every table slot that references the view, and
// table binds decode it back to the host descriptor handle and view data.

const RECORD_MAGIC: u32 = 0x4154_4F4C; // "ATOL"
const RECORD_KIND_SRV: u32 = 0;
const RECORD_KIND_UAV: u32 = 1;
const RECORD_KIND_CBV: u32 = 2;
const RECORD_KIND_SAMPLER: u32 = 3;

#[derive(Clone, Copy)]
struct HostRecord {
    kind: u32,
    /// PC CPU descriptor handle holding the created host descriptor.
    src_pc_cpu: u64,
    /// Host VA for promoted root CBV/SRV binds (0 when not applicable).
    aux_va: u64,
    /// Visible byte size for promoted root SRVs.
    aux_size: u32,
}

fn host_records() -> &'static Mutex<Vec<HostRecord>> {
    static RECORDS: OnceLock<Mutex<Vec<HostRecord>>> = OnceLock::new();
    RECORDS.get_or_init(|| Mutex::new(Vec::new()))
}

fn direct_records() -> &'static Mutex<HashMap<u64, HostRecord>> {
    static RECORDS: OnceLock<Mutex<HashMap<u64, HostRecord>>> = OnceLock::new();
    RECORDS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn content_records32() -> &'static Mutex<HashMap<[u8; 32], HostRecord>> {
    static RECORDS: OnceLock<Mutex<HashMap<[u8; 32], HostRecord>>> = OnceLock::new();
    RECORDS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn content_records16() -> &'static Mutex<HashMap<[u8; 32], HostRecord>> {
    static RECORDS: OnceLock<Mutex<HashMap<[u8; 32], HostRecord>>> = OnceLock::new();
    RECORDS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Registers a created descriptor: writes the record header into title
/// placement memory and/or keys the descriptor's PC bytes so title memory
/// copies made from non-placement (PC heap) slots are recognized at bind time.
fn register_descriptor_record(title_cpu: u64, pc_cpu: u64, record: HostRecord) {
    emit_descriptor_record(title_cpu, record);
    if pc_cpu == 0 {
        return;
    }
    let size = if record.kind == RECORD_KIND_SAMPLER {
        16
    } else {
        32
    };
    let Some(words) = dump_title_words(pc_cpu, size / 4) else {
        return;
    };
    let mut bytes = Vec::with_capacity(size);
    for word in words {
        bytes.extend_from_slice(&word.to_le_bytes());
    }
    let digest = *blake3::hash(&bytes).as_bytes();
    if size == 16 {
        content_records16()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(digest, record);
    } else {
        content_records32()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(digest, record);
    }
}

/// Writes the 16-byte record header into the title's descriptor slot (when the
/// slot lives in title placement memory) and registers the host record.
fn emit_descriptor_record(title_cpu: u64, record: HostRecord) {
    if title_cpu == 0 {
        return;
    }
    let id = {
        let mut records = host_records().lock().unwrap_or_else(|e| e.into_inner());
        let id = records.len() as u32;
        records.push(record);
        id
    };
    let translated = crate::console_heap::translate_cpu_handle(title_cpu);
    if translated == title_cpu {
        // Non-placement heap: the title's CPU handle is real PC descriptor
        // handle memory. Keep the record in a side registry keyed by handle.
        if translated != 0 {
            direct_records()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(translated, record);
        }
        return;
    }
    if writable_range(title_cpu, 16) {
        let header = [RECORD_MAGIC, record.kind, id, 0u32];
        // SAFETY: writable_range verified 16 writable title bytes at title_cpu.
        unsafe {
            std::ptr::copy_nonoverlapping(header.as_ptr().cast::<u8>(), title_cpu as *mut u8, 16);
        }
        return;
    }
    if translated != 0 {
        direct_records()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(translated, record);
    }
}

/// Resolves the host record of a title descriptor-table entry `entry`, relative
/// to the slot where the title's table handle starts.
fn record_for_table_entry(heap: GpuHandleTranslation, entry: u32) -> Option<HostRecord> {
    let slot = heap.base_slot.checked_add(entry)?;
    if slot >= heap.heap_count {
        return None;
    }
    let title_addr = heap
        .title_start
        .wrapping_add(u64::from(slot).saturating_mul(heap.step));
    let slot_bytes: usize = if heap.kind == 1 { 16 } else { 32 };
    if let Some(words) = dump_title_words(title_addr, slot_bytes / 4) {
        if words[0] == RECORD_MAGIC {
            let kind = words[1];
            let id = words[2];
            if let Some(&record) = host_records()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(id as usize)
            {
                if record.kind == kind {
                    return Some(record);
                }
            }
        }
        // A table entry copied from a non-placement (PC heap) slot carries the
        // PC descriptor's bytes; recognize them by content.
        let mut bytes = Vec::with_capacity(slot_bytes);
        for word in &words {
            bytes.extend_from_slice(&word.to_le_bytes());
        }
        let digest = *blake3::hash(&bytes).as_bytes();
        let record = if heap.kind == 1 {
            content_records16()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&digest)
                .copied()
        } else {
            content_records32()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&digest)
                .copied()
        };
        if let Some(record) = record {
            return Some(record);
        }
    }
    let pc_cpu = heap
        .pc_cpu_start
        .wrapping_add(u64::from(slot).saturating_mul(heap.step));
    direct_records()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&pc_cpu)
        .copied()
}

/// Queries the live device's descriptor increment for `heap_type` (the value
/// is runtime/heap-dependent: 32/16/232 normally, 152 under the debug layer),
/// falling back to the legacy 16/32 only when the runtime cannot report it.
fn descriptor_increment(host: &HostState, device: *mut c_void, heap_type: u32) -> u64 {
    let get_inc: unsafe extern "system" fn(*mut c_void, u32) -> u32 =
        unsafe { std::mem::transmute(host.original_vtable[SLOT_GET_DESCRIPTOR_INCREMENT_SIZE]) };
    // SAFETY: `device` is the live hooked PC device and slot 15 is
    // ID3D12Device::GetDescriptorHandleIncrementSize.
    let increment = unsafe { get_inc(device, heap_type) };
    if increment == 0 {
        if heap_type == 1 {
            16
        } else {
            32
        }
    } else {
        u64::from(increment)
    }
}

/// Mirrors record headers/registry entries after a title `CopyDescriptors*`
/// call between slots of `src_start`/`dest_start` (title-space or PC handles).
fn propagate_records(src_start: u64, dest_start: u64, count: u32, step: u64) {
    if count == 0 || src_start == 0 || dest_start == 0 || step == 0 {
        return;
    }
    let src_pc = crate::console_heap::translate_cpu_handle(src_start);
    let dest_pc = crate::console_heap::translate_cpu_handle(dest_start);
    let limit = count.min(4096);
    for i in 0..limit {
        let off = u64::from(i) * step;
        let title_src = src_start.wrapping_add(off);
        let title_dest = dest_start.wrapping_add(off);
        if title_src != src_pc.wrapping_add(off) && title_dest != dest_pc.wrapping_add(off) {
            if let Some(words) = dump_title_words(title_src, 4) {
                if words[0] == RECORD_MAGIC && writable_range(title_dest, 16) {
                    // SAFETY: source header readable and destination 16 bytes
                    // writable in the title's placement descriptor memory.
                    unsafe {
                        std::ptr::copy_nonoverlapping(
                            title_src as *const u8,
                            title_dest as *mut u8,
                            16,
                        );
                    }
                }
            }
        }
        let src_cpu = src_pc.wrapping_add(off);
        let dest_cpu = dest_pc.wrapping_add(off);
        if src_cpu != 0 && dest_cpu != 0 {
            let record = direct_records()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&src_cpu)
                .copied();
            if let Some(record) = record {
                direct_records()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(dest_cpu, record);
            }
        }
    }
}

type RawVaCbvKey = (u64, u64);
type RawVaCbvEntry = (usize, u64);
type RawVaCbvMap = Mutex<std::collections::HashMap<RawVaCbvKey, RawVaCbvEntry>>;

fn raw_va_cbv_buffers()
-> &'static RawVaCbvMap {
    static MAP: OnceLock<RawVaCbvMap> =
        OnceLock::new();
    MAP.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}

/// Creates (or reuses) a PC upload buffer mirroring a title CPU/GPU VA range
/// used directly in a CBV (console UMA memory, not an `ID3D12Resource`).
unsafe fn shadow_cbv_buffer(host: &HostState, raw_location: u64, size: u64) -> Option<u64> {
    if size == 0 || !readable_range(raw_location, size as usize) {
        return None;
    }
    let key = (raw_location, size);
    let cached = raw_va_cbv_buffers()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&key)
        .copied();
    let (resource, gpu_va) = if let Some(entry) = cached {
        entry
    } else {
        let heap = mh_d3d12_raw::types::D3D12HeapProperties {
            typ: 2, // D3D12_HEAP_TYPE_UPLOAD
            cpu_page_property: 0,
            memory_pool_preference: 0,
            creation_node_mask: 1,
            visible_node_mask: 1,
        };
        let desc = mh_d3d12_raw::types::D3D12ResourceDesc {
            dimension: 1, // D3D12_RESOURCE_DIMENSION_BUFFER
            alignment: 0,
            width: size,
            height: 1,
            depth_or_array_size: 1,
            mip_levels: 1,
            format: 0,
            sample_desc: mh_d3d12_raw::types::DxgiSampleDesc {
                count: 1,
                quality: 0,
            },
            layout: 1, // D3D12_TEXTURE_LAYOUT_ROW_MAJOR
            flags: 0,
        };
        let original: unsafe extern "system" fn(
            *mut c_void,
            *const mh_d3d12_raw::types::D3D12HeapProperties,
            u32,
            *const mh_d3d12_raw::types::D3D12ResourceDesc,
            u32,
            *const c_void,
            *const GUID,
            *mut *mut c_void,
        ) -> HRESULT =
            unsafe { std::mem::transmute(host.original_vtable[SLOT_CREATE_COMMITTED_RESOURCE]) };
        let mut resource: *mut c_void = ptr::null_mut();
        // SAFETY: real device, valid upload heap/buffer descriptions and out.
        let hr = unsafe {
            original(
                host.device.as_ptr().cast::<c_void>(),
                &heap,
                0,
                &desc,
                0x800, // D3D12_RESOURCE_STATE_GENERIC_READ
                ptr::null(),
                &mh_d3d12_raw::guids::IID_ID3D12_RESOURCE,
                &mut resource,
            )
        };
        if hr < 0 || resource.is_null() {
            logging::warn(format_args!(
                "stage=cbv_shadow_create_failed hr=0x{:08x} location=0x{raw_location:x} size={size}",
                hr as u32
            ));
            return None;
        }
        let gpu_va = unsafe { resource_gpu_va(resource) };
        if gpu_va == 0 {
            release_com_resource(resource);
            return None;
        }
        let created = (resource as usize, gpu_va);
        let (entry, inserted) = {
            let mut map = raw_va_cbv_buffers()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            match map.get(&key).copied() {
                Some(existing) => (existing, false),
                None => {
                    map.insert(key, created);
                    (created, true)
                }
            }
        };
        if !inserted {
            // Another thread inserted the same key first; keep the cached
            // buffer and release our duplicate COM resource.
            release_com_resource(resource);
        } else {
            static CBV_SHADOW_LOGS: AtomicU64 = AtomicU64::new(0);
            if CBV_SHADOW_LOGS.fetch_add(1, Ordering::Relaxed) < 16 {
                logging::info(format_args!(
                    "stage=cbv_shadow_created location=0x{raw_location:x} size={size} resource=0x{:x} gpu_va=0x{gpu_va:x}",
                    resource as usize
                ));
            }
        }
        entry
    };
    // Refresh the shadow contents from the title's CPU memory on every view
    // creation: the title writes dynamic constant data directly into its VA.
    // SAFETY: `resource` is our live upload resource.
    unsafe {
        let vtbl = *(resource as *const *const usize);
        let map_fn: unsafe extern "system" fn(
            *mut c_void,
            u32,
            *const c_void,
            *mut *mut c_void,
        ) -> HRESULT = std::mem::transmute(*vtbl.add(8));
        let unmap_fn: unsafe extern "system" fn(*mut c_void, u32, *const c_void) =
            std::mem::transmute(*vtbl.add(9));
        let mut data: *mut c_void = ptr::null_mut();
        let hr = map_fn(resource as *mut c_void, 0, ptr::null(), &mut data);
        if hr < 0 || data.is_null() {
            return None;
        }
        ptr::copy_nonoverlapping(
            raw_location as *const u8,
            data as *mut u8,
            size as usize,
        );
        unmap_fn(resource as *mut c_void, 0, ptr::null());
    }
    Some(gpu_va)
}

unsafe fn resource_gpu_va(resource: *mut c_void) -> u64 {
    if resource.is_null() {
        return 0;
    }
    // SAFETY: `resource` is a live ID3D12Resource; slot 11 is
    // ID3D12Resource::GetGPUVirtualAddress.
    unsafe {
        let vtbl = *(resource as *const *const usize);
        let entry = *vtbl.add(11);
        if entry == 0 {
            return 0;
        }
        let get_va: unsafe extern "system" fn(*mut c_void) -> u64 =
            std::mem::transmute(entry);
        get_va(resource)
    }
}

fn translate_descriptor(handle: u64) -> u64 {
    crate::console_heap::translate_cpu_handle(handle)
}

unsafe fn translate_handle_array(starts: *const u64, count: u32) -> Option<Vec<u64>> {
    if starts.is_null() || count == 0 {
        return None;
    }
    let mut out = Vec::with_capacity(count as usize);
    // SAFETY: caller passes `count` readable CPU descriptor handles.
    let slice = unsafe { std::slice::from_raw_parts(starts, count as usize) };
    for &h in slice {
        out.push(translate_descriptor(h));
    }
    Some(out)
}

const PC_CBV_MAX_BYTES: u32 = 64 * 1024;
const PC_CBV_ALIGNMENT: u64 = 256;

/// PC constant-buffer views clamp to 64 KiB and round the declared size up to
/// whole 256-byte units (VODKA `constant_bytes`).
fn pc_cbv_size(size: u32) -> u32 {
    if size == 0 {
        0
    } else {
        size.min(PC_CBV_MAX_BYTES)
            .next_multiple_of(PC_CBV_ALIGNMENT as u32)
    }
}

/// A PC constant-buffer view is valid only when both location and size are
/// non-zero and the GPU address is 256-byte aligned. Anything else becomes a
/// legal null view instead of removing the device in
/// `CreateConstantBufferView`.
fn pc_cbv_view(location: u64, size: u32) -> Option<(u64, u32)> {
    if size == 0 || location == 0 || !location.is_multiple_of(PC_CBV_ALIGNMENT) {
        None
    } else {
        Some((location, size))
    }
}

unsafe extern "system" fn hook_create_constant_buffer_view(
    this: *mut c_void,
    desc: *const c_void,
    dest: u64,
) {
    atole_mh::notify_descriptor_mutated();
    let host = match host() {
        Ok(host) => host,
        Err(_) => return,
    };
    let original: unsafe extern "system" fn(*mut c_void, *const c_void, u64) =
        unsafe { std::mem::transmute(host.original_vtable[SLOT_CREATE_CONSTANT_BUFFER_VIEW]) };
    record_dsv_dimensions(translate_descriptor(dest), None);
    let mut local = [0u32; 4];
    if !desc.is_null() {
        // SAFETY: non-null descriptor pointer passed by the caller.
        local = unsafe { *(desc as *const [u32; 4]) };
    }
    let raw_location = u64::from(local[0]) | (u64::from(local[1]) << 32);
    let raw_size = local[2];
    let size = pc_cbv_size(raw_size);
    if size != raw_size {
        static CBV_SIZE_LOGS: AtomicU64 = AtomicU64::new(0);
        if CBV_SIZE_LOGS.fetch_add(1, Ordering::Relaxed) < 8 {
            logging::info(format_args!(
                "stage=cbv_size_adjusted from={raw_size} to={size}"
            ));
        }
    }
    let translated_location = crate::mh_bridge::translate_title_va(raw_location);
    let direct_location = translated_location.filter(|location| location % 256 == 0);
    // SAFETY: `raw_location..raw_location+size` is the title CBV range;
    // `shadow_title_buffer_va` verifies process readability before copying
    // into an owned upload buffer and stays within the CBV cap.
    let shadowed_location = if raw_location != 0 && size != 0 {
        unsafe { shadow_title_buffer_va(raw_location, u64::from(size), "cbv") }
    } else {
        None
    };
    let location = if let Some(shadowed) = shadowed_location {
        shadowed
    } else if let Some(translated) = direct_location {
        translated
    } else if raw_location != 0 && size != 0 {
        match unsafe { shadow_cbv_buffer(host, raw_location, u64::from(size)) } {
            Some(shadowed) => shadowed,
            None => raw_location,
        }
    } else {
        raw_location
    };
    let resolved = pc_cbv_view(location, size);
    let nulled = resolved.is_none();
    let mut local = if nulled { [0u32; 4] } else { local };
    if let Some((aligned_location, aligned_size)) = resolved {
        local[0] = aligned_location as u32;
        local[1] = (aligned_location >> 32) as u32;
        local[2] = aligned_size;
    } else if trace_device_removal_enabled() {
        static NULLED_LOGGED: AtomicU64 = AtomicU64::new(0);
        if NULLED_LOGGED.fetch_add(1, Ordering::Relaxed) < 16 {
            logging::warn(format_args!(
                "stage=cbv_nulled raw_location=0x{raw_location:x} location=0x{location:x} raw_size={raw_size} size={size} dest=0x{:x} translated={} direct={} shadowed={}",
                translate_descriptor(dest),
                translated_location.is_some(),
                direct_location.is_some(),
                shadowed_location.is_some()
            ));
        }
    }
    if trace_mesh_hooks() {
        let title_words = if dest != 0 && !crate::console_heap::translate_cpu_handle(dest).eq(&dest) {
            dump_title_words(dest, 8)
                .map(|w| w.iter().map(|v| format!("{v:08x}")).collect::<Vec<_>>().join(","))
        } else {
            None
        };
        logging::info(format_args!(
            "stage=trace_desc op=cbv this=0x{:x} desc=0x{:x} local={local:08x?} raw_location=0x{raw_location:x} location=0x{location:x} title_translated={} dest=0x{dest:x}->0x{:x} title_words={:?}",
            this as usize,
            desc as usize,
            translated_location.is_some(),
            translate_descriptor(dest),
            title_words
        ));
    }
    // SAFETY: forwarded with a translated destination descriptor handle and
    // a 256-byte-aligned CBV size/address.
    let dest_pc = translate_descriptor(dest);
    if trace_device_removal_enabled() && raw_location % 256 != 0 && location % 256 != 0 {
        static UNALIGNED_LOGGED: AtomicU64 = AtomicU64::new(0);
        if UNALIGNED_LOGGED.fetch_add(1, Ordering::Relaxed) < 8 {
            let mut info =
                windows_sys::Win32::System::Memory::MEMORY_BASIC_INFORMATION::default();
            // SAFETY: VirtualQuery only inspects the process address space.
            let queried = unsafe {
                windows_sys::Win32::System::Memory::VirtualQuery(
                    raw_location as *const c_void,
                    &mut info,
                    size_of::<windows_sys::Win32::System::Memory::MEMORY_BASIC_INFORMATION>(),
                )
            };
            logging::warn(format_args!(
                "stage=cbv_unaligned raw_location=0x{raw_location:x} location=0x{location:x} size={size} dest=0x{dest_pc:x} translated={} direct={} shadowed={} readable={} vq_ok={} vq_state=0x{:x} vq_protect=0x{:x} vq_base=0x{:x} vq_region=0x{:x} backing_remaining={:?} translate_title={:?}",
                translated_location.is_some(),
                direct_location.is_some(),
                shadowed_location.is_some(),
                readable_range(raw_location, size as usize),
                queried != 0,
                info.State,
                info.Protect,
                info.BaseAddress as usize,
                info.RegionSize,
                crate::mh_bridge::title_va_backing_remaining(raw_location),
                crate::mh_bridge::translate_title_va(raw_location)
            ));
        }
    }
    check_device_removed("cbv_view_pre", || {
        format!(
            "raw_location=0x{raw_location:x} location=0x{location:x} size={size} dest=0x{dest_pc:x} translated={} direct={} shadowed={}",
            translated_location.is_some(),
            direct_location.is_some(),
            shadowed_location.is_some()
        )
    });
    unsafe { original(this, local.as_ptr().cast(), dest_pc) };
    let removal_reason = if trace_device_removal_enabled() {
        current_device_removed_reason(host)
    } else {
        0
    };
    if removal_reason != 0 {
        static CBV_REMOVED_LOGGED: AtomicU64 = AtomicU64::new(0);
        if CBV_REMOVED_LOGGED.fetch_add(1, Ordering::Relaxed) < 16 {
            logging::warn(format_args!(
                "stage=cbv_view_removed reason=0x{:08x} raw_location=0x{raw_location:x} location=0x{location:x} size={size} dest=0x{dest_pc:x} translated={} direct={} shadowed={}",
                removal_reason as u32,
                translated_location.is_some(),
                direct_location.is_some(),
                shadowed_location.is_some()
            ));
        }
    }
    check_device_removed("cbv_view", || {
        format!(
            "raw_location=0x{raw_location:x} location=0x{location:x} size={size} dest=0x{dest_pc:x} translated={} direct={} shadowed={}",
            translated_location.is_some(),
            direct_location.is_some(),
            shadowed_location.is_some()
        )
    });
    let record_va = if !nulled
        && (shadowed_location.is_some()
            || (raw_location != 0
                && (location != raw_location || translated_location == Some(raw_location))))
    {
        location
    } else {
        0
    };
    let record_size = if nulled { 0 } else { size };
    register_descriptor_record(
        dest,
        translate_descriptor(dest),
        HostRecord {
            kind: RECORD_KIND_CBV,
            src_pc_cpu: translate_descriptor(dest),
            aux_va: record_va,
            aux_size: record_size,
        },
    );
    if trace_mesh_hooks() {
        logging::info(format_args!("stage=trace_desc op=cbv_done"));
    }
}

/// 10-dword PC view description words (40 bytes, 8-byte aligned) used when
/// the console caller passes a NULL description with a NULL resource: D3D12
/// rejects NULL resource + NULL desc on void view-creation methods (and
/// triggers device removal), while a valid descriptor with a NULL resource is
/// a legal null view.
#[repr(C, align(8))]
struct AlignedViewDescWords([u32; 10]);

/// 6-dword (24-byte) PC RTV/DSV description words.
#[repr(C, align(8))]
struct AlignedSmallViewDescWords([u32; 6]);

/// Copies a readable 40-byte PC SRV/UAV view description (10 dwords) and
/// remaps console-only format codes in its first word.
fn remap_pc_view_desc(desc: *const c_void) -> Option<AlignedViewDescWords> {
    if desc.is_null() {
        return None;
    }
    // SAFETY: non-null SRV/UAV view description is readable for 40 bytes.
    let mut words = unsafe { std::ptr::read_unaligned(desc as *const [u32; 10]) };
    words[0] = pc_format(words[0]);
    Some(AlignedViewDescWords(words))
}

/// Copies a readable 24-byte PC RTV/DSV view description (6 dwords) and remaps
/// console-only format codes in its first word.
fn remap_pc_small_view_desc(desc: *const c_void) -> Option<AlignedSmallViewDescWords> {
    if desc.is_null() {
        return None;
    }
    // SAFETY: non-null RTV/DSV view description is readable for 24 bytes.
    let mut words = unsafe { std::ptr::read_unaligned(desc as *const [u32; 6]) };
    words[0] = pc_format(words[0]);
    Some(AlignedSmallViewDescWords(words))
}

/// Raw buffer SRV (R32_TYPELESS, BUFFER, component mapping 0x1688, 1 raw
/// element) for a null view slot.
static NULL_SRV_DESC: AlignedViewDescWords =
    AlignedViewDescWords([39, 1, 0x1688, 0, 0, 0, 1, 0, 1, 0]);
/// Raw buffer UAV (R32_TYPELESS, BUFFER, 1 raw element).
static NULL_UAV_DESC: AlignedViewDescWords = AlignedViewDescWords([39, 1, 0, 0, 1, 0, 0, 0, 1, 0]);
/// `D3D12_RENDER_TARGET_VIEW_DESC`: R8G8B8A8_UNORM, TEXTURE2D, mip 0.
#[repr(C)]
struct NullRtvDesc {
    format: u32,
    view_dimension: u32,
    mip_slice: u32,
    plane_slice: u32,
}
static NULL_RTV_DESC: NullRtvDesc = NullRtvDesc {
    format: 28,
    view_dimension: 3,
    mip_slice: 0,
    plane_slice: 0,
};
static NULL_SAMPLER_DESC: SamplerDesc = SamplerDesc {
    filter: 0,
    address_u: 1,
    address_v: 1,
    address_w: 1,
    mip_lod_bias: 0.0,
    max_anisotropy: 1,
    comparison_func: 1,
    border_color: [0.0; 4],
    min_lod: 0.0,
    max_lod: f32::MAX,
};
/// `D3D12_DEPTH_STENCIL_VIEW_DESC`: D32_FLOAT, TEXTURE2D, no flags, mip 0.
#[repr(C)]
struct NullDsvDesc {
    format: u32,
    view_dimension: u32,
    flags: u32,
    mip_slice: u32,
}
static NULL_DSV_DESC: NullDsvDesc = NullDsvDesc {
    format: 40,
    view_dimension: 3,
    flags: 0,
    mip_slice: 0,
};

/// Bounded map of DSV CPU descriptor handles (translated PC handles) to the
/// backing resource dimensions, used by the far-shadow mesh guard to identify
/// cascade atlases. Bounded so descriptor-heap churn cannot grow memory without
/// limit; the guard simply treats an evicted handle as unknown (never skips).
const MAX_DSV_DIMENSIONS: usize = 4096;

fn dsv_dimensions_map() -> &'static Mutex<HashMap<u64, (u32, u32)>> {
    static MAP: OnceLock<Mutex<HashMap<u64, (u32, u32)>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(crate) fn dsv_dimensions(handle: u64) -> Option<(u32, u32)> {
    if handle == 0 {
        return None;
    }
    dsv_dimensions_map()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&handle)
        .copied()
}

fn record_dsv_dimensions(handle: u64, dims: Option<(u32, u32)>) {
    if handle == 0 {
        return;
    }
    let mut map = dsv_dimensions_map()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    match dims {
        Some(value) => {
            if map.len() >= MAX_DSV_DIMENSIONS && !map.contains_key(&handle) {
                map.clear();
            }
            map.insert(handle, value);
        }
        None => {
            map.remove(&handle);
        }
    }
}

/// Forgets cached DSV dimensions for descriptor handles in a copy/create
/// destination range (`base + k * step`, `0 <= k < count`).
fn forget_dsv_dimensions_range(base: u64, count: u32, step: u64) {
    if base == 0 || count == 0 || step == 0 {
        return;
    }
    let mut map = dsv_dimensions_map()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let Some(end) = count
        .checked_sub(1)
        .and_then(|last| u64::from(last).checked_mul(step))
        .and_then(|offset| base.checked_add(offset))
    else {
        map.clear();
        return;
    };
    let end = end.saturating_add(step);
    map.retain(|&handle, _| handle < base || handle >= end);
}

/// Host buffer VA and byte size for a buffer view's record (0 when the view
/// is not a non-empty buffer view or the resource has no GPU VA).
// SAFETY: `desc` may be null or a readable 40-byte view description; `resource`
// may be null or a live PC resource.
unsafe fn buffer_view_record_aux(
    resource: *mut c_void,
    desc: *const c_void,
    unordered: bool,
) -> (u64, u32) {
    if resource.is_null() || desc.is_null() {
        return (0, 0);
    }
    // SAFETY: caller passes a readable 40-byte PC view description.
    let words = unsafe { std::ptr::read_unaligned(desc as *const [u32; 10]) };
    if words[1] != 1 {
        return (0, 0);
    }
    let fields = placed_buffer_fields(unordered, &words);
    if fields.num_elements == 0 || fields.element_bytes == 0 {
        return (0, 0);
    }
    let Some(offset) = fields.first_element.checked_mul(fields.element_bytes) else {
        return (0, 0);
    };
    let Some(bytes) = u64::from(fields.num_elements).checked_mul(fields.element_bytes) else {
        return (0, 0);
    };
    let aux_size = bytes.min(u64::from(u32::MAX)) as u32;
    if !unordered {
        if let Some((base, size)) = crate::mh_bridge::title_va_for_resource(resource) {
            if offset.checked_add(bytes).is_some_and(|end| end <= size) {
                if let Some(source) = base.checked_add(offset) {
                    // SAFETY: `source..source+bytes` lies inside the registered
                    // title backing (validated above); `shadow_title_buffer_va`
                    // verifies process readability before copying into an
                    // owned upload buffer and respects the per-entry cap.
                    if let Some(shadow_va) =
                        unsafe { shadow_title_buffer_va(source, bytes, "srv") }
                    {
                        return (shadow_va, aux_size);
                    }
                }
            }
        }
    }
    // SAFETY: `resource` is a live PC resource.
    let resource_va = unsafe { resource_gpu_va(resource) };
    if resource_va == 0 {
        return (0, 0);
    }
    let Some(va) = resource_va.checked_add(offset) else {
        return (0, 0);
    };
    (va, aux_size)
}

unsafe extern "system" fn hook_create_shader_resource_view(
    this: *mut c_void,
    mut resource: *mut c_void,
    desc: *const c_void,
    dest: u64,
) {
    atole_mh::notify_descriptor_mutated();
    let mapped_desc = remap_pc_view_desc(desc);
    let mut desc = mapped_desc
        .as_ref()
        .map_or(desc, |mapped| mapped.0.as_ptr().cast::<c_void>());
    let host = match host() {
        Ok(host) => host,
        Err(_) => return,
    };
    let original: unsafe extern "system" fn(*mut c_void, *mut c_void, *const c_void, u64) =
        unsafe { std::mem::transmute(host.original_vtable[SLOT_CREATE_SHADER_RESOURCE_VIEW]) };
    record_dsv_dimensions(translate_descriptor(dest), None);
    let adjusted_srv_desc: AlignedViewDescWords;
    if !resource.is_null() {
        // SAFETY: `resource` is a live `ID3D12Resource*`.
        if let Some(res_desc) = unsafe { query_resource_desc(resource) } {
            if !desc.is_null() {
                // SAFETY: `desc` is a readable 40-byte PC SRV description.
                let view_words = unsafe { std::ptr::read_unaligned(desc as *const [u32; 10]) };
                log_view_resource_shape_mismatch("srv", &res_desc, false, &view_words);
            }
            let view_fmt = if desc.is_null() {
                0
            } else {
                // SAFETY: `desc` is a readable 40-byte PC SRV description.
                unsafe { std::ptr::read_unaligned(desc as *const [u32; 10])[0] }
            };
            let refused = current_target_format_refused_flags();
            let (ok, new_fmt) =
                srv_resource_compatible(res_desc.flags, res_desc.format, view_fmt, refused);
            if !ok {
                static INCOMPAT_LOGGED: AtomicBool = AtomicBool::new(false);
                if !INCOMPAT_LOGGED.swap(true, Ordering::Relaxed) {
                    logging::warn(format_args!(
                        "stage=srv_view_incompatible_nulled resource=0x{:x} res_fmt={} res_flags=0x{:x} view_fmt={view_fmt}",
                        resource as usize, res_desc.format, res_desc.flags
                    ));
                }
                resource = ptr::null_mut();
                desc = (&raw const NULL_SRV_DESC).cast::<c_void>();
            } else if !desc.is_null() && new_fmt != view_fmt {
                // SAFETY: `desc` is a readable 40-byte PC SRV description.
                let mut words = unsafe { std::ptr::read_unaligned(desc as *const [u32; 10]) };
                words[0] = new_fmt;
                adjusted_srv_desc = AlignedViewDescWords(words);
                desc = adjusted_srv_desc.0.as_ptr().cast::<c_void>();
            }
        }
    }
    if !resource.is_null() && !desc.is_null() {
        // SAFETY: the caller passes a readable 40-byte PC SRV description.
        let words = unsafe { std::ptr::read_unaligned(desc as *const [u32; 10]) };
        if words[1] == 1 && words[6] == 0 {
            static ZERO_LOGGED: AtomicBool = AtomicBool::new(false);
            if !ZERO_LOGGED.swap(true, Ordering::Relaxed) {
                logging::warn(format_args!(
                    "stage=srv_zero_elements_nulled resource=0x{:x} format={} first=0x{:x} stride={} flags=0x{:x}",
                    resource as usize,
                    words[0],
                    u64::from(words[4]) | (u64::from(words[5]) << 32),
                    words[7],
                    words[8]
                ));
            }
            resource = ptr::null_mut();
            desc = (&raw const NULL_SRV_DESC).cast::<c_void>();
        }
    }
    if trace_mesh_hooks() {
        let pc_dest = translate_descriptor(dest);
        logging::info(format_args!(
            "stage=trace_desc op=srv this=0x{:x} resource=0x{:x} desc=0x{:x} dest=0x{dest:x}->0x{pc_dest:x} valid={}",
            this as usize,
            resource as usize,
            desc as usize,
            crate::console_heap::is_valid_pc_cpu_handle(pc_dest)
        ));
    }
    crate::api_stats::bump(&crate::api_stats::CREATE_SRV);
    // PC D3D12 still validates the view description even when the resource is
    // NULL (the console passes stale/console-only words here), which removes
    // the device. A NULL resource always becomes our benign null-view
    // description, matching the console's "no view" semantics.
    let desc = if resource.is_null() {
        (&raw const NULL_SRV_DESC).cast::<c_void>()
    } else {
        desc
    };
    let (aux_va, aux_size) = unsafe { buffer_view_record_aux(resource, desc, false) };
    let dest_pc = translate_descriptor(dest);
    let track_removal = trace_device_removal_enabled();
    let final_words = if !track_removal || desc.is_null() {
        None
    } else {
        // SAFETY: `desc` is a readable 40-byte PC SRV description.
        Some(unsafe { std::ptr::read_unaligned(desc as *const [u32; 10]) })
    };
    let final_res_desc = if !track_removal || resource.is_null() {
        None
    } else {
        // SAFETY: `resource` is a live ID3D12Resource*.
        unsafe { query_resource_desc(resource) }
    };
    let pre_reason = if track_removal {
        current_device_removed_reason(host)
    } else {
        0
    };
    // SAFETY: forwarded with a translated destination descriptor handle and
    // a non-null PC description (benign null-view desc when the caller passed
    // NULL).
    unsafe { original(this, resource, desc, dest_pc) };
    let removal_reason = if track_removal {
        current_device_removed_reason(host)
    } else {
        0
    };
    if pre_reason == 0 && removal_reason != 0 {
        static SRV_REMOVED_LOGGED: AtomicU64 = AtomicU64::new(0);
        if SRV_REMOVED_LOGGED.fetch_add(1, Ordering::Relaxed) < 16 {
            let res = final_res_desc.map_or_else(
                || "null".to_owned(),
                |d| {
                    format!(
                        "fmt={} dim={} w={} h={} depth={} mips={} flags=0x{:x} layout={}",
                        d.format,
                        d.dimension,
                        d.width,
                        d.height,
                        d.depth_or_array_size,
                        d.mip_levels,
                        d.flags,
                        d.layout
                    )
                },
            );
            let tid = unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() };
            logging::warn(format_args!(
                "stage=srv_view_removed reason=0x{:08x} tid={tid} resource=0x{:x} dest=0x{dest_pc:x} words={final_words:08x?} res=({res}) desc_null={}",
                removal_reason as u32, resource as usize, desc.is_null()
            ));
        }
    }
    check_device_removed("srv_view", || {
        let words = if desc.is_null() {
            [0u32; 10]
        } else {
            // SAFETY: the engine passes a readable 40-byte PC view description.
            unsafe { std::ptr::read_unaligned(desc as *const [u32; 10]) }
        };
        format!(
            "resource_null={} resource=0x{:x} dest=0x{:x} desc={words:08x?}",
            resource.is_null(),
            resource as usize,
            translate_descriptor(dest)
        )
    });
    register_descriptor_record(
        dest,
        translate_descriptor(dest),
        HostRecord {
            kind: RECORD_KIND_SRV,
            src_pc_cpu: translate_descriptor(dest),
            aux_va,
            aux_size,
        },
    );
}

unsafe extern "system" fn hook_create_unordered_access_view(
    this: *mut c_void,
    mut resource: *mut c_void,
    mut counter: *mut c_void,
    desc: *const c_void,
    dest: u64,
) {
    crate::api_stats::bump(&crate::api_stats::CREATE_UAV);
    atole_mh::notify_descriptor_mutated();
    let mapped_desc = remap_pc_view_desc(desc);
    let mut desc = mapped_desc
        .as_ref()
        .map_or(desc, |mapped| mapped.0.as_ptr().cast::<c_void>());
    let host = match host() {
        Ok(host) => host,
        Err(_) => return,
    };
    let original: unsafe extern "system" fn(
        *mut c_void,
        *mut c_void,
        *mut c_void,
        *const c_void,
        u64,
    ) = unsafe { std::mem::transmute(host.original_vtable[SLOT_CREATE_UNORDERED_ACCESS_VIEW]) };
    record_dsv_dimensions(translate_descriptor(dest), None);
    let adjusted_uav_desc: AlignedViewDescWords;
    if !resource.is_null() {
        // SAFETY: `resource` is a live `ID3D12Resource*`.
        if let Some(res_desc) = unsafe { query_resource_desc(resource) } {
            if !desc.is_null() {
                // SAFETY: `desc` is a readable 40-byte PC UAV description.
                let view_words = unsafe { std::ptr::read_unaligned(desc as *const [u32; 10]) };
                log_view_resource_shape_mismatch("uav", &res_desc, true, &view_words);
            }
            let view_fmt = if desc.is_null() {
                0
            } else {
                // SAFETY: `desc` is a readable 40-byte PC UAV description.
                unsafe { std::ptr::read_unaligned(desc as *const [u32; 10])[0] }
            };
            let refused = current_target_format_refused_flags();
            let (ok, new_fmt) =
                uav_resource_compatible(res_desc.flags, res_desc.format, view_fmt, refused);
            if !ok {
                static INCOMPAT_LOGGED: AtomicBool = AtomicBool::new(false);
                if !INCOMPAT_LOGGED.swap(true, Ordering::Relaxed) {
                    logging::warn(format_args!(
                        "stage=uav_view_incompatible_nulled resource=0x{:x} res_fmt={} res_flags=0x{:x} view_fmt={view_fmt}",
                        resource as usize, res_desc.format, res_desc.flags
                    ));
                }
                resource = ptr::null_mut();
                counter = ptr::null_mut();
                desc = (&raw const NULL_UAV_DESC).cast::<c_void>();
            } else if !desc.is_null() {
                let target_fmt = target_format(new_fmt);
                if target_fmt != view_fmt {
                    // SAFETY: `desc` is a readable 40-byte PC UAV description.
                    let mut words = unsafe { std::ptr::read_unaligned(desc as *const [u32; 10]) };
                    words[0] = target_fmt;
                    adjusted_uav_desc = AlignedViewDescWords(words);
                    desc = adjusted_uav_desc.0.as_ptr().cast::<c_void>();
                }
            }
        }
    }
    if !resource.is_null() && !desc.is_null() {
        // SAFETY: the caller passes a readable 40-byte PC UAV description.
        let words = unsafe { std::ptr::read_unaligned(desc as *const [u32; 10]) };
        if words[1] == 1 && words[4] == 0 {
            static ZERO_LOGGED: AtomicBool = AtomicBool::new(false);
            if !ZERO_LOGGED.swap(true, Ordering::Relaxed) {
                logging::warn(format_args!(
                    "stage=uav_zero_elements_nulled resource=0x{:x} format={} first=0x{:x} stride={} flags=0x{:x}",
                    resource as usize,
                    words[0],
                    u64::from(words[2]) | (u64::from(words[3]) << 32),
                    words[5],
                    words[8]
                ));
            }
            resource = ptr::null_mut();
            counter = ptr::null_mut();
            desc = (&raw const NULL_UAV_DESC).cast::<c_void>();
        }
    }
    if trace_mesh_hooks() {
        let pc_dest = translate_descriptor(dest);
        logging::info(format_args!(
            "stage=trace_desc op=uav this=0x{:x} resource=0x{:x} counter=0x{:x} desc=0x{:x} dest=0x{dest:x}->0x{pc_dest:x} valid={}",
            this as usize,
            resource as usize,
            counter as usize,
            desc as usize,
            crate::console_heap::is_valid_pc_cpu_handle(pc_dest)
        ));
    }
    let desc = if resource.is_null() {
        (&raw const NULL_UAV_DESC).cast::<c_void>()
    } else {
        desc
    };
    let (aux_va, aux_size) = unsafe { buffer_view_record_aux(resource, desc, true) };
    // SAFETY: forwarded with a translated destination descriptor handle and a
    // non-null PC description (null-view desc when the caller passed NULL).
    unsafe { original(this, resource, counter, desc, translate_descriptor(dest)) };
    check_device_removed("uav_view", || {
        let words = if desc.is_null() {
            [0u32; 10]
        } else {
            // SAFETY: the engine passes a readable 40-byte PC view description.
            unsafe { std::ptr::read_unaligned(desc as *const [u32; 10]) }
        };
        format!(
            "resource_null={} resource=0x{:x} counter=0x{:x} dest=0x{:x} desc={words:08x?}",
            resource.is_null(),
            resource as usize,
            counter as usize,
            translate_descriptor(dest)
        )
    });
    register_descriptor_record(
        dest,
        translate_descriptor(dest),
        HostRecord {
            kind: RECORD_KIND_UAV,
            src_pc_cpu: translate_descriptor(dest),
            aux_va,
            aux_size,
        },
    );
}

unsafe extern "system" fn hook_create_render_target_view(
    this: *mut c_void,
    resource: *mut c_void,
    desc: *const c_void,
    dest: u64,
) {
    atole_mh::notify_descriptor_mutated();
    let mapped_desc = remap_pc_small_view_desc(desc).map(|mut mapped| {
        mapped.0[0] = target_format(mapped.0[0]);
        mapped
    });
    let desc = mapped_desc
        .as_ref()
        .map_or(desc, |mapped| mapped.0.as_ptr().cast::<c_void>());
    let host = match host() {
        Ok(host) => host,
        Err(_) => return,
    };
    let original: unsafe extern "system" fn(*mut c_void, *mut c_void, *const c_void, u64) =
        unsafe { std::mem::transmute(host.original_vtable[SLOT_CREATE_RENDER_TARGET_VIEW]) };
    record_dsv_dimensions(translate_descriptor(dest), None);
    if trace_mesh_hooks() {
        logging::info(format_args!(
            "stage=trace_desc op=rtv this=0x{:x} resource=0x{:x} desc=0x{:x} dest=0x{dest:x}->0x{:x}",
            this as usize,
            resource as usize,
            desc as usize,
            translate_descriptor(dest)
        ));
    }
    let desc = if resource.is_null() {
        (&raw const NULL_RTV_DESC).cast::<c_void>()
    } else {
        desc
    };
    // SAFETY: forwarded with a translated destination descriptor handle and a
    // non-null PC description.
    unsafe { original(this, resource, desc, translate_descriptor(dest)) };
    check_device_removed("rtv_view", || {
        let words = if desc.is_null() {
            [0u32; 6]
        } else {
            // SAFETY: the engine passes a readable 24-byte PC view description.
            unsafe { std::ptr::read_unaligned(desc as *const [u32; 6]) }
        };
        format!(
            "resource_null={} resource=0x{:x} dest=0x{:x} desc={words:08x?}",
            resource.is_null(),
            resource as usize,
            translate_descriptor(dest)
        )
    });
}

unsafe extern "system" fn hook_create_depth_stencil_view(
    this: *mut c_void,
    resource: *mut c_void,
    desc: *const c_void,
    dest: u64,
) {
    atole_mh::notify_descriptor_mutated();
    let mapped_desc = remap_pc_small_view_desc(desc);
    let desc = mapped_desc
        .as_ref()
        .map_or(desc, |mapped| mapped.0.as_ptr().cast::<c_void>());
    let host = match host() {
        Ok(host) => host,
        Err(_) => return,
    };
    let original: unsafe extern "system" fn(*mut c_void, *mut c_void, *const c_void, u64) =
        unsafe { std::mem::transmute(host.original_vtable[SLOT_CREATE_DEPTH_STENCIL_VIEW]) };
    let translated_dest = translate_descriptor(dest);
    let dims = if resource.is_null() {
        None
    } else {
        // SAFETY: `resource` is the live depth resource backing this DSV.
        unsafe { query_resource_desc(resource) }
            .filter(|d| d.width > 0 && d.height > 0)
            .map(|d| (d.width.min(u64::from(u32::MAX)) as u32, d.height))
    };
    if trace_mesh_hooks() {
        logging::info(format_args!(
            "stage=trace_desc op=dsv this=0x{:x} resource=0x{:x} desc=0x{:x} dest=0x{dest:x}->0x{:x}",
            this as usize,
            resource as usize,
            desc as usize,
            translated_dest
        ));
    }
    let desc = if resource.is_null() {
        (&raw const NULL_DSV_DESC).cast::<c_void>()
    } else {
        desc
    };
    // SAFETY: forwarded with a translated destination descriptor handle and a
    // non-null PC description.
    unsafe { original(this, resource, desc, translated_dest) };
    check_device_removed("dsv_view", || {
        let words = if desc.is_null() {
            [0u32; 6]
        } else {
            // SAFETY: the engine passes a readable 24-byte PC view description.
            unsafe { std::ptr::read_unaligned(desc as *const [u32; 6]) }
        };
        format!(
            "resource_null={} resource=0x{:x} dest=0x{translated_dest:x} desc={words:08x?}",
            resource.is_null(),
            resource as usize
        )
    });
    record_dsv_dimensions(translated_dest, dims);
}

unsafe extern "system" fn hook_create_sampler(
    this: *mut c_void,
    desc: *const c_void,
    dest: u64,
) {
    atole_mh::notify_descriptor_mutated();
    let host = match host() {
        Ok(host) => host,
        Err(_) => return,
    };
    let original: unsafe extern "system" fn(*mut c_void, *const c_void, u64) =
        unsafe { std::mem::transmute(host.original_vtable[SLOT_CREATE_SAMPLER]) };
    record_dsv_dimensions(translate_descriptor(dest), None);
    if trace_mesh_hooks() {
        logging::info(format_args!(
            "stage=trace_desc op=sampler this=0x{:x} dest=0x{dest:x}->0x{:x}",
            this as usize,
            translate_descriptor(dest)
        ));
    }
    let desc = if desc.is_null() {
        (&raw const NULL_SAMPLER_DESC).cast::<c_void>()
    } else {
        desc
    };
    // SAFETY: forwarded with a translated destination descriptor handle and a
    // non-null sampler description.
    let dest_pc = translate_descriptor(dest);
    unsafe { original(this, desc, dest_pc) };
    check_device_removed("sampler_view", || {
        format!("dest=0x{dest_pc:x}")
    });
    register_descriptor_record(
        dest,
        translate_descriptor(dest),
        HostRecord {
            kind: RECORD_KIND_SAMPLER,
            src_pc_cpu: translate_descriptor(dest),
            aux_va: 0,
            aux_size: 0,
        },
    );
}

#[allow(clippy::too_many_arguments)]
unsafe extern "system" fn hook_copy_descriptors(
    this: *mut c_void,
    num_dest_ranges: u32,
    dest_starts: *const u64,
    dest_sizes: *const u32,
    num_src_ranges: u32,
    src_starts: *const u64,
    src_sizes: *const u32,
    heap_type: u32,
) {
    atole_mh::notify_descriptor_mutated();
    let host = match host() {
        Ok(host) => host,
        Err(_) => return,
    };
    let original: unsafe extern "system" fn(
        *mut c_void,
        u32,
        *const u64,
        *const u32,
        u32,
        *const u64,
        *const u32,
        u32,
    ) = unsafe { std::mem::transmute(host.original_vtable[SLOT_COPY_DESCRIPTORS]) };
    let dest = unsafe { translate_handle_array(dest_starts, num_dest_ranges) };
    let src = unsafe { translate_handle_array(src_starts, num_src_ranges) };
    let dest_ptr = dest
        .as_ref()
        .map_or(dest_starts, |v| v.as_ptr());
    let src_ptr = src.as_ref().map_or(src_starts, |v| v.as_ptr());
    let step = descriptor_increment(host, this, heap_type);
    if let Some(translated_dest) = dest.as_ref() {
        for (index, &dest_handle) in translated_dest.iter().enumerate() {
            let count = if dest_sizes.is_null() {
                // D3D12 CopyDescriptors: a NULL sizes array means one
                // descriptor per destination range.
                1
            } else {
                // SAFETY: `index < num_dest_ranges` and dest_sizes is the
                // caller's readable API array.
                unsafe { *dest_sizes.add(index) }
            };
            forget_dsv_dimensions_range(dest_handle, count, step);
        }
    }
    if trace_mesh_hooks() {
        logging::info(format_args!(
            "stage=trace_desc op=copy num_dest={num_dest_ranges} num_src={num_src_ranges} dest0=0x{:x} src0=0x{:x}",
            dest.as_ref().and_then(|v| v.first().copied()).unwrap_or(0),
            src.as_ref().and_then(|v| v.first().copied()).unwrap_or(0)
        ));
    }
    // SAFETY: forwarded with translated handle arrays.
    unsafe {
        original(
            this,
            num_dest_ranges,
            dest_ptr,
            dest_sizes,
            num_src_ranges,
            src_ptr,
            src_sizes,
            heap_type,
        );
    }
    check_device_removed("copy_descriptors", || {
        format!("num_dest={num_dest_ranges} num_src={num_src_ranges}")
    });
    // Mirror the record headers/registry entries range by range (source ranges
    // are consumed sequentially to fill destination ranges). A NULL sizes
    // array means one descriptor per range in both arrays.
    if !dest_starts.is_null()
        && !src_starts.is_null()
        && num_dest_ranges > 0
        && num_src_ranges > 0
    {
        let dest_size_at = |index: usize| -> u32 {
            if dest_sizes.is_null() {
                1
            } else {
                // SAFETY: `index < num_dest_ranges` and dest_sizes is readable.
                unsafe { *dest_sizes.add(index) }
            }
        };
        let src_size_at = |index: usize| -> u32 {
            if src_sizes.is_null() {
                1
            } else {
                // SAFETY: `index < num_src_ranges` and src_sizes is readable.
                unsafe { *src_sizes.add(index) }
            }
        };
        let mut src_index = 0usize;
        let mut src_left = src_size_at(0);
        let mut src_offset = 0u64;
        for dest_index in 0..num_dest_ranges as usize {
            // SAFETY: `dest_index` is within `num_dest_ranges` and checked non-null.
            let dest_start = unsafe { *dest_starts.add(dest_index) };
            let mut dest_left = dest_size_at(dest_index);
            let mut dest_offset = 0u64;
            while dest_left > 0 && src_index < num_src_ranges as usize {
                let take = dest_left.min(src_left);
                // SAFETY: `src_index < num_src_ranges` and `src_starts` was
                // checked non-null above.
                let src_start = unsafe { *src_starts.add(src_index) };
                propagate_records(
                    src_start.wrapping_add(src_offset.wrapping_mul(step)),
                    dest_start.wrapping_add(dest_offset.wrapping_mul(step)),
                    take,
                    step,
                );
                dest_left -= take;
                dest_offset += u64::from(take);
                src_left -= take;
                src_offset += u64::from(take);
                if src_left == 0 {
                    src_index += 1;
                    if src_index < num_src_ranges as usize {
                        src_left = src_size_at(src_index);
                        src_offset = 0;
                    }
                }
            }
        }
    }
}

unsafe extern "system" fn hook_copy_descriptors_simple(
    this: *mut c_void,
    num_descriptors: u32,
    dest_start: u64,
    src_start: u64,
    heap_type: u32,
) {
    atole_mh::notify_descriptor_mutated();
    let host = match host() {
        Ok(host) => host,
        Err(_) => return,
    };
    let original: unsafe extern "system" fn(*mut c_void, u32, u64, u64, u32) =
        unsafe { std::mem::transmute(host.original_vtable[SLOT_COPY_DESCRIPTORS_SIMPLE]) };
    if trace_mesh_hooks() {
        logging::info(format_args!(
            "stage=trace_desc op=copy_simple num={num_descriptors} dest=0x{dest_start:x}->0x{:x} src=0x{src_start:x}->0x{:x}",
            translate_descriptor(dest_start),
            translate_descriptor(src_start)
        ));
    }
    // SAFETY: forwarded with translated descriptor handles.
    unsafe {
        original(
            this,
            num_descriptors,
            translate_descriptor(dest_start),
            translate_descriptor(src_start),
            heap_type,
        );
    }
    check_device_removed("copy_descriptors_simple", || {
        format!("num={num_descriptors}")
    });
    let step = descriptor_increment(host, this, heap_type);
    forget_dsv_dimensions_range(translate_descriptor(dest_start), num_descriptors, step);
    propagate_records(src_start, dest_start, num_descriptors, step);
}

/// Console slot 76 `CreateCommittedResourceX` shares PC slot 27's ABI (the
/// trailing DCC options are ignored by the PC runtime).
unsafe extern "system" fn hook_create_committed_resource_x(
    this: *mut c_void,
    heap: *const c_void,
    heap_flags: u32,
    desc: *const c_void,
    state: u32,
    clear: *const c_void,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    crate::api_stats::bump(&crate::api_stats::CREATE_COMMITTED);
    let host = match host() {
        Ok(host) => host,
        Err(_) => return E_FAIL,
    };
    let original: unsafe extern "system" fn(
        *mut c_void,
        *const c_void,
        u32,
        *const c_void,
        u32,
        *const c_void,
        *const GUID,
        *mut *mut c_void,
    ) -> HRESULT = unsafe { std::mem::transmute(host.orig_create_committed_resource) };
    let sanitized = if desc.is_null() {
        None
    } else {
        // SAFETY: caller passes a readable resource description.
        let mut d = unsafe { *(desc as *const mh_d3d12_raw::types::D3D12ResourceDesc) };
        sanitize_resource_desc(&mut d);
        Some(d)
    };
    let desc_ptr = sanitized
        .as_ref()
        .map_or(desc, |d| d as *const mh_d3d12_raw::types::D3D12ResourceDesc as *const c_void);
    if let Some(d) = sanitized.as_ref() {
        log_large_texture_target("committed_x", d);
    }
    let _ = heap_flags;
    let (mut hr, heap_choice) = if let Some(sanitized) = sanitized.as_ref() {
        static LOGGED: AtomicBool = AtomicBool::new(false);
        // SAFETY: slot 27 and the console `CreateCommittedResourceX` share the
        // heap-properties ABI apart from the untyped trailing pointer type.
        let committed: CreateCommittedResourceFn = unsafe { std::mem::transmute(original) };
        // SAFETY: forwarded to the real slot 27 with sanitized description/flags.
        unsafe {
            create_committed_resource_cpu_mappable(
                committed,
                this,
                heap as *const mh_d3d12_raw::types::D3D12HeapProperties,
                0,
                sanitized,
                state,
                clear,
                iid,
                out,
                "committed_x",
                &LOGGED,
            )
        }
    } else {
        // SAFETY: forwarded to the real slot 27 with sanitized description/flags.
        (
            unsafe { original(this, heap, 0, desc_ptr, state, clear, iid, out) },
            ConsoleHeapChoice::Default,
        )
    };
    if hr >= 0 && !out.is_null() {
        match unsafe {
            allocate_title_resource_memory(
                this,
                heap as *const mh_d3d12_raw::types::D3D12HeapProperties,
                desc as *const mh_d3d12_raw::types::D3D12ResourceDesc,
            )
        } {
            Err(error) => {
                // SAFETY: original succeeded and returned a live host resource in `out`.
                release_com_resource(unsafe { *out });
                // SAFETY: out is writable.
                unsafe { *out = ptr::null_mut() };
                hr = error;
            }
            Ok(allocation) => {
                let created = unsafe { *out };
                if !created.is_null() {
                    let requested_heap = unsafe {
                        (heap as *const mh_d3d12_raw::types::D3D12HeapProperties).as_ref()
                    }
                    .map_or(mh_d3d12_raw::types::D3D12_HEAP_TYPE_DEFAULT, |p| p.typ);
                    let final_heap = final_heap_type_for_telemetry(requested_heap, heap_choice);
                    if let Some(d) = sanitized.as_ref() {
                        // SAFETY: `this` is the live host device and `d` is valid.
                        let bytes = unsafe { resource_allocation_info(this, d) }
                            .map_or(d.width, |info| info.size_in_bytes);
                        record_heap_allocation(final_heap, bytes);
                    }
                    if let Some(allocation) = allocation {
                        record_title_resource_allocation(created as usize, allocation);
                        // SAFETY: `created` is the live title resource created above.
                        unsafe { install_tracked_resource_release_hook(created) };
                    }
                    if let Some(d) = sanitized.as_ref() {
                        if is_tracked_buffer_desc(d) {
                            let gpu_va = unsafe { resource_gpu_va(created) };
                            // SAFETY: `created` is the live resource created above.
                            unsafe {
                                register_title_tracked_buffer(
                                    created,
                                    gpu_va,
                                    d.width,
                                    final_heap
                                        == mh_d3d12_raw::types::D3D12_HEAP_TYPE_UPLOAD,
                                );
                            }
                        }
                    }
                }
            }
        }
    }
    if hr < 0 || trace_mesh_hooks() {
        logging::info(format_args!(
            "stage=console_committed_x hr=0x{:08x} heap_flags=0x{:x} state=0x{:x} out=0x{:x}",
            hr as u32,
            heap_flags,
            state,
            if out.is_null() { 0 } else { (unsafe { *out }) as usize }
        ));
    }
    if hr < 0 {
        log_device_removed_reason(hr);
    } else {
        if !out.is_null() {
            // SAFETY: original succeeded and filled `out` with a live resource.
            unsafe { wrap_map_probe_diag(*out, sanitized.as_ref(), "committed_x") };
        }
        check_device_removed("create_committed_x", || {
            format!(
                "out=0x{:x}",
                if out.is_null() { 0 } else { (unsafe { *out }) as usize }
            )
        });
    }
    hr
}

/// Console slot 78 `SetFrameInterval` (headless: accept and ignore).
unsafe extern "system" fn hook_frame_set_interval(
    _this: *mut c_void,
    _output: *mut c_void,
    length: u32,
    _period: u32,
    _flags: u32,
) -> HRESULT {
    if length > 0 { crate::frame_clock::set_title_interval_us(length); }
    if trace_device_slots_enabled() {
        logging::info(format_args!("stage=frame_set_interval_us length={length}"));
    }
    windows_sys::Win32::Foundation::S_OK
}

/// Console slot 79 `ScheduleFrame` (headless: accept and ignore).
unsafe extern "system" fn hook_frame_schedule(
    _this: *mut c_void,
    kind: u32,
    offset: u32,
    _list: *const u8,
    flags: u32,
) -> HRESULT {
    if trace_mesh_hooks() {
        logging::info(format_args!(
            "stage=frame_schedule kind={kind} offset={offset} flags={flags}"
        ));
    }
    windows_sys::Win32::Foundation::S_OK
}

/// Console slot 80 `WaitFrame` (headless: returns immediately with a monotonic token).
unsafe extern "system" fn hook_frame_wait(
    _this: *mut c_void,
    kind: u32,
    timeout_ms: u32,
    _list: *const u8,
    flags: u32,
    token: *mut u64,
) -> HRESULT {
    // Frame event clock (simplified VODKA invariant): only the origin event
    // (kind 0) starts a frame and issues a new token. Other events keep the
    // token the title passed in. Polling uses the origin interval; blocking
    // kinds are paced by Present (frame_clock), so no queue drain here.
    const ORIGIN: u32 = 0;
    const TOKEN_ON_TIMEOUT: u32 = 2;
    static FRAME_TOKEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    static LAST_TICK: OnceLock<Mutex<Option<std::time::Instant>>> = OnceLock::new();
    let mut hr: HRESULT = windows_sys::Win32::Foundation::S_OK;
    if kind == ORIGIN {
        let now = std::time::Instant::now();
        let mut last = LAST_TICK
            .get_or_init(|| Mutex::new(None))
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match *last {
            Some(at) if now.duration_since(at) < crate::frame_clock::origin_interval() => {
                hr = windows_sys::Win32::Foundation::S_FALSE;
            }
            _ => {
                *last = Some(now);
                hr = windows_sys::Win32::Foundation::S_OK;
            }
        }
        drop(last);
        if hr == windows_sys::Win32::Foundation::S_OK || flags & TOKEN_ON_TIMEOUT != 0 {
            let frame = FRAME_TOKEN.fetch_add(1, Ordering::Relaxed) + 1;
            if !token.is_null() {
                // SAFETY: the title passes its writable token pointer.
                unsafe { *token = frame };
            }
        }
    }
    if trace_mesh_hooks() {
        logging::info(format_args!(
            "stage=frame_wait kind={kind} timeout_ms={timeout_ms} flags={flags} hr=0x{:08x}",
            hr as u32
        ));
    }
    hr
}

/// Console slot 81 `GetFrameStatistics`.
unsafe extern "system" fn hook_frame_statistics(
    _this: *mut c_void,
    _token: u64,
    _kinds: u32,
    count: *mut u32,
    _out: *mut u8,
) -> HRESULT {
    if !count.is_null() {
        // SAFETY: `count` is the caller's writable out pointer.
        unsafe { *count = 0 };
    }
    if trace_mesh_hooks() {
        logging::info(format_args!(
            "stage=frame_statistics token={_token} kinds={_kinds}"
        ));
    }
    windows_sys::Win32::Foundation::S_OK
}

/// Slot 16: forwards `CreateRootSignature` to the real device and registers
/// the original root signature with `atole-mh` (`space 999` GFX/compute aux
/// variants, 63/64-DWORD budget handling via `gfx_cbv_shrink`).
unsafe extern "system" fn hook_create_root_signature(
    this: *mut c_void,
    node_mask: u32,
    blob: *const c_void,
    blob_len: usize,
    riid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    if trace_mesh_hooks() {
        logging::info(format_args!(
            "stage=trace_desc op=create_root_signature this=0x{:x} blob_len={blob_len}",
            this as usize
        ));
    }
    // SAFETY: args come from the console/PC CreateRootSignature call site and
    // are forwarded to the original method captured before patching.
    let hr = unsafe {
        mh_bridge::handle_create_root_signature(this, node_mask, blob, blob_len, riid, out)
    };
    if trace_mesh_hooks() {
        let created = if !out.is_null() && hr >= 0 {
            // SAFETY: `out` is checked non-null and the call reported success.
            unsafe { *out as usize }
        } else {
            0
        };
        logging::info(format_args!(
            "stage=trace_desc op=create_root_signature_done hr=0x{:08x} out=0x{created:x}",
            hr as u32
        ));
    }
    check_device_removed("create_root_signature", || {
        format!("hr=0x{:08x}", hr as u32)
    });
    hr
}

/// Slot 36 `CreateFence`: wraps the real PC fence in the console 24-slot
/// layout (`refs/vodka/crates/larp-gpu/src/fence.rs`).
unsafe extern "system" fn hook_create_fence(
    this: *mut c_void,
    initial_value: u64,
    flags: u32,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    let host = match host() {
        Ok(host) => host,
        Err(_) => return E_FAIL,
    };
    let original: unsafe extern "system" fn(
        *mut c_void,
        u64,
        u32,
        *const GUID,
        *mut *mut c_void,
    ) -> HRESULT = unsafe { std::mem::transmute(host.original_vtable[SLOT_CREATE_FENCE]) };
    if crate::presenter::in_swapchain_device_call()
        || crate::mh_bridge::engine_fence_creation_active()
    {
        // DXGI during swap-chain creation and the in-process mesh engine both
        // expect a real PC ID3D12Fence, not our console wrapper; the signature
        // is identical.
        return unsafe { original(this, initial_value, flags, iid, out) };
    }
    // SAFETY: args come from the caller's CreateFence call and are forwarded
    // to the real device slot.
    unsafe {
        crate::console_fence::create_fence(this, initial_value, flags, iid, out, original)
    }
}

/// Slot 41: forwards `CreateCommandSignature` and registers mesh indirect
/// signatures with `atole-mh` (retrying with stand-in DISPATCH args when the
/// host has no mesh tier).
unsafe extern "system" fn hook_create_command_signature(
    this: *mut c_void,
    desc: *const D3D12CommandSignatureDesc,
    root_sig: *mut c_void,
    riid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    // SAFETY: args come from the CreateCommandSignature call site and are
    // forwarded to the original method captured before patching.
    unsafe { mh_bridge::handle_create_command_signature(this, desc, root_sig, riid, out) }
}

/// Console command-list IIDs from `refs/vodka/crates/larp-gpu/src/list.rs`
/// (the console's List5/List6 use different GUIDs than PC).
const CONSOLE_IID_GRAPHICS_COMMAND_LIST5: GUID =
    GUID::from_u128(0x55050859_4024_474c_98cf_645b51dc4874);
const CONSOLE_IID_GRAPHICS_COMMAND_LIST6: GUID =
    GUID::from_u128(0xc3827890_4024_474c_98cf_645b51dc4874);

fn guid_text(iid: &GUID) -> String {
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

fn guid_eq(a: &GUID, b: &GUID) -> bool {
    a.data1 == b.data1
        && a.data2 == b.data2
        && a.data3 == b.data3
        && a.data4 == b.data4
}

fn is_pc_command_list_iid(iid: &GUID) -> bool {
    use mh_d3d12_raw::guids as g;
    guid_eq(iid, &g::IID_ID3D12_COMMAND_LIST)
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

/// Slot 73: console `CreateCommandListX` (PC slot 73 is `CreateShaderCacheSession`).
/// Console description: `{kind, flags, nodes, barrierBatch}` with the PC
/// argument order moved into a descriptor plus `(allocator, pipeline, iid, out)`.
///
/// Console List5/List6 use different IIDs and a 160-slot table layout with
/// inline fields read/written by the title (`refs/vodka/crates/larp-gpu/src/list.rs`),
/// plus console-only methods beyond PC's 80-slot `ID3D12GraphicsCommandList6`
/// vtable (e.g. newer-list slots 131/132 = pipeline sync/wait at 0x418/0x420).
/// Returning a real PC list under a console IID caused calls past the PC
/// vtable and a failed `Close`, so console list IIDs are refused cleanly until
/// an ATOLE/VODKA-style console command-list object exists. Only real PC
/// command-list IIDs are forwarded to `CreateCommandList`.
#[repr(C)]
#[derive(Clone, Copy)]
struct ConsoleCommandListDesc {
    kind: u32,
    flags: u32,
    nodes: u32,
    barrier_batch: u32,
}

unsafe extern "system" fn hook_create_command_list_x(
    this: *mut c_void,
    desc: *const ConsoleCommandListDesc,
    allocator: *mut c_void,
    pipeline: *mut c_void,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    if this.is_null() || desc.is_null() || iid.is_null() || out.is_null() {
        clear_out(out);
        return E_INVALIDARG;
    }
    clear_out(out);
    let host = match host() {
        Ok(host) => host,
        Err(_) => return E_FAIL,
    };
    // SAFETY: the title passes a readable console command-list description.
    let console = unsafe { *desc };
    // SAFETY: `iid` is checked non-null and points to a 16-byte COM GUID.
    let requested_iid = unsafe { *iid };
    if trace_device_slots_enabled() {
        logging::info(format_args!(
            "stage=device_hook_create_command_list_x kind={} flags={} nodes={} barrier_batch={} allocator=0x{:x} pipeline=0x{:x} iid={}",
            console.kind,
            console.flags,
            console.nodes,
            console.barrier_batch,
            allocator as usize,
            pipeline as usize,
            guid_text(&requested_iid),
        ));
    }
    if guid_eq(&requested_iid, &CONSOLE_IID_GRAPHICS_COMMAND_LIST6)
        || guid_eq(&requested_iid, &CONSOLE_IID_GRAPHICS_COMMAND_LIST5)
        || is_pc_command_list_iid(&requested_iid)
    {
        let original: unsafe extern "system" fn(
            *mut c_void,
            u32,
            u32,
            *mut c_void,
            *mut c_void,
            *const GUID,
            *mut *mut c_void,
        ) -> HRESULT = unsafe { std::mem::transmute(host.orig_create_command_list) };
        let list_desc = ConsoleListDesc {
            kind: console.kind,
            flags: console.flags,
            nodes: console.nodes,
            barrier_batch: console.barrier_batch,
        };
        // SAFETY: `this` is the real PC device; `original` is its unhooked
        // CreateCommandList slot 12; `iid`/`out` are the caller's pointers.
        let hr = unsafe {
            console_list::create_command_list_x(
                this,
                &list_desc,
                allocator,
                pipeline,
                iid,
                out,
                original,
            )
        };
        let created = if hr >= 0 && !out.is_null() {
            // SAFETY: `out` is the caller's writable out pointer.
            unsafe { *out }
        } else {
            ptr::null_mut()
        };
        if hr >= 0 {
            logging::info(format_args!(
                "stage=command_list_created host_iid=console_wrapper requested_iid={} out=0x{:x} newer_layout={}",
                guid_text(&requested_iid),
                created as usize,
                console_list::newer_layout(),
            ));
        } else {
            logging::warn(format_args!(
                "stage=command_list_create_failed hr=0x{:08x} requested_iid={}",
                hr as u32,
                guid_text(&requested_iid),
            ));
        }
        if trace_device_slots_enabled() {
            logging::info(format_args!(
                "stage=device_hook_create_command_list_x_result hr=0x{:08x} out=0x{:x}",
                hr as u32,
                created as usize,
            ));
        }
        return hr;
    }
    if !is_pc_command_list_iid(&requested_iid) {
        logging::warn(format_args!(
            "stage=command_list_iid_unsupported requested_iid={}",
            guid_text(&requested_iid)
        ));
        return E_NOINTERFACE;
    }
    // Unreachable for current PC/console list IIDs; kept as fail-closed.
    logging::warn(format_args!(
        "stage=command_list_iid_unsupported requested_iid={}",
        guid_text(&requested_iid)
    ));
    E_NOINTERFACE
}

unsafe extern "system" fn hook_create_pipeline_state(
    this: *mut c_void,
    desc: *const c_void,
    riid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    let _hang_guard = TitleHangDetectorPauseGuard::enter();
    // SAFETY: `this`, `desc`, `riid` and `out` are the arguments of PC
    // ID3D12Device2::CreatePipelineState (slot 47) or the console
    // `create_stream` method (slot 86); the bridge parses the stream, routes
    // MS pipelines to atole-mh and forwards non-mesh streams to the original.
    unsafe {
        mh_bridge::handle_create_pipeline_state(
            this,
            desc as *const D3D12PipelineStateStreamDesc,
            riid,
            out,
        )
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic_host_shader() -> HostShader {
        HostShader {
            stage: HwStage::Ps,
            dxil: vec![0x44, 0x58, 0x42, 0x43, 1, 2, 3, 4, 5],
            user_data: vec![
                UserData {
                    index: 0,
                    slot: 1,
                    root: RootType::Constants,
                    dword: 0,
                },
                UserData {
                    index: 7,
                    slot: 3,
                    root: RootType::Other(0x1234),
                    dword: 2,
                },
            ],
            samplers: vec![[1, 2, 3, 4], [5, 6, 7, 8]],
            static_samplers: vec![StaticSampler {
                filter: 0x55,
                address: [1, 3, 2],
                mip_lod_bias: -1.5,
                max_anisotropy: 8,
                comparison: 4,
                border: 1,
                min_lod: 0.25,
                max_lod: 12.5,
            }],
            root_cbvs: vec![2, 5],
            root_srvs: vec![3, SLOT_TABLES, 250],
            root_uavs: vec![1, 70],
            root_indexed_views: vec![larp_shader::resource::RootIndexedView {
                table_slot: 252,
                constant_slot: 2,
                constant_dword: 4,
                byte_offset: 64,
                shift: 7,
            }],
            half_views: vec![(4, 9)],
            half_accesses: 12,
            lds_meetings: [3, 4],
            constant_reads: vec![(252, 2, 16, 1)],
            slot_views: vec![(252, u32::MAX)],
            promoted_cbvs: vec![(128, 252, 3)],
            promoted_srvs: vec![(129, 252, 4, 256)],
            promoted_table_srvs: vec![(130, 252, 5, 11), (131, 252, 6, 10)],
            promoted_bundle: 2,
            promoted_samplers: vec![(2, 252, 1, 4)],
            promoted_table_uavs: vec![(3, 252, 2, 11)],
            raw_uav_shift_base: 5,
            packed_shifts: true,
        }
    }

    #[test]
    fn abi_struct_layouts_match_windows_sdk() {
        assert_eq!(size_of::<ShaderBytecode>(), 16);
        assert_eq!(size_of::<RootParameter1>(), 32);
        assert_eq!(offset_of!(RootParameter1, shader_visibility), 24);
        assert_eq!(size_of::<DescriptorRange1>(), 24);
        assert_eq!(size_of::<StaticSamplerDesc>(), 52);
        assert_eq!(size_of::<RootSignatureDesc1>(), 40);
        assert_eq!(size_of::<VersionedRootSignatureDesc>(), 48);
        assert_eq!(size_of::<GraphicsPipelineStateDesc>(), 656);
        assert_eq!(size_of::<ComputePipelineStateDesc>(), 56);
    }

    #[test]
    fn trace_stub_table_covers_all_unhooked_slots() {
        let table = trace_stub_table();
        assert_eq!(table.len(), VTABLE_SLOTS);
        for (slot, &entry) in table.iter().enumerate() {
            if slot < 3 || matches!(slot, 10 | 11 | 47) || slot >= 96 {
                assert_eq!(entry, 0, "slot {slot} must stay real");
            } else {
                assert_ne!(entry, 0, "slot {slot} missing trace stub");
            }
        }
    }

    #[test]
    fn host_shader_payload_roundtrip_preserves_every_field() {
        let shader = synthetic_host_shader();
        let encoded = encode_host_shader(&shader);
        assert!(encoded.starts_with(HOST_SHADER_MAGIC));
        let decoded = decode_host_shader(&encoded).expect("roundtrip");
        assert_eq!(decoded, shader);
    }

    #[test]
    fn host_shader_payload_rejects_corrupt_data() {
        let shader = synthetic_host_shader();
        let encoded = encode_host_shader(&shader);

        assert!(decode_host_shader(b"").is_err());
        assert!(decode_host_shader(b"NOPE").is_err());
        assert!(decode_host_shader(&encoded[..encoded.len() - 1]).is_err());
        let mut trailing = encoded.clone();
        trailing.push(0);
        assert!(decode_host_shader(&trailing).is_err());

        let mut bad_stage = encoded.clone();
        bad_stage[4] = 0xFF;
        assert!(decode_host_shader(&bad_stage).is_err());

        let mut truncated_len = encoded.clone();
        truncated_len[5..9].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(decode_host_shader(&truncated_len).is_err());
    }

    fn vega8_policy() -> AmdPolicy {
        AmdPolicy::for_host(0x1002, 0x15e7, 0, 64, 64)
    }

    #[test]
    fn flags_digest_tracks_policy_switches_and_correctness() {
        let policy = vega8_policy();
        let base = host_flags_digest(
            0x1002,
            0x15e7,
            "synthetic",
            &policy,
            Some(&[7u8; 32]),
            |_| None,
            0x1234,
            true,
        );
        assert_eq!(base.len(), 32);
        assert_eq!(
            base,
            host_flags_digest(
                0x1002,
                0x15e7,
                "synthetic",
                &policy,
                Some(&[7u8; 32]),
                |_| None,
                0x1234,
                true,
            )
        );

        // Wave64-only hosts encode the refusal policy as a distinct token so
        // cached payloads with wave32 replacements miss once and re-translate.
        assert_ne!(
            base,
            host_flags_digest(
                0x1002,
                0x15e7,
                "synthetic",
                &policy,
                Some(&[7u8; 32]),
                |_| None,
                0x1234,
                false,
            )
        );

        let other_policy = AmdPolicy::for_host(0x1002, 0x15e7, 11, 64, 64);
        assert_ne!(
            base,
            host_flags_digest(
                0x1002,
                0x15e7,
                "synthetic",
                &other_policy,
                Some(&[7u8; 32]),
                |_| None,
                0x1234,
                true,
            )
        );

        assert_ne!(
            base,
            host_flags_digest(
                0x1002,
                0x15e7,
                "synthetic",
                &policy,
                Some(&[7u8; 32]),
                |name| (name == "LARP_SHADER_OPT").then(|| "1".to_owned()),
                0x1234,
                true,
            )
        );
        assert_ne!(
            base,
            host_flags_digest(
                0x1002,
                0x15e7,
                "synthetic",
                &policy,
                Some(&[7u8; 32]),
                |_| None,
                0x5678,
                true,
            )
        );
        assert_ne!(
            base,
            host_flags_digest(
                0x1002,
                0x15e7,
                "synthetic",
                &policy,
                Some(&[8u8; 32]),
                |_| None,
                0x1234,
                true,
            )
        );
        assert_ne!(
            base,
            host_flags_digest(
                0x1002,
                0x15e7,
                "synthetic",
                &policy,
                None,
                |_| None,
                0x1234,
                true,
            )
        );
    }

    #[test]
    fn root_signature_plan_unions_stages_and_handles_promotions() {
        let vs = HostShader {
            stage: HwStage::Vs,
            dxil: vec![1],
            user_data: vec![UserData {
                index: 0,
                slot: 0,
                root: RootType::Constants,
                dword: 0,
            }],
            samplers: vec![],
            static_samplers: vec![StaticSampler {
                filter: 0x55,
                address: [1, 3, 2],
                mip_lod_bias: -1.5,
                max_anisotropy: 8,
                comparison: 4,
                border: 1,
                min_lod: 0.25,
                max_lod: 12.5,
            }],
            root_cbvs: vec![0, 2],
            root_srvs: vec![SLOT_TABLES, SLOT_TABLES],
            root_uavs: vec![1, 80],
            root_indexed_views: vec![],
            half_views: vec![],
            half_accesses: 0,
            lds_meetings: [0; 2],
            constant_reads: vec![],
            slot_views: vec![],
            promoted_cbvs: vec![],
            promoted_srvs: vec![],
            promoted_table_srvs: vec![],
            promoted_bundle: 0,
            promoted_samplers: vec![],
            promoted_table_uavs: vec![],
            raw_uav_shift_base: 0,
            packed_shifts: false,
        };
        let ps = synthetic_host_shader();
        let plan = build_root_signature_plan(
            &[
                (&vs, D3D12_SHADER_VISIBILITY_VERTEX),
                (&ps, D3D12_SHADER_VISIBILITY_PIXEL),
            ],
            false,
            false,
        )
        .expect("plan builds");

        // Root constants cover the widest stage (ps user data max index 7 -> 8 dwords).
        let constants = plan
            .params
            .iter()
            .find(|p| p.parameter_type == D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS)
            .expect("root constants");
        let count = unsafe { constants.anonymous.constants.num_32bit_values };
        assert_eq!(count, 8);

        // Deduplicated root bindings: b0, b2, b5; t250(SRV root), t252(table), t3(SRV), u1(table), u70(root).
        let table_params = plan
            .params
            .iter()
            .filter(|p| p.parameter_type == D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE)
            .count();
        // u1, SLOT_TABLES SRV, promoted bundle SRV, sampler table, promoted
        // table UAV = 5 tables.
        assert_eq!(table_params, 5);
        assert_eq!(plan.samplers.len(), 1);
        assert_eq!(plan.samplers[0].shader_register, 0);
        assert_eq!(plan.samplers[0].shader_visibility, D3D12_SHADER_VISIBILITY_ALL);

        assert_ne!(plan.flags & D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT, 0);
        assert_ne!(plan.flags & D3D12_ROOT_SIGNATURE_FLAG_DENY_HULL_SHADER_ROOT_ACCESS, 0);
        assert_ne!(plan.flags & D3D12_ROOT_SIGNATURE_FLAG_DENY_DOMAIN_SHADER_ROOT_ACCESS, 0);
        assert_ne!(plan.flags & D3D12_ROOT_SIGNATURE_FLAG_DENY_GEOMETRY_SHADER_ROOT_ACCESS, 0);
        assert_eq!(plan.flags & D3D12_ROOT_SIGNATURE_FLAG_DENY_PIXEL_SHADER_ROOT_ACCESS, 0);
        assert_eq!(plan.flags & D3D12_ROOT_SIGNATURE_FLAG_DENY_VERTEX_SHADER_ROOT_ACCESS, 0);
        assert_ne!(plan.flags & D3D12_ROOT_SIGNATURE_FLAG_CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED, 0);
        assert_ne!(plan.flags & D3D12_ROOT_SIGNATURE_FLAG_SAMPLER_HEAP_DIRECTLY_INDEXED, 0);

        // The descriptor table flags for promoted bundle SRVs include the
        // buffer-bounds flag because shapes 11 and 10 are present.
        let bundle = plan
            .ranges
            .iter()
            .find(|r| r.base_shader_register == 130 && r.num_descriptors == 2)
            .expect("bundle range");
        assert_eq!(bundle.register_space, PROMOTED_TABLE_SRV_SPACE);
        assert_ne!(
            bundle.flags & D3D12_DESCRIPTOR_RANGE_FLAG_DESCRIPTORS_STATIC_KEEPING_BUFFER_BOUNDS_CHECKS,
            0
        );
    }

    #[test]
    fn root_signature_plan_keeps_per_stage_overlapping_promoted_tables() {
        let mut vs = synthetic_host_shader();
        vs.stage = HwStage::Vs;
        vs.promoted_table_srvs = vec![(0, 1, 8, 2), (1, 1, 6, 130)];
        vs.promoted_bundle = 0;
        vs.promoted_samplers.clear();
        vs.promoted_table_uavs.clear();
        let mut ps = synthetic_host_shader();
        ps.stage = HwStage::Ps;
        ps.promoted_table_srvs = vec![
            (0, 0, 27, 11),
            (1, 0, 10, 11),
            (2, 0, 30, 11),
            (3, 1, 3, 11),
        ];
        ps.promoted_bundle = 4;
        ps.promoted_samplers.clear();
        ps.promoted_table_uavs.clear();
        let plan = build_root_signature_plan(
            &[
                (&vs, D3D12_SHADER_VISIBILITY_VERTEX),
                (&ps, D3D12_SHADER_VISIBILITY_PIXEL),
            ],
            false,
            false,
        )
        .expect("overlapping promoted tables across stages must plan");

        let mut vs_table = false;
        let mut ps_table = false;
        for param in &plan.params {
            if param.parameter_type != D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE {
                continue;
            }
            // SAFETY: table parameters in the plan point at boxed ranges owned by
            // the plan for its lifetime.
            let range = unsafe { &*param.anonymous.descriptor_table.p_descriptor_ranges };
            if range.register_space == PROMOTED_TABLE_SRV_SPACE
                && range.range_type == D3D12_DESCRIPTOR_RANGE_TYPE_SRV
                && range.base_shader_register == 0
            {
                if range.num_descriptors == 1
                    && param.shader_visibility == D3D12_SHADER_VISIBILITY_VERTEX
                {
                    vs_table = true;
                }
                if range.num_descriptors == 4
                    && param.shader_visibility == D3D12_SHADER_VISIBILITY_PIXEL
                {
                    ps_table = true;
                }
            }
        }
        assert!(vs_table, "VS own table range at t0 missing");
        assert!(ps_table, "PS bundle range at t0..3 missing");

        let vs_binding = plan
            .layout
            .promoted_table_srvs
            .iter()
            .find(|binding| binding.table_slot == 1 && binding.entries == vec![(0, 8)])
            .expect("VS own t0 binding");
        let ps_bundle_binding = plan
            .layout
            .promoted_table_srvs
            .iter()
            .find(|binding| binding.table_slot == 1 && binding.entries == vec![(3, 3)])
            .expect("PS bundle table_slot 1 binding");
        assert_eq!(vs_binding.count, 1);
        assert_eq!(ps_bundle_binding.count, 4);
        assert_ne!(vs_binding.host_param, ps_bundle_binding.host_param);
        assert!(plan.layout.promoted_table_srvs.iter().any(|binding| {
            binding.table_slot == 0
                && binding.count == 4
                && binding.entries == vec![(0, 27), (1, 10), (2, 30)]
        }));
    }

    #[test]
    fn add_table_range_merges_same_range_flags_and_rejects_partial_overlap() {
        let mut ranges = Vec::new();
        let texture_flags = D3D12_DESCRIPTOR_RANGE_FLAG_DATA_VOLATILE;
        let buffer_flags = texture_flags
            | D3D12_DESCRIPTOR_RANGE_FLAG_DESCRIPTORS_STATIC_KEEPING_BUFFER_BOUNDS_CHECKS;
        let vs = D3D12_SHADER_VISIBILITY_VERTEX;
        let ps = D3D12_SHADER_VISIBILITY_PIXEL;
        add_table_range(&mut ranges, 0, 1, texture_flags, vs, "promoted table SRV")
            .expect("first range");
        add_table_range(&mut ranges, 0, 1, buffer_flags, vs, "promoted table SRV")
            .expect("same range with different flags must merge");
        assert_eq!(ranges.len(), 1);
        assert_eq!(ranges[0].flags, buffer_flags);
        assert!(add_table_range(&mut ranges, 0, 2, texture_flags, vs, "promoted table SRV").is_err());
        assert!(add_table_range(&mut ranges, 1, 1, texture_flags, vs, "promoted table SRV").is_ok());
        // A disjoint visibility may reuse the same registers with a different
        // shape: D3D12 resolves the overlapping tables per shader stage.
        add_table_range(&mut ranges, 0, 3, texture_flags, ps, "promoted bundle SRV")
            .expect("overlap across visibilities is allowed");
        assert_eq!(ranges.len(), 3);
        assert_eq!(ranges[2].visibility, ps);
        assert_eq!(ranges[2].count, 3);
        assert!(add_table_range(&mut ranges, 0, 1, buffer_flags, vs, "promoted table SRV").is_ok());
    }

    #[test]
    fn root_signature_plan_splits_conflicting_static_samplers_by_visibility() {
        let mut a = synthetic_host_shader();
        let mut b = synthetic_host_shader();
        a.static_samplers[0].filter = 0x55;
        b.static_samplers[0].filter = 0x15;
        let plan = build_root_signature_plan(
            &[
                (&a, D3D12_SHADER_VISIBILITY_VERTEX),
                (&b, D3D12_SHADER_VISIBILITY_PIXEL),
            ],
            false,
            false,
        )
        .expect("distinct stage visibilities split cleanly");
        assert_eq!(plan.samplers.len(), 2);
        assert_eq!(plan.samplers[0].shader_visibility, D3D12_SHADER_VISIBILITY_VERTEX);
        assert_eq!(plan.samplers[0].filter, 0x55);
        assert_eq!(plan.samplers[1].shader_visibility, D3D12_SHADER_VISIBILITY_PIXEL);
        assert_eq!(plan.samplers[1].filter, 0x15);

        let err = build_root_signature_plan(
            &[
                (&a, D3D12_SHADER_VISIBILITY_PIXEL),
                (&b, D3D12_SHADER_VISIBILITY_PIXEL),
            ],
            false,
            false,
        )
        .err()
        .expect("same-visibility conflict rejected");
        assert!(err.contains("static sampler s0"), "{err}");
    }

    #[test]
    fn compute_root_signature_has_no_graphics_flags() {
        let cs = synthetic_host_shader();
        let plan = build_root_signature_plan(
            &[(&cs, D3D12_SHADER_VISIBILITY_ALL)],
            true,
            false,
        )
        .expect("compute plan");
        assert_eq!(
            plan.flags,
            D3D12_ROOT_SIGNATURE_FLAG_CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED
                | D3D12_ROOT_SIGNATURE_FLAG_SAMPLER_HEAP_DIRECTLY_INDEXED
        );
    }

    #[test]
    fn mesh_visibility_host_root_signature_remaps_on_meshless_host() {
        let _mesh_test_guard = crate::TEST_MESH_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let host = match host() {
            Ok(host) => host,
            Err(err) => {
                eprintln!("host device unavailable: {err}");
                return;
            }
        };
        if host.probe.mesh_shader_tier != 0 {
            eprintln!("meshless root-signature remap test skipped on mesh-capable host");
            return;
        }
        let mesh = synthetic_host_shader();
        let pixel = synthetic_host_shader();
        let stages = [
            (&mesh, D3D12_SHADER_VISIBILITY_MESH),
            (&pixel, D3D12_SHADER_VISIBILITY_PIXEL),
        ];
        let root = match create_root_signature_for_stages(host, &stages, false) {
            Ok(root) => root,
            Err(err) if !host.probe.supports_sm66 && err.contains("Unsupported_bit-flag") => {
                const HEAP_FLAGS: u32 =
                    D3D12_ROOT_SIGNATURE_FLAG_CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED
                        | D3D12_ROOT_SIGNATURE_FLAG_SAMPLER_HEAP_DIRECTLY_INDEXED;
                let mut plan = build_root_signature_plan(&stages, false, false)
                    .expect("mesh graphics plan");
                plan.flags &= !HEAP_FLAGS;
                create_root_signature_from_plan(host, &plan)
                    .expect("mesh-visibility host root signature remap")
            }
            Err(err) => panic!("mesh-visibility host root signature creation failed: {err}"),
        };
        assert!(
            atole_mh::root_sig::get_rs_info(root.as_ptr() as usize).is_some(),
            "remapped host root signature must register with atole-mh"
        );
        drop(root);
    }

    #[test]
    fn host_device_and_root_signature_creation_are_tolerant() {
        let _mesh_test_guard = crate::TEST_MESH_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let host = match host() {
            Ok(host) => host,
            Err(err) => {
                eprintln!("host device unavailable: {err}");
                return;
            }
        };
        assert_ne!(host.orig_graphics_pso, 0);
        assert_ne!(host.orig_compute_pso, 0);
        assert_ne!(host.patched_vtable[SLOT_CREATE_GRAPHICS_PSO], host.orig_graphics_pso);
        assert_ne!(host.patched_vtable[SLOT_CREATE_COMPUTE_PSO], host.orig_compute_pso);

        const HEAP_FLAGS: u32 = D3D12_ROOT_SIGNATURE_FLAG_CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED
            | D3D12_ROOT_SIGNATURE_FLAG_SAMPLER_HEAP_DIRECTLY_INDEXED;
        let shader = synthetic_host_shader();
        let graphics_stages = [(&shader, D3D12_SHADER_VISIBILITY_PIXEL)];
        match create_root_signature_for_stages(host, &graphics_stages, false) {
            Ok(root) => {
                drop(root);
                let root = create_root_signature_for_stages(
                    host,
                    &[(&shader, D3D12_SHADER_VISIBILITY_ALL)],
                    true,
                )
                .expect("real compute root signature creation");
                drop(root);
            }
            Err(err) if !host.probe.supports_sm66 && err.contains("Unsupported_bit-flag") => {
                // The test harness executable does not export
                // D3D12SDKVersion/D3D12SDKPath, so it loads the OS D3D12
                // (SM 6.5) which rejects SM 6.6 dynamic-resource flags. The
                // staged Agility 1.620.2 runtime used by atole-cli reports
                // SM 6.7 on this host and accepts them. Validate the layout
                // without heap flags in this environment.
                let mut plan = build_root_signature_plan(&graphics_stages, false, false)
                    .expect("graphics plan");
                plan.flags &= !HEAP_FLAGS;
                let root = create_root_signature_from_plan(host, &plan)
                    .expect("real root signature creation without SM6.6 heap flags");
                drop(root);
                let mut plan = build_root_signature_plan(
                    &[(&shader, D3D12_SHADER_VISIBILITY_ALL)],
                    true,
                    false,
                )
                .expect("compute plan");
                plan.flags &= !HEAP_FLAGS;
                let root = create_root_signature_from_plan(host, &plan)
                    .expect("real compute root signature creation without SM6.6 heap flags");
                drop(root);
            }
            Err(err) => panic!("real root signature creation: {err}"),
        }
    }

    /// Hito 4 block 2: exercises the patched device table end-to-end on a real
    /// PC device: console list wrapper, console queue wrapper, root-signature
    /// hook registration with atole-mh and mesh command-signature registration.
    /// Tolerant: skips cleanly if no D3D12 device is available in the harness.
    #[test]
    fn real_device_mesh_bridge_hooks_wrap_console_objects() {
        let _mesh_test_guard = crate::TEST_MESH_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _layout_guard = crate::console_list::TEST_NEWER_LAYOUT_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        crate::console_list::set_newer_layout(true);
        let host = match host() {
            Ok(host) => host,
            Err(err) => {
                eprintln!("host device unavailable: {err}");
                return;
            }
        };
        assert_ne!(
            host.patched_vtable[SLOT_CREATE_ROOT_SIGNATURE],
            host.original_vtable[SLOT_CREATE_ROOT_SIGNATURE]
        );
        assert_ne!(
            host.patched_vtable[SLOT_CREATE_COMMAND_SIGNATURE],
            host.original_vtable[SLOT_CREATE_COMMAND_SIGNATURE]
        );
        assert_ne!(
            host.patched_vtable[SLOT_CREATE_PIPELINE_STATE_CONSOLE],
            0
        );
        let dev = host.device.as_ptr() as *mut c_void;

        // Allocator through original slot 9 (unhooked PC method).
        let create_allocator: unsafe extern "system" fn(
            *mut c_void,
            u32,
            *const GUID,
            *mut *mut c_void,
        ) -> HRESULT = unsafe { std::mem::transmute(host.original_vtable[9]) };
        let mut allocator = ptr::null_mut();
        let hr = unsafe {
            create_allocator(
                dev,
                0,
                &mh_d3d12_raw::guids::IID_ID3D12_COMMAND_ALLOCATOR,
                &mut allocator,
            )
        };
        if hr < 0 || allocator.is_null() {
            eprintln!(
                "CreateCommandAllocator unavailable hr=0x{:08x}; skipping",
                hr as u32
            );
            return;
        }

        // Patched slot 73: console list under the console List6 IID.
        let create_list_x: unsafe extern "system" fn(
            *mut c_void,
            *const ConsoleListDesc,
            *mut c_void,
            *mut c_void,
            *const GUID,
            *mut *mut c_void,
        ) -> HRESULT = unsafe { std::mem::transmute(host.patched_vtable[SLOT_CREATE_COMMAND_LIST_X]) };
        let desc = ConsoleListDesc {
            kind: 0,
            flags: 0,
            nodes: 0,
            barrier_batch: 0,
        };
        let mut list = ptr::null_mut();
        let hr = unsafe {
            create_list_x(
                dev,
                &desc,
                allocator,
                ptr::null_mut(),
                &console_list::CONSOLE_IID_GRAPHICS_COMMAND_LIST6,
                &mut list,
            )
        };
        assert!(
            hr >= 0 && !list.is_null(),
            "console list create failed hr=0x{:08x}",
            hr as u32
        );
        assert!(console_list::is_console_list(list));
        // SAFETY: `list` is a live console wrapper just created above.
        assert!(!unsafe { console_list::resolve_pc_list(list) }.is_null());
        let release_list: unsafe extern "system" fn(*mut c_void) -> u32 = unsafe {
            let vtbl = *(list as *const *const usize);
            std::mem::transmute(*vtbl.add(2))
        };
        assert_eq!(unsafe { release_list(list) }, 0);
        assert!(!console_list::is_console_list(list));

        // Patched slot 48: console queue wrapper under the PC queue IID.
        #[repr(C)]
        struct QueueDescX {
            kind: u32,
            flags: u32,
            engine_or_pipe: u32,
            queue: u32,
        }
        let create_queue_x: unsafe extern "system" fn(
            *mut c_void,
            *const QueueDescX,
            *const GUID,
            *mut *mut c_void,
        ) -> HRESULT =
            unsafe { std::mem::transmute(host.patched_vtable[SLOT_CREATE_COMMAND_QUEUE_X]) };
        let qd = QueueDescX {
            kind: 0,
            flags: 0,
            engine_or_pipe: 0,
            queue: 0,
        };
        let mut queue = ptr::null_mut();
        let hr = unsafe {
            create_queue_x(
                dev,
                &qd,
                &mh_d3d12_raw::guids::IID_ID3D12_COMMAND_QUEUE,
                &mut queue,
            )
        };
        assert!(
            hr >= 0 && !queue.is_null(),
            "console queue create failed hr=0x{:08x}",
            hr as u32
        );
        assert!(console_queue::is_console_queue(queue));
        let release_queue: unsafe extern "system" fn(*mut c_void) -> u32 = unsafe {
            let vtbl = *(queue as *const *const usize);
            std::mem::transmute(*vtbl.add(2))
        };
        assert_eq!(unsafe { release_queue(queue) }, 0);
        assert!(!console_queue::is_console_queue(queue));

        // Patched slot 16: root signature registration via atole-mh.
        let serialize = match host.real_d3d12.serialize_versioned_root_signature {
            Some(f) => f,
            None => {
                eprintln!("D3D12SerializeVersionedRootSignature unavailable; skipping root sig");
                return;
            }
        };
        let consts = RootConstants {
            shader_register: 0,
            register_space: 0,
            num_32bit_values: 4,
        };
        let param = RootParameter1 {
            parameter_type: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
            anonymous: RootParameterUnion { constants: consts },
            shader_visibility: D3D12_SHADER_VISIBILITY_ALL,
        };
        let rs_desc = VersionedRootSignatureDesc {
            version: D3D_ROOT_SIGNATURE_VERSION_1_1,
            desc_1_1: RootSignatureDesc1 {
                num_parameters: 1,
                p_parameters: &param,
                num_static_samplers: 0,
                p_static_samplers: ptr::null(),
                flags: 0,
            },
        };
        let mut blob: *mut ID3DBlob = ptr::null_mut();
        let mut error_blob: *mut ID3DBlob = ptr::null_mut();
        let hr = unsafe {
            serialize(
                (&rs_desc as *const VersionedRootSignatureDesc).cast::<c_void>(),
                &mut blob,
                &mut error_blob,
            )
        };
        assert!(hr >= 0 && !blob.is_null(), "serialize rs hr=0x{:08x}", hr as u32);
        if !error_blob.is_null() {
            drop(unsafe { ComPtr::<ID3DBlob>::from_raw(error_blob) });
        }
        let blob_com = unsafe { ComPtr::<ID3DBlob>::from_raw(blob) }.expect("blob");
        let (blob_ptr, blob_len) = blob_bytes(&blob_com);
        let create_rs: unsafe extern "system" fn(
            *mut c_void,
            u32,
            *const c_void,
            usize,
            *const GUID,
            *mut *mut c_void,
        ) -> HRESULT =
            unsafe { std::mem::transmute(host.patched_vtable[SLOT_CREATE_ROOT_SIGNATURE]) };
        let mut rs_ptr = ptr::null_mut();
        let hr = unsafe {
            create_rs(
                dev,
                0,
                blob_ptr.cast::<c_void>(),
                blob_len,
                &IID_ID3D12_ROOT_SIGNATURE,
                &mut rs_ptr,
            )
        };
        assert!(hr >= 0 && !rs_ptr.is_null(), "hooked rs create hr=0x{:08x}", hr as u32);
        assert!(
            atole_mh::root_sig::get_rs_info(rs_ptr as usize).is_some(),
            "hooked CreateRootSignature must register with atole-mh"
        );
        let release_rs: unsafe extern "system" fn(*mut c_void) -> u32 = unsafe {
            let vtbl = *(rs_ptr as *const *const usize);
            std::mem::transmute(*vtbl.add(2))
        };
        let _ = unsafe { release_rs(rs_ptr) };

        // Patched slot 41: mesh command signature (DISPATCH_MESH -> DISPATCH
        // stand-in retry on Tier-0 hosts).
        let arg = mh_d3d12_raw::types::D3D12IndirectArgumentDesc {
            typ: mh_d3d12_raw::types::D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH_MESH,
            data: unsafe { std::mem::zeroed() },
        };
        let cs_desc = D3D12CommandSignatureDesc {
            byte_stride: 16,
            num_argument_descs: 1,
            p_argument_descs: &arg,
            node_mask: 0,
        };
        let create_sig: unsafe extern "system" fn(
            *mut c_void,
            *const D3D12CommandSignatureDesc,
            *mut c_void,
            *const GUID,
            *mut *mut c_void,
        ) -> HRESULT =
            unsafe { std::mem::transmute(host.patched_vtable[SLOT_CREATE_COMMAND_SIGNATURE]) };
        let mut sig_ptr = ptr::null_mut();
        let hr = unsafe {
            create_sig(
                dev,
                &cs_desc,
                ptr::null_mut(),
                &mh_d3d12_raw::guids::IID_ID3D12_COMMAND_SIGNATURE,
                &mut sig_ptr,
            )
        };
        assert!(
            hr >= 0 && !sig_ptr.is_null(),
            "hooked mesh command signature hr=0x{:08x}",
            hr as u32
        );
        assert!(atole_mh::is_mesh_command_signature(sig_ptr));
        let release_sig: unsafe extern "system" fn(*mut c_void) -> u32 = unsafe {
            let vtbl = *(sig_ptr as *const *const usize);
            std::mem::transmute(*vtbl.add(2))
        };
        let _ = unsafe { release_sig(sig_ptr) };

        // Release the test allocator reference.
        let release_alloc: unsafe extern "system" fn(*mut c_void) -> u32 = unsafe {
            let vtbl = *(allocator as *const *const usize);
            std::mem::transmute(*vtbl.add(2))
        };
        let _ = unsafe { release_alloc(allocator) };
    }

    #[test]
    fn barrier_layouts_map_to_pc_legacy_states() {
        assert_eq!(barrier_layout_to_state(0xffff_ffff), 0);
        assert_eq!(barrier_layout_to_state(0), 0);
        assert_eq!(barrier_layout_to_state(1), 0);
        assert_eq!(barrier_layout_to_state(2), 0x4);
        assert_eq!(barrier_layout_to_state(3), 0x8);
        assert_eq!(barrier_layout_to_state(4), 0x10);
        assert_eq!(barrier_layout_to_state(5), 0x20);
        assert_eq!(barrier_layout_to_state(6), 0x80);
        assert_eq!(barrier_layout_to_state(7), 0x800);
        assert_eq!(barrier_layout_to_state(8), 0x400);
        assert_eq!(barrier_layout_to_state(99), 0);
    }

    #[test]
    fn raw_buffer_srv_desc_uses_pc_padding_num_elements_and_raw_flag() {
        let one = raw_buffer_srv_desc(39, 1);
        assert_eq!(one, NULL_SRV_DESC.0);
        let many = raw_buffer_srv_desc(39, 12345);
        assert_eq!(many[0], 39);
        assert_eq!(many[1], 1);
        assert_eq!(many[2], 0x1688);
        assert_eq!(many[3], 0);
        assert_eq!(many[4], 0);
        assert_eq!(many[5], 0);
        assert_eq!(many[6], 12345);
        assert_eq!(many[7], 0);
        assert_eq!(many[8], 1);
        assert_eq!(many[9], 0);
    }

    #[test]
    fn console_topology_types_map_to_pc_triangle_and_rewrite_subobjects() {
        for value in 0..=4u32 {
            assert_eq!(map_console_primitive_topology_type(value), value);
        }
        assert_eq!(map_console_primitive_topology_type(19), 3);
        assert_eq!(map_console_primitive_topology_type(32), 3);
        assert_eq!(map_console_primitive_topology_type(77), 3);

        let mut sub = [14u32, 19]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect::<Vec<u8>>();
        assert!(rewrite_console_topology_subobject(&mut sub));
        assert_eq!(u32::from_le_bytes(sub[0..4].try_into().unwrap()), 14);
        assert_eq!(u32::from_le_bytes(sub[4..8].try_into().unwrap()), 3);

        let mut quad = [14u32, 32]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect::<Vec<u8>>();
        assert!(rewrite_console_topology_subobject(&mut quad));
        assert_eq!(u32::from_le_bytes(quad[4..8].try_into().unwrap()), 3);

        let mut already_pc = [14u32, 4]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect::<Vec<u8>>();
        assert!(!rewrite_console_topology_subobject(&mut already_pc));
        assert_eq!(u32::from_le_bytes(already_pc[4..8].try_into().unwrap()), 4);

        let mut short = [0u8; 4];
        assert!(!rewrite_console_topology_subobject(&mut short));

        // Legacy graphics PSO field offset matches the PC SDK layout (572).
        // SAFETY: `GraphicsPipelineStateDesc` is a plain C struct of pointers,
        // integers and a byte array; all-zero is a valid bit pattern.
        let mut desc: GraphicsPipelineStateDesc = unsafe { std::mem::zeroed() };
        set_graphics_pso_topology_type(&mut desc, 19);
        assert_eq!(graphics_pso_topology_type(&desc), 19);
        // SAFETY: reading the same live struct through its byte representation.
        let raw = unsafe {
            std::slice::from_raw_parts(
                (&desc as *const GraphicsPipelineStateDesc).cast::<u8>(),
                size_of::<GraphicsPipelineStateDesc>(),
            )
        };
        assert_eq!(
            u32::from_le_bytes(
                raw[GRAPHICS_PIPELINE_STATE_TOPOLOGY_TYPE_OFFSET..][..4]
                    .try_into()
                    .unwrap()
            ),
            19
        );
        let mapped = map_console_primitive_topology_type_logged(19);
        assert_eq!(mapped, 3);
        set_graphics_pso_topology_type(&mut desc, mapped);
        assert_eq!(graphics_pso_topology_type(&desc), 3);
    }

    #[test]
    fn rect_list_gs_skips_non_rect_or_existing_gs() {
        assert!(build_rect_list_gs_if_needed(3, false, Some(&[1, 2, 3]), None).is_none());
        assert!(build_rect_list_gs_if_needed(19, true, Some(&[1, 2, 3]), None).is_none());
        assert!(build_rect_list_gs_if_needed(19, false, None, None).is_none());
    }

    #[test]
    fn console_format_codes_remap_in_pso_stream_and_legacy_desc() {
        let mut rt = [15u32, 118, 119, 120, 10, 0, 0, 0, 0, 4]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect::<Vec<u8>>();
        assert!(rewrite_console_format_subobject(&mut rt));
        let words: Vec<u32> = rt
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| u32::from_le_bytes(*c))
            .collect();
        assert_eq!(words, vec![15, 45, 46, 47, 10, 0, 0, 0, 0, 4]);

        let mut ds = [16u32, 118]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect::<Vec<u8>>();
        assert!(rewrite_console_format_subobject(&mut ds));
        assert_eq!(u32::from_le_bytes(ds[4..8].try_into().unwrap()), 45);

        let mut unchanged = [16u32, 20]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect::<Vec<u8>>();
        assert!(!rewrite_console_format_subobject(&mut unchanged));
        assert_eq!(
            u32::from_le_bytes(unchanged[4..8].try_into().unwrap()),
            20
        );

        // SAFETY: `GraphicsPipelineStateDesc` is a plain C struct of pointers,
        // integers and a byte array; all-zero is a valid bit pattern.
        let mut desc: GraphicsPipelineStateDesc = unsafe { std::mem::zeroed() };
        let rtv = 580usize;
        let dsv = 612usize;
        // SAFETY: the offsets are inside the 656-byte plain struct and are
        // 4-byte aligned for u32 writes.
        unsafe {
            let base = (&mut desc as *mut GraphicsPipelineStateDesc).cast::<u8>();
            for (index, format) in [118u32, 119, 120, 10].into_iter().enumerate() {
                std::ptr::write_unaligned(base.add(rtv + index * 4).cast::<u32>(), format);
            }
            std::ptr::write_unaligned(base.add(dsv).cast::<u32>(), 118);
            rewrite_graphics_pso_formats(&mut desc);
            for (index, format) in [45u32, 46, 47, 10].into_iter().enumerate() {
                assert_eq!(
                    std::ptr::read_unaligned(base.add(rtv + index * 4).cast::<u32>()),
                    format
                );
            }
            assert_eq!(std::ptr::read_unaligned(base.add(dsv).cast::<u32>()), 45);
        }
    }

    #[test]
    fn console_resource_heap_choice_prefers_upload_only_for_flag_free_mappable_resources() {
        let texture = || mh_d3d12_raw::types::D3D12ResourceDesc {
            dimension: RESOURCE_DIMENSION_TEXTURE2D,
            width: 2048,
            height: 2048,
            depth_or_array_size: 1,
            mip_levels: 1,
            format: 65,
            layout: 0,
            flags: 0,
            ..Default::default()
        };
        let mut upload = texture();
        assert_eq!(
            choose_console_resource_heap(&mut upload, mh_d3d12_raw::types::D3D12_HEAP_TYPE_DEFAULT),
            ConsoleHeapChoice::CustomUma
        );
        assert_eq!(
            upload.layout, TEXTURE_LAYOUT_UNKNOWN,
            "PC forbids ROW_MAJOR textures without cross-adapter sharing"
        );

        for flags in [0x1u32, 0x2, 0x4, 0x1 | 0x4] {
            let mut rt = texture();
            rt.flags = flags;
            assert_eq!(
                choose_console_resource_heap(&mut rt, mh_d3d12_raw::types::D3D12_HEAP_TYPE_DEFAULT),
                ConsoleHeapChoice::Default,
                "flags 0x{flags:x} must stay on the default heap"
            );
            assert_eq!(rt.layout, 0);
        }

        // Depth/stencil resources carry flags and must stay default; non-2D
        // textures and non-default requested heaps also stay unchanged.
        let mut depth = texture();
        depth.flags = mh_d3d12_raw::types::D3D12_RESOURCE_FLAG_NONE | 0x2;
        assert_eq!(
            choose_console_resource_heap(&mut depth, mh_d3d12_raw::types::D3D12_HEAP_TYPE_DEFAULT),
            ConsoleHeapChoice::Default
        );

        let mut texture3d = texture();
        texture3d.dimension = 4;
        assert_eq!(
            choose_console_resource_heap(
                &mut texture3d,
                mh_d3d12_raw::types::D3D12_HEAP_TYPE_DEFAULT
            ),
            ConsoleHeapChoice::Default
        );

        let mut already_upload = texture();
        assert_eq!(
            choose_console_resource_heap(
                &mut already_upload,
                mh_d3d12_raw::types::D3D12_HEAP_TYPE_UPLOAD
            ),
            ConsoleHeapChoice::Default
        );
        assert_eq!(already_upload.layout, 0);

        let mut buffer = texture();
        buffer.dimension = mh_d3d12_raw::types::D3D12_RESOURCE_DIMENSION_BUFFER;
        buffer.layout = 0;
        assert_eq!(
            choose_console_resource_heap(&mut buffer, mh_d3d12_raw::types::D3D12_HEAP_TYPE_DEFAULT),
            ConsoleHeapChoice::Upload
        );
        assert_eq!(
            buffer.layout,
            mh_d3d12_raw::types::D3D12_TEXTURE_LAYOUT_ROW_MAJOR
        );

        // Console-only flags are stripped by sanitize before heap selection.
        let mut console_texture = texture();
        console_texture.flags = 0x30_0000;
        console_texture.layout = 0x100;
        sanitize_resource_desc(&mut console_texture);
        assert_eq!(console_texture.flags, 0);
        assert_eq!(console_texture.layout, 0);
        assert_eq!(
            choose_console_resource_heap(
                &mut console_texture,
                mh_d3d12_raw::types::D3D12_HEAP_TYPE_DEFAULT
            ),
            ConsoleHeapChoice::CustomUma
        );
        assert_eq!(console_texture.layout, TEXTURE_LAYOUT_UNKNOWN);
    }

    #[test]
    fn create_at_address_always_uses_default_local_heap() {
        let mut buffer = mh_d3d12_raw::types::D3D12ResourceDesc {
            dimension: mh_d3d12_raw::types::D3D12_RESOURCE_DIMENSION_BUFFER,
            width: 4096,
            height: 1,
            depth_or_array_size: 1,
            mip_levels: 1,
            format: 0,
            layout: 0,
            flags: 0,
            ..Default::default()
        };
        assert_eq!(
            choose_console_resource_heap_for_origin(
                &mut buffer,
                mh_d3d12_raw::types::D3D12_HEAP_TYPE_DEFAULT,
                mh_d3d12_raw::types::D3D12_RESOURCE_STATE_COMMON,
                ConsoleResourceOrigin::CreateAtAddress { linear_texture: false },
            ),
            ConsoleHeapChoice::Default
        );
        let mut tex2d = mh_d3d12_raw::types::D3D12ResourceDesc {
            dimension: RESOURCE_DIMENSION_TEXTURE2D,
            width: 1024,
            height: 1024,
            depth_or_array_size: 1,
            mip_levels: 1,
            format: 28,
            layout: 0,
            flags: 0,
            ..Default::default()
        };
        assert_eq!(
            choose_console_resource_heap_for_origin(
                &mut tex2d,
                mh_d3d12_raw::types::D3D12_HEAP_TYPE_DEFAULT,
                mh_d3d12_raw::types::D3D12_RESOURCE_STATE_COMMON,
                ConsoleResourceOrigin::CreateAtAddress { linear_texture: false },
            ),
            ConsoleHeapChoice::Default
        );
        let mut linear_tex = mh_d3d12_raw::types::D3D12ResourceDesc {
            dimension: RESOURCE_DIMENSION_TEXTURE2D,
            width: 256,
            height: 256,
            depth_or_array_size: 1,
            mip_levels: 1,
            format: 41,
            layout: 0,
            flags: 0,
            ..Default::default()
        };
        assert_eq!(
            choose_console_resource_heap_for_origin(
                &mut linear_tex,
                mh_d3d12_raw::types::D3D12_HEAP_TYPE_DEFAULT,
                mh_d3d12_raw::types::D3D12_RESOURCE_STATE_COMMON,
                ConsoleResourceOrigin::CreateAtAddress { linear_texture: true },
            ),
            ConsoleHeapChoice::CustomUma
        );
        let mut linear_rt = linear_tex;
        linear_rt.flags = D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET;
        assert_eq!(
            choose_console_resource_heap_for_origin(
                &mut linear_rt,
                mh_d3d12_raw::types::D3D12_HEAP_TYPE_DEFAULT,
                mh_d3d12_raw::types::D3D12_RESOURCE_STATE_COMMON,
                ConsoleResourceOrigin::CreateAtAddress { linear_texture: true },
            ),
            ConsoleHeapChoice::Default
        );
        let mut copy_dest_buf = buffer;
        assert_eq!(
            choose_console_resource_heap_for_origin(
                &mut copy_dest_buf,
                mh_d3d12_raw::types::D3D12_HEAP_TYPE_DEFAULT,
                0x400, // D3D12_RESOURCE_STATE_COPY_DEST
                ConsoleResourceOrigin::Committed,
            ),
            ConsoleHeapChoice::Default
        );
        let mut vb_buf = buffer;
        assert_eq!(
            choose_console_resource_heap_for_origin(
                &mut vb_buf,
                mh_d3d12_raw::types::D3D12_HEAP_TYPE_DEFAULT,
                0x1, // D3D12_RESOURCE_STATE_VERTEX_AND_CONSTANT_BUFFER
                ConsoleResourceOrigin::Committed,
            ),
            ConsoleHeapChoice::Default
        );
        let mut non_common_tex = tex2d;
        assert_eq!(
            choose_console_resource_heap_for_origin(
                &mut non_common_tex,
                mh_d3d12_raw::types::D3D12_HEAP_TYPE_DEFAULT,
                0x4, // D3D12_RESOURCE_STATE_RENDER_TARGET
                ConsoleResourceOrigin::Committed,
            ),
            ConsoleHeapChoice::Default
        );
    }

    #[test]
    fn target_format_and_view_compatibility_stand_ins() {
        let all_refused = [true, true, true];
        assert_eq!(target_format_with_refused(86, all_refused), 28);
        assert_eq!(target_format_with_refused(115, all_refused), 28);
        assert_eq!(target_format_with_refused(67, all_refused), 10);
        assert_eq!(target_format_with_refused(28, all_refused), 28);
        assert_eq!(target_format_with_refused(67, [false, false, false]), 67);
        assert_eq!(std::mem::size_of::<D3D12FeatureDataFormatSupport>(), 12);
        assert_eq!(std::mem::size_of::<AlignedClearValue>(), 20);

        // UAV rejected if resource lacks ALLOW_UNORDERED_ACCESS or is typed depth.
        assert_eq!(
            uav_resource_compatible(0, 28, 28, all_refused),
            (false, 28)
        );
        assert_eq!(
            uav_resource_compatible(D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, 45, 45, all_refused),
            (false, 45)
        );
        // UAV on stand-in R16G16B16A16_FLOAT target requested as R9G9B9E5 rewrites to 10.
        assert_eq!(
            uav_resource_compatible(D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, 10, 67, all_refused),
            (true, 10)
        );
        // SRV rejected if DENY_SHADER_RESOURCE; rewritten if targeting stand-in.
        assert_eq!(
            srv_resource_compatible(D3D12_RESOURCE_FLAG_DENY_SHADER_RESOURCE, 28, 28, all_refused),
            (false, 28)
        );
        assert_eq!(
            srv_resource_compatible(0, 10, 67, all_refused),
            (true, 10)
        );
        // Console allows a view of any format on a placed texture; the PC
        // host removes the device for a view in another format family (the
        // observed BC7 view on a BC5 texture) and uses the typed resource's
        // own format for a same-family cast.
        assert_eq!(
            srv_resource_compatible(0, 83, 98, all_refused),
            (false, 98)
        );
        assert_eq!(
            srv_resource_compatible(0, 28, 29, all_refused),
            (true, 28)
        );
        assert_eq!(
            srv_resource_compatible(0, 27, 28, all_refused),
            (true, 28)
        );
        // Buffer resources have no format word: their views keep the element
        // format instead of being judged by the texture family rules.
        assert_eq!(srv_resource_compatible(0, 0, 57, all_refused), (true, 57));
        assert_eq!(
            uav_resource_compatible(D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, 0, 42, all_refused),
            (true, 42)
        );
        // Typed depth resources accept no shader view; host copies are made
        // typeless so depth views reach the PC host with the title's format.
        assert_eq!(srv_resource_compatible(0, 44, 45, all_refused), (true, 45));
        assert_eq!(srv_resource_compatible(0, 44, 98, all_refused), (false, 98));
        assert_eq!(srv_resource_compatible(0, 45, 45, all_refused), (false, 45));
        assert_eq!(
            uav_resource_compatible(
                D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                39,
                41,
                all_refused
            ),
            (true, 41)
        );
        // PC has no sRGB unordered access: the view is written as the linear
        // twin (resource is a typeless sRGB family texture, or a buffer).
        assert_eq!(
            uav_resource_compatible(
                D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                27,
                29,
                all_refused
            ),
            (true, 28)
        );
        assert_eq!(
            uav_resource_compatible(
                D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                0,
                29,
                all_refused
            ),
            (true, 28)
        );
    }

    #[test]
    fn sanitize_makes_shader_readable_depth_resources_typeless() {
        let depth = |format, flags| mh_d3d12_raw::types::D3D12ResourceDesc {
            dimension: RESOURCE_DIMENSION_TEXTURE2D,
            width: 1024,
            height: 1024,
            depth_or_array_size: 1,
            mip_levels: 1,
            format,
            layout: 0,
            flags,
            ..Default::default()
        };
        // Console depth/stencil 118 stands in as D24_UNORM_S8_UINT (45); the
        // host copy is R24G8_TYPELESS (44) so typed views can cast.
        let mut d = depth(118, 0x2);
        sanitize_resource_desc(&mut d);
        assert_eq!(d.format, 44);
        assert_eq!(d.flags, 0x2);
        // With shader access denied the resource keeps the typed format.
        let mut d = depth(118, 0x2 | D3D12_RESOURCE_FLAG_DENY_SHADER_RESOURCE);
        sanitize_resource_desc(&mut d);
        assert_eq!(d.format, 45);
        let mut d = depth(40, 0x2);
        sanitize_resource_desc(&mut d);
        assert_eq!(d.format, 39);
        let mut d = depth(55, 0x2);
        sanitize_resource_desc(&mut d);
        assert_eq!(d.format, 53);
        // Non-depth formats are untouched.
        let mut d = depth(28, 0x1);
        sanitize_resource_desc(&mut d);
        assert_eq!(d.format, 28);
        // An sRGB unordered-access resource becomes its typeless family head;
        // without unordered access it stays sRGB.
        let mut d = depth(29, 0x4);
        sanitize_resource_desc(&mut d);
        assert_eq!(d.format, 27);
        let mut d = depth(29, 0x1);
        sanitize_resource_desc(&mut d);
        assert_eq!(d.format, 29);
    }

    #[test]
    fn title_va_mapped_resource_returns_backing_address_and_cleans_up() {
        unsafe extern "system" fn mock_release(_this: *mut c_void) -> u32 {
            0
        }
        let mut backing = vec![0u8; 256];
        let backing_addr = backing.as_mut_ptr() as u64;
        let mut vtbl = [0usize; RESOURCE_VTABLE_SLOTS];
        vtbl[2] = mock_release as *const () as usize;

        #[repr(C)]
        struct MockResource {
            vtbl: *const usize,
        }
        let mut res = MockResource {
            vtbl: vtbl.as_ptr(),
        };
        let res_ptr = (&mut res as *mut MockResource).cast::<c_void>();
        // SAFETY: `res` has a valid `RESOURCE_VTABLE_SLOTS` mock vtable.
        unsafe { wrap_title_va_mapped_resource(res_ptr, backing_addr, 256, RESOURCE_DIMENSION_TEXTURE2D, false) };

        let mut mapped: *mut c_void = ptr::null_mut();
        // SAFETY: patched slot 8 is `title_va_resource_map`.
        let hr = unsafe {
            let map_fn: unsafe extern "system" fn(
                *mut c_void,
                u32,
                *const c_void,
                *mut *mut c_void,
            ) -> HRESULT = std::mem::transmute(*res.vtbl.add(8));
            map_fn(res_ptr, 0, ptr::null(), &mut mapped)
        };
        assert_eq!(hr, windows_sys::Win32::Foundation::S_OK);
        assert_eq!(mapped as u64, backing_addr);

        // SAFETY: patched slot 2 is `title_va_resource_release`.
        let rem = unsafe {
            let rel_fn: unsafe extern "system" fn(*mut c_void) -> u32 =
                std::mem::transmute(*res.vtbl.add(2));
            rel_fn(res_ptr)
        };
        assert_eq!(rem, 0);
        let still_tracked = title_va_mapped_resources()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&(res_ptr as usize));
        assert!(!still_tracked);
    }

    #[test]
    fn title_va_mapped_resource_preserves_original_get_gpu_va() {
        unsafe extern "system" fn mock_release(_this: *mut c_void) -> u32 {
            0
        }
        unsafe extern "system" fn mock_get_gpu_va(_this: *mut c_void) -> u64 {
            0xDEAD_BEEF_0000
        }
        #[repr(C)]
        struct MockResource {
            vtbl: *const usize,
        }
        let mut vtbl = [0usize; RESOURCE_VTABLE_SLOTS];
        vtbl[2] = mock_release as *const () as usize;
        vtbl[11] = mock_get_gpu_va as *const () as usize;

        let mut backing = vec![0u8; 256];
        let backing_addr = backing.as_mut_ptr() as u64;

        // 1. Tiled texture outside the pager windows keeps the host
        // GetGPUVirtualAddress (0 on PC for textures).
        let mut tiled_tex = MockResource {
            vtbl: vtbl.as_ptr(),
        };
        let tiled_tex_ptr = (&mut tiled_tex as *mut MockResource).cast::<c_void>();
        // SAFETY: `tiled_tex` has a valid `RESOURCE_VTABLE_SLOTS` mock vtable.
        unsafe {
            wrap_title_va_mapped_resource(
                tiled_tex_ptr,
                backing_addr,
                256,
                RESOURCE_DIMENSION_TEXTURE2D,
                false,
            )
        };
        let tiled_va = unsafe {
            let get_va_fn: unsafe extern "system" fn(*mut c_void) -> u64 =
                std::mem::transmute(*tiled_tex.vtbl.add(11));
            get_va_fn(tiled_tex_ptr)
        };
        if !title_va_in_pager_window(backing_addr) {
            assert_eq!(tiled_va, 0xDEAD_BEEF_0000);
        }
        unsafe {
            let rel_fn: unsafe extern "system" fn(*mut c_void) -> u32 =
                std::mem::transmute(*tiled_tex.vtbl.add(2));
            assert_eq!(rel_fn(tiled_tex_ptr), 0);
        }

        // 2. Linear texture (`linear_texture = true`) returns title backing VA.
        let mut linear_tex = MockResource {
            vtbl: vtbl.as_ptr(),
        };
        let linear_tex_ptr = (&mut linear_tex as *mut MockResource).cast::<c_void>();
        // SAFETY: `linear_tex` has a valid `RESOURCE_VTABLE_SLOTS` mock vtable.
        unsafe {
            wrap_title_va_mapped_resource(
                linear_tex_ptr,
                backing_addr,
                256,
                RESOURCE_DIMENSION_TEXTURE2D,
                true,
            )
        };
        let linear_va = unsafe {
            let get_va_fn: unsafe extern "system" fn(*mut c_void) -> u64 =
                std::mem::transmute(*linear_tex.vtbl.add(11));
            get_va_fn(linear_tex_ptr)
        };
        assert_eq!(linear_va, backing_addr);
        unsafe {
            let rel_fn: unsafe extern "system" fn(*mut c_void) -> u32 =
                std::mem::transmute(*linear_tex.vtbl.add(2));
            assert_eq!(rel_fn(linear_tex_ptr), 0);
        }

        // 3. Buffer (`linear_texture = true`, `BUFFER`) forwards to orig_get_gpu_va.
        let mut buf = MockResource {
            vtbl: vtbl.as_ptr(),
        };
        let buf_ptr = (&mut buf as *mut MockResource).cast::<c_void>();
        // SAFETY: `buf` has a valid `RESOURCE_VTABLE_SLOTS` mock vtable.
        unsafe {
            wrap_title_va_mapped_resource(
                buf_ptr,
                backing_addr,
                256,
                mh_d3d12_raw::types::D3D12_RESOURCE_DIMENSION_BUFFER,
                true,
            )
        };
        let buf_va = unsafe {
            let get_va_fn: unsafe extern "system" fn(*mut c_void) -> u64 =
                std::mem::transmute(*buf.vtbl.add(11));
            get_va_fn(buf_ptr)
        };
        assert_eq!(buf_va, 0xDEAD_BEEF_0000);
        unsafe {
            let rel_fn: unsafe extern "system" fn(*mut c_void) -> u32 =
                std::mem::transmute(*buf.vtbl.add(2));
            assert_eq!(rel_fn(buf_ptr), 0);
        }
    }

    #[test]
    fn mapped_texture_layout_aligns_row_pitch_to_256_for_bink_planes() {
        let desc = mh_d3d12_raw::types::D3D12ResourceDesc {
            dimension: RESOURCE_DIMENSION_TEXTURE2D,
            alignment: 0,
            width: 1920,
            height: 1080,
            depth_or_array_size: 1,
            mip_levels: 1,
            format: 61, // DXGI_FORMAT_R8_UNORM
            sample_desc: mh_d3d12_raw::types::DxgiSampleDesc { count: 1, quality: 0 },
            layout: 0,
            flags: 0,
        };
        let (row_pitch, depth_pitch, total) = mapped_texture_layout(&desc).expect("valid 1080p R8 layout");
        assert_eq!(row_pitch, 2048); // 0x800
        assert_eq!(depth_pitch, 2048 * 1080);
        assert!(total >= 2048 * 1080);
        assert_eq!(total % 4096, 0);
    }

    #[test]
    fn mapped_texture_get_gpu_va_returns_title_va_or_bounded_shadow() {
        unsafe extern "system" fn mock_release(_this: *mut c_void) -> u32 {
            0
        }
        unsafe extern "system" fn mock_get_gpu_va(_this: *mut c_void) -> u64 {
            0
        }
        #[repr(C)]
        struct MockResource {
            vtbl: *const usize,
        }
        let mut vtbl = [0usize; RESOURCE_VTABLE_SLOTS];
        vtbl[2] = mock_release as *const () as usize;
        vtbl[11] = mock_get_gpu_va as *const () as usize;

        let desc = mh_d3d12_raw::types::D3D12ResourceDesc {
            dimension: RESOURCE_DIMENSION_TEXTURE2D,
            alignment: 0,
            width: 8,
            height: 8,
            depth_or_array_size: 1,
            mip_levels: 1,
            format: 41,
            sample_desc: mh_d3d12_raw::types::DxgiSampleDesc {
                count: 1,
                quality: 0,
            },
            layout: 0,
            flags: 0,
        };
        let expected_bytes = mapped_texture_layout(&desc).expect("valid layout").2;

        // Case 1: explicit title_va != 0 returns title_va without allocating shadow.
        let mut tex_with_va = MockResource {
            vtbl: vtbl.as_ptr(),
        };
        let tex_with_va_ptr = (&mut tex_with_va as *mut MockResource).cast::<c_void>();
        let title_va = 0x1_0000_2000u64;
        // SAFETY: `tex_with_va` has a valid `RESOURCE_VTABLE_SLOTS` mock vtable.
        unsafe { wrap_mapped_texture(tex_with_va_ptr, &desc, title_va) };
        let got_va = unsafe {
            let get_va_fn: unsafe extern "system" fn(*mut c_void) -> u64 =
                std::mem::transmute(*tex_with_va.vtbl.add(11));
            get_va_fn(tex_with_va_ptr)
        };
        assert_eq!(got_va, title_va);
        unsafe {
            let rel_fn: unsafe extern "system" fn(*mut c_void) -> u32 =
                std::mem::transmute(*tex_with_va.vtbl.add(2));
            assert_eq!(rel_fn(tex_with_va_ptr), 0);
        }

        // Case 2: title_va == 0 allocates a writable bounded shadow buffer freed on Release.
        let before_bytes = MAPPED_SHADOW_BYTES.load(Ordering::Relaxed);
        let mut tex_shadow = MockResource {
            vtbl: vtbl.as_ptr(),
        };
        let tex_shadow_ptr = (&mut tex_shadow as *mut MockResource).cast::<c_void>();
        // SAFETY: `tex_shadow` has a valid `RESOURCE_VTABLE_SLOTS` mock vtable.
        unsafe { wrap_mapped_texture(tex_shadow_ptr, &desc, 0) };
        let shadow_addr = unsafe {
            let get_va_fn: unsafe extern "system" fn(*mut c_void) -> u64 =
                std::mem::transmute(*tex_shadow.vtbl.add(11));
            get_va_fn(tex_shadow_ptr)
        };
        assert_ne!(shadow_addr, 0);
        assert!(MAPPED_SHADOW_BYTES.load(Ordering::Relaxed) >= before_bytes + expected_bytes);
        // SAFETY: `shadow_addr` points to the entry's writable `expected_bytes` shadow buffer.
        unsafe { ptr::write_bytes(shadow_addr as *mut u8, 0xAB, expected_bytes) };
        unsafe {
            let rel_fn: unsafe extern "system" fn(*mut c_void) -> u32 =
                std::mem::transmute(*tex_shadow.vtbl.add(2));
            assert_eq!(rel_fn(tex_shadow_ptr), 0);
        }
        assert_eq!(MAPPED_SHADOW_BYTES.load(Ordering::Relaxed), before_bytes);
    }

    #[test]
    fn title_hang_pause_refcounts_and_preserves_initial_value() {
        let depth = AtomicUsize::new(0);
        let prev = std::sync::atomic::AtomicU8::new(0);
        let mut flag: u8 = 0;
        let ptr = &mut flag as *mut u8;

        // SAFETY: `ptr` points to live local `u8`.
        unsafe {
            hang_pause_enter(&depth, &prev, Some(ptr));
            assert_eq!(depth.load(Ordering::Acquire), 1);
            assert_eq!(flag, 1);

            hang_pause_enter(&depth, &prev, Some(ptr));
            assert_eq!(depth.load(Ordering::Acquire), 2);
            assert_eq!(flag, 1);

            hang_pause_exit(&depth, &prev, Some(ptr));
            assert_eq!(depth.load(Ordering::Acquire), 1);
            assert_eq!(flag, 1);

            hang_pause_exit(&depth, &prev, Some(ptr));
            assert_eq!(depth.load(Ordering::Acquire), 0);
            assert_eq!(flag, 0);
        }

        // Preserve pre-existing paused state (`flag == 1`).
        flag = 1;
        // SAFETY: `ptr` points to live local `u8`.
        unsafe {
            hang_pause_enter(&depth, &prev, Some(ptr));
            assert_eq!(flag, 1);
            hang_pause_exit(&depth, &prev, Some(ptr));
            assert_eq!(depth.load(Ordering::Acquire), 0);
            assert_eq!(flag, 1);
        }
    }

    #[test]
    fn table_list_offsets_user_value_and_slot_words() {
        assert_eq!(table_list_user_value(0), 0);
        assert_eq!(table_list_user_value(16), 128);
        assert_eq!(table_list_user_value(0x40), 0x200);
        assert_eq!(table_list_words(1000, 4), vec![1000, 1001, 1002, 1003]);
        assert_eq!(table_list_words(u32::MAX, 2), vec![u32::MAX, u32::MAX]);
        assert_eq!(
            TABLE_LIST_DEFAULT_SLOTS as usize * 4,
            256,
            "default list keeps the arena bounded per bind"
        );
    }

    fn test_heap(
        kind: u32,
        base_slot: u32,
        heap_count: u32,
        step: u64,
        pc_gpu_start: u64,
        pc_cpu_start: u64,
    ) -> crate::console_heap::GpuHandleTranslation {
        crate::console_heap::GpuHandleTranslation {
            host_gpu: pc_gpu_start + u64::from(base_slot) * step,
            base_slot,
            kind,
            step,
            heap_count,
            pc_cpu_start,
            pc_gpu_start,
            title_start: pc_cpu_start,
        }
    }

    fn table_resolution_binding() -> PsoRootBinding {
        PsoRootBinding {
            host_root: 0x1000,
            _root_keepalive: None,
            is_compute: false,
            has_user_data: true,
            user_dwords_total: 8,
            root_bindings: HashMap::from([((5u8, 2u8), 4u32), ((5, 1), 5), ((SLOT_TABLES, 1), 6)]),
            user_constants: HashMap::new(),
            table_user_dwords: HashMap::from([(5u8, vec![3u32])]),
            promoted_table_srvs: vec![
                PromotedTableBinding {
                    host_param: 7,
                    table_slot: 5,
                    count: 1,
                    entries: vec![(0, 2)],
                },
                PromotedTableBinding {
                    host_param: 8,
                    table_slot: 5,
                    count: 2,
                    entries: vec![(0, 4), (1, 5)],
                },
                PromotedTableBinding {
                    host_param: 11,
                    table_slot: 5,
                    count: 3,
                    entries: vec![(0, 4), (2, 6)],
                },
            ],
            promoted_table_uavs: vec![PromotedTableBinding {
                host_param: 9,
                table_slot: 5,
                count: 1,
                entries: vec![(0, 1)],
            }],
            promoted_samplers: vec![PromotedSamplerBinding {
                host_param: 10,
                table_slot: 5,
                first_entry: 3,
                count: 2,
            }],
            table_list_counts: HashMap::from([(5u8, 4u32)]),
            dynamic_table_lists: HashSet::new(),
            promoted_cbvs: Vec::new(),
            promoted_srvs: Vec::new(),
            promoted_srv_shifts_dword: None,
            trace_stages: Vec::new(),
            trace_plan: Vec::new(),
            trace_stage_meta: Vec::new(),
        }
    }

    #[test]
    fn root_table_resolution_binds_promoted_root_and_filters_samplers() {
        let binding = table_resolution_binding();
        let view_heap = test_heap(0, 100, 1000, 32, 0x5000_0000, 0x2000_0000);
        let host_gpu = 0x5000_0000 + 100 * 32;
        let resolved = resolve_root_table_bindings(&binding, 5, Some(view_heap));
        assert_eq!(
            resolved.bindings,
            vec![
                NativeTableBind::Direct {
                    host_param: 4,
                    gpu_handle: host_gpu,
                },
                NativeTableBind::Direct {
                    host_param: 7,
                    gpu_handle: host_gpu + 2 * 32,
                },
                NativeTableBind::Direct {
                    host_param: 8,
                    gpu_handle: host_gpu + 4 * 32,
                },
                NativeTableBind::Copy {
                    host_param: 11,
                    kind: NullDescKind::Srv,
                    sources: vec![Some(104), None, Some(106)],
                },
                NativeTableBind::Direct {
                    host_param: 9,
                    gpu_handle: host_gpu + 32,
                },
                NativeTableBind::Null {
                    host_param: 10,
                    kind: NullDescKind::Sampler,
                    count: 2,
                },
            ]
        );
        assert_eq!(
            resolved.table_list,
            Some(TableListRequest {
                base_slot: Some(100),
                count: 64,
            })
        );
        assert_eq!(resolved.user_dwords, vec![3]);

        // Sampler heap: view bindings fall back to null, samplers bind direct.
        let sampler_heap = test_heap(1, 10, 100, 16, 0x6000_0000, 0x3000_0000);
        let resolved = resolve_root_table_bindings(&binding, 5, Some(sampler_heap));
        assert_eq!(
            resolved.bindings,
            vec![
                NativeTableBind::Null {
                    host_param: 4,
                    kind: NullDescKind::Uav,
                    count: 1,
                },
                NativeTableBind::Null {
                    host_param: 7,
                    kind: NullDescKind::Srv,
                    count: 1,
                },
                NativeTableBind::Null {
                    host_param: 8,
                    kind: NullDescKind::Srv,
                    count: 2,
                },
                NativeTableBind::Null {
                    host_param: 11,
                    kind: NullDescKind::Srv,
                    count: 3,
                },
                NativeTableBind::Null {
                    host_param: 9,
                    kind: NullDescKind::Uav,
                    count: 1,
                },
                NativeTableBind::Direct {
                    host_param: 10,
                    gpu_handle: 0x6000_0000 + 13 * 16,
                },
            ]
        );
        assert_eq!(resolved.table_list.unwrap().base_slot, None);

        // Unmapped handle: every affected host table parameter becomes null.
        let resolved = resolve_root_table_bindings(&binding, 5, None);
        assert_eq!(resolved.bindings.len(), 6);
        assert!(resolved
            .bindings
            .iter()
            .all(|b| matches!(b, NativeTableBind::Null { .. })));
        assert_eq!(resolved.table_list.unwrap().base_slot, None);
        assert_eq!(resolved.user_dwords, vec![3]);

        // Internal SLOT_TABLES binding is not overwritten by a title table.
        let resolved = resolve_root_table_bindings(&binding, SLOT_TABLES, Some(view_heap));
        assert!(resolved.bindings.is_empty());
        assert!(resolved.table_list.is_none());
    }

    #[test]
    fn root_signature_plan_order_matches_binding_metadata() {
        let mut shader = synthetic_host_shader();
        shader.user_data.push(UserData {
            index: 2,
            slot: 7,
            root: RootType::Table,
            dword: 0,
        });
        let stages = [(&shader, D3D12_SHADER_VISIBILITY_PIXEL)];
        let plan = build_root_signature_plan(&stages, false, false).expect("plan");
        let layout = &plan.layout;
        assert_eq!(plan.params.len(), 11);
        assert_eq!(layout.root_bindings.get(&(1, 2)), Some(&1));
        assert_eq!(layout.root_bindings.get(&(2, 0)), Some(&2));
        assert_eq!(layout.root_bindings.get(&(3, 1)), Some(&3));
        assert_eq!(layout.root_bindings.get(&(5, 0)), Some(&4));
        assert_eq!(layout.root_bindings.get(&(70, 2)), Some(&5));
        assert_eq!(layout.root_bindings.get(&(250, 1)), Some(&6));
        assert_eq!(layout.root_bindings.get(&(SLOT_TABLES, 1)), Some(&7));
        assert_eq!(layout.user_constants.get(&(1, 0)), Some(&vec![0]));
        assert_eq!(layout.table_user_dwords.get(&7), Some(&vec![2]));
        assert_eq!(
            layout.promoted_table_srvs,
            vec![PromotedTableBinding {
                host_param: 8,
                table_slot: SLOT_TABLES,
                count: 2,
                entries: vec![(0, 5), (1, 6)],
            }]
        );
        assert_eq!(
            layout.promoted_samplers,
            vec![PromotedSamplerBinding {
                host_param: 9,
                table_slot: SLOT_TABLES,
                first_entry: 1,
                count: 4,
            }]
        );
        assert_eq!(
            layout.promoted_table_uavs,
            vec![PromotedTableBinding {
                host_param: 10,
                table_slot: SLOT_TABLES,
                count: 1,
                entries: vec![(0, 2)],
            }]
        );
        // Parameter indexes correspond to the serialized plan entries.
        assert_eq!(
            plan.params[1].parameter_type,
            D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE
        );
        assert_eq!(plan.params[5].parameter_type, D3D12_ROOT_PARAMETER_TYPE_UAV);
        assert_eq!(
            plan.params[7].parameter_type,
            D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE
        );
        // SAFETY: the plan owns boxed range arrays backing table params.
        let root_table = unsafe {
            &*plan.params[7]
                .anonymous
                .descriptor_table
                .p_descriptor_ranges
        };
        assert_eq!(root_table.base_shader_register, u32::from(SLOT_TABLES));
        assert_eq!(root_table.num_descriptors, 1);
        // SAFETY: as above for the promoted bundle/sampler/UAV ranges.
        let bundle = unsafe {
            &*plan.params[8]
                .anonymous
                .descriptor_table
                .p_descriptor_ranges
        };
        assert_eq!(bundle.base_shader_register, 130);
        assert_eq!(bundle.num_descriptors, 2);
        assert_eq!(bundle.register_space, PROMOTED_TABLE_SRV_SPACE);
        // SAFETY: as above for the promoted sampler range.
        let samplers = unsafe {
            &*plan.params[9]
                .anonymous
                .descriptor_table
                .p_descriptor_ranges
        };
        assert_eq!(samplers.base_shader_register, 2);
        assert_eq!(samplers.num_descriptors, 4);
        assert_eq!(samplers.range_type, D3D12_DESCRIPTOR_RANGE_TYPE_SAMPLER);
        // SAFETY: as above for the promoted UAV range.
        let uavs = unsafe {
            &*plan.params[10]
                .anonymous
                .descriptor_table
                .p_descriptor_ranges
        };
        assert_eq!(uavs.base_shader_register, 3);
        assert_eq!(uavs.num_descriptors, 1);
        assert_eq!(uavs.range_type, D3D12_DESCRIPTOR_RANGE_TYPE_UAV);
    }

    #[test]
    fn placed_view_desc_normalization_and_pc_format_remap() {
        let mut raw = [0u32; 16];
        raw[..10].copy_from_slice(&[118, 1, 0x111, 0xdead, 4, 5, 0, 1, 0x88, 0x99]);
        raw[10] = 0x1122_3344;
        raw[11] = 0x5566_7788;
        raw[12..].fill(7);
        let srv = normalize_placed_view_desc(false, &raw);
        assert_eq!(srv[0], 118);
        assert_eq!(srv[3], 0, "SRV alignment padding is zeroed");
        assert_eq!(srv[8], 0x88);
        assert_eq!(srv[9], 0, "tail padding is zeroed");
        assert_eq!((srv[10], srv[11]), (raw[10], raw[11]));
        assert_eq!(&srv[12..], &[0; 4]);
        let pc_srv = pc_placed_desc_words(srv[..10].try_into().unwrap());
        assert_eq!(pc_srv[0], 45, "118 remaps to 45");
        assert_eq!(pc_srv[1], 1);
        assert_eq!(pc_srv[8], 0x88);

        let uav = normalize_placed_view_desc(true, &raw);
        assert_eq!(uav[3], 0xdead, "UAV word 3 is NumElements, not padding");
        assert_eq!(&uav[..9], &raw[..9]);
        assert_eq!(&uav[12..], &[0; 4]);
        let pc_uav = pc_placed_desc_words(uav[..10].try_into().unwrap());
        assert_eq!(pc_uav[0], 45);

        let mut raw_texture = [0u32; 16];
        raw_texture[..10].copy_from_slice(&[120, 4, 0x1688, 0xdead, 3, 4, 0, 0, 0x999, 0x111]);
        raw_texture[10] = 0x1000;
        raw_texture[11] = 0x2;
        raw_texture[12..].fill(7);
        let texture = normalize_placed_view_desc(false, &raw_texture);
        assert_eq!(texture[3], 0);
        assert_eq!(&texture[4..8], &[3, 4, 0, 0]);
        assert_eq!(texture[8], 0, "Texture2D unused words are zeroed");
        assert_eq!(texture[9], 0);
        assert_eq!((texture[10], texture[11]), (0x1000, 0x2));
        assert_eq!(&texture[12..], &[0; 4]);
        let pc_texture = pc_placed_desc_words(texture[..10].try_into().unwrap());
        assert_eq!(pc_texture[0], 47, "120 remaps to 47");
        assert_eq!(pc_texture[1], 4);

        let mut raw_uav = [0u32; 16];
        raw_uav[..10].copy_from_slice(&[119, 4, 3, 4, 0, 0, 0, 0, 0, 0]);
        raw_uav[10] = 0x40;
        let uav_texture = normalize_placed_view_desc(true, &raw_uav);
        assert_eq!(&uav_texture[2..4], &[3, 4]);
        let pc_uav_texture = pc_placed_desc_words(uav_texture[..10].try_into().unwrap());
        assert_eq!(pc_uav_texture[0], 46, "119 remaps to 46");

        // Buffer union fields and element sizing (PC 40-byte layouts).
        let mut raw_srv = [0u32; 10];
        raw_srv[0] = 39;
        raw_srv[4] = 2; // FirstElement low
        raw_srv[5] = 1; // FirstElement high
        raw_srv[6] = 16; // NumElements
        raw_srv[8] = 1; // RAW flag
        let fields = placed_buffer_fields(false, &raw_srv);
        assert!(fields.raw);
        assert_eq!(fields.element_bytes, 4);
        assert_eq!(
            (fields.first_element, fields.num_elements, fields.flags),
            (1u64 << 32 | 2, 16, 1)
        );
        let mut rebased = raw_srv;
        write_placed_buffer_range(false, &mut rebased, 5, 9);
        assert_eq!((rebased[4], rebased[5], rebased[6]), (5, 0, 9));
        assert_eq!(rebased[8], 1, "flags preserved");

        let mut structured = [0u32; 10];
        structured[2] = 2; // UAV FirstElement low
        structured[3] = 0;
        structured[4] = 8; // NumElements
        structured[5] = 12; // StructureByteStride
        structured[8] = 0; // Flags
        let fields = placed_buffer_fields(true, &structured);
        assert_eq!(fields.element_bytes, 12);
        assert_eq!((fields.first_element, fields.num_elements), (2, 8));
        let mut rebased = structured;
        write_placed_buffer_range(true, &mut rebased, 1u64 << 32 | 7, 4);
        assert_eq!(
            (rebased[2], rebased[3], rebased[4], rebased[5], rebased[8]),
            (7, 1, 4, 12, 0)
        );

        let mut typed = [0u32; 10];
        typed[0] = 2;
        typed[6] = 1; // SRV NumElements
        typed[7] = 4; // stride
        let fields = placed_buffer_fields(false, &typed);
        assert_eq!(fields.element_bytes, 4);
        assert_eq!(fields.format, 2);
    }

    #[test]
    fn pending_placed_texture_views_dedup_by_dest_and_respect_cap() {
        let entry = |address: u64, dest_cpu: u64| PendingPlacedTextureView {
            address,
            unordered: false,
            resource_words: [0; 14],
            normalized: [0; 16],
            handle: 1,
            dest_cpu,
        };
        let mut queue = Vec::new();
        assert!(enqueue_pending_placed_texture_view(
            &mut queue,
            entry(0x1000, 0x10),
            2
        ));
        assert!(enqueue_pending_placed_texture_view(
            &mut queue,
            entry(0x2000, 0x20),
            2
        ));
        assert_eq!(queue.len(), 2);
        // Same destination slot replaces the earlier pending view.
        assert!(enqueue_pending_placed_texture_view(
            &mut queue,
            entry(0x3000, 0x10),
            2
        ));
        assert_eq!(queue.len(), 2);
        assert_eq!(queue[0].address, 0x3000);
        assert_eq!(queue[1].address, 0x2000);
        // A new slot is dropped once the bounded queue is full.
        assert!(!enqueue_pending_placed_texture_view(
            &mut queue,
            entry(0x4000, 0x30),
            2
        ));
        assert_eq!(queue.len(), 2);
        assert_eq!(
            queue.iter().map(|v| v.dest_cpu).collect::<Vec<_>>(),
            vec![0x10, 0x20]
        );
    }

    #[test]
    fn pending_placed_texture_view_backing_requires_exact_non_buffer_base() {
        const BUFFER: u32 = mh_d3d12_raw::types::D3D12_RESOURCE_DIMENSION_BUFFER;
        const TEXTURE2D: u32 = 3;
        // Exact base of a texture resource matches.
        assert!(placed_texture_backing_matches(0x1000, 0x1000, TEXTURE2D));
        // A later address inside a buffer's allocation range must not match.
        assert!(!placed_texture_backing_matches(0x1100, 0x1000, BUFFER));
        // A texture registered at a different base must not match either.
        assert!(!placed_texture_backing_matches(0x1100, 0x1000, TEXTURE2D));
        assert!(!placed_texture_backing_matches(0x0fff, 0x1000, TEXTURE2D));
        // Exact-base buffers never back placed texture views.
        assert!(!placed_texture_backing_matches(0x1000, 0x1000, BUFFER));
        // Address zero never matches.
        assert!(!placed_texture_backing_matches(0, 0, TEXTURE2D));
        assert!(placed_texture_backing_matches(u64::MAX, u64::MAX, TEXTURE2D));
    }

    #[test]
    fn console_sampler_desc_conversion_matches_reference_values() {
        let mut words = [0u32; 27];
        words[1] = 1; // mag linear
        words[2] = 1; // min linear
        words[3] = 2; // mip linear
        words[5] = 0; // plain
        words[6] = 1; // WRAP
        words[7] = 2; // MIRROR
        words[8] = 3; // CLAMP
        words[9] = 0.0f32.to_bits();
        words[10] = 8.0f32.to_bits();
        words[13] = 4;
        words[16] = 2; // LESS -> comparison sampler
        words[17] = 1.0f32.to_bits();
        let desc = console_sampler_desc(&words);
        assert_eq!(desc.filter, 0x80 | 0x10 | 0x4 | 1);
        assert_eq!((desc.address_u, desc.address_v, desc.address_w), (1, 2, 3));
        assert_eq!(desc.max_anisotropy, 1);
        assert_eq!(desc.comparison_func, 2);
        assert_eq!(desc.border_color[0], 1.0);
        assert_eq!((desc.min_lod, desc.max_lod), (0.0, 8.0));

        let mut aniso = [0u32; 27];
        aniso[1] = 3;
        aniso[2] = 2;
        aniso[3] = 2;
        aniso[13] = 8;
        aniso[10] = 6.0f32.to_bits();
        let desc = console_sampler_desc(&aniso);
        assert_eq!(desc.filter, 0x55);
        assert_eq!(desc.max_anisotropy, 8);
        assert_eq!(desc.max_lod, 6.0);

        // No mip filter clamps MaxLOD to MinLOD; bias combines words 11/12.
        let mut flat = [0u32; 27];
        flat[3] = 0;
        flat[9] = 2.0f32.to_bits();
        flat[10] = 9.0f32.to_bits();
        flat[11] = (-1.0f32).to_bits();
        flat[12] = (-1.5f32).to_bits();
        let desc = console_sampler_desc(&flat);
        assert_eq!((desc.min_lod, desc.max_lod), (2.0, 2.0));
        assert_eq!(desc.mip_lod_bias, -2.5);

        let mut positive_secondary = flat;
        positive_secondary[11] = 0.0f32.to_bits();
        positive_secondary[12] = 1.0f32.to_bits();
        assert_eq!(console_sampler_desc(&positive_secondary).mip_lod_bias, 1.0);
    }

    #[test]
    fn promoted_root_bindings_map_host_params_and_shift_fields() {
        let mut stage = synthetic_host_shader();
        stage.root_cbvs = vec![128];
        stage.root_srvs = vec![128];
        stage.root_uavs = Vec::new();
        stage.promoted_cbvs = vec![(128, 0, 2)];
        stage.promoted_srvs = vec![(128, 0, 0, 64)];
        stage.promoted_table_srvs.clear();
        stage.promoted_table_uavs.clear();
        stage.promoted_samplers.clear();
        stage.slot_views.clear();
        stage.constant_reads.clear();
        stage.promoted_bundle = 0;
        stage.user_data = vec![UserData {
            index: 9,
            slot: 0,
            root: RootType::Other(USER_PROMOTED_SRV_SHIFTS),
            dword: 0,
        }];
        let stages = [(&stage, 5u32)];
        let plan = build_root_signature_plan(&stages, false, false).expect("plan");
        let (cbvs, srvs) = promote_root_bindings(&stages, &plan.layout);
        assert_eq!(cbvs.len(), 1);
        assert_eq!(cbvs[0].host_param, plan.layout.root_bindings[&(128, 0)]);
        assert_eq!((cbvs[0].table_slot, cbvs[0].entry), (0, 2));
        assert_eq!(srvs.len(), 1);
        assert_eq!(srvs[0].host_param, plan.layout.root_bindings[&(128, 1)]);
        assert_eq!(
            (srvs[0].table_slot, srvs[0].entry, srvs[0].max_bytes),
            (0, 0, 64)
        );
        assert_eq!(srvs[0].shift_index, 0);
        assert_eq!(user_data_shift_dword(&stages), Some(9));
    }

    #[test]
    fn srv_shift_bits_pack_and_clear_two_bit_fields() {
        let mut bits = pack_srv_shift_bits(0, &[(0, 3), (15, 2), (3, 1)]);
        assert_eq!(bits & 3, 3);
        assert_eq!((bits >> 30) & 3, 2);
        assert_eq!((bits >> 6) & 3, 1);
        bits = pack_srv_shift_bits(bits, &[(0, 0), (3, 2)]);
        assert_eq!(bits & 3, 0);
        assert_eq!((bits >> 6) & 3, 2);
        assert_eq!((bits >> 30) & 3, 2);
        assert_eq!(pack_srv_shift_bits(bits, &[(16, 3)]), bits);
    }

    #[test]
    fn descriptor_record_roundtrips_and_matches_copied_descriptor_bytes() {
        let key = 0x7777_0001usize;
        let mut slots = [[0u32; 8]; 4];
        let title_start = slots.as_ptr() as u64;
        crate::console_heap::register_test_heap(
            key,
            crate::console_heap::test_heap_record(
                0,
                title_start,
                title_start + 4 * 32,
                0x1235_0000_0000,
                0x1234_0000_0000,
                32,
                4,
                0,
            ),
        );
        let heap =
            crate::console_heap::translate_gpu_handle(0x1234_0000_0000 + 2 * 32)
                .expect("fake heap gpu handle");
        assert_eq!(heap.base_slot, 2);
        let record = HostRecord {
            kind: RECORD_KIND_CBV,
            src_pc_cpu: 0x1235_0000_0100,
            aux_va: 0x2222_0000,
            aux_size: 256,
        };
        let title_slot = title_start + 2 * 32;
        emit_descriptor_record(title_slot, record);
        assert_eq!(slots[2][0], RECORD_MAGIC);
        assert_eq!(slots[2][1], RECORD_KIND_CBV);
        let resolved = record_for_table_entry(heap, 0).expect("record");
        assert_eq!(resolved.kind, RECORD_KIND_CBV);
        assert_eq!(resolved.src_pc_cpu, 0x1235_0000_0100);
        assert_eq!(resolved.aux_va, 0x2222_0000);
        assert_eq!(resolved.aux_size, 256);

        // A slot holding raw PC descriptor bytes copied from a non-placement
        // heap is recognized by its content hash.
        let raw_slot = [0x1122u32, 0x3344, 0x5566, 0x7788, 9, 10, 11, 12];
        slots[3] = raw_slot;
        assert_eq!(slots[3], raw_slot);
        let mut bytes = Vec::new();
        for word in raw_slot {
            bytes.extend_from_slice(&word.to_le_bytes());
        }
        let digest = *blake3::hash(&bytes).as_bytes();
        let byte_record = HostRecord {
            kind: RECORD_KIND_SRV,
            src_pc_cpu: 0x1235_0000_0200,
            aux_va: 0x3333_0000,
            aux_size: 64,
        };
        content_records32()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(digest, byte_record);
        let resolved = record_for_table_entry(heap, 1).expect("content record");
        assert_eq!(
            (resolved.kind, resolved.aux_va, resolved.aux_size),
            (RECORD_KIND_SRV, 0x3333_0000, 64)
        );
        crate::console_heap::unregister_test_heap(key);
    }

    #[test]
    fn title_root_shadow_len_caps_rounds_and_rejects_uav() {
        let srv_cap = MAX_TITLE_ROOT_SRV_SHADOW_BYTES;
        let cbv_cap = MAX_TITLE_CBV_SHADOW_BYTES;
        // CBV: capped at 64 KiB and rounded down to 256-byte granularity.
        assert_eq!(
            title_root_shadow_len(0, 64 * 1024, srv_cap, cbv_cap),
            Some((64 * 1024, false))
        );
        assert_eq!(
            title_root_shadow_len(0, 64 * 1024 + 1, srv_cap, cbv_cap),
            Some((64 * 1024, false))
        );
        assert_eq!(
            title_root_shadow_len(0, 1000, srv_cap, cbv_cap),
            Some((768, false))
        );
        assert_eq!(
            title_root_shadow_len(0, 256, srv_cap, cbv_cap),
            Some((256, false))
        );
        assert_eq!(title_root_shadow_len(0, 255, srv_cap, cbv_cap), None);
        assert_eq!(title_root_shadow_len(0, 0, srv_cap, cbv_cap), None);
        // SRV: capped at the short root window span and reports truncation.
        assert_eq!(
            title_root_shadow_len(1, 4096, srv_cap, cbv_cap),
            Some((4096, false))
        );
        assert_eq!(
            title_root_shadow_len(1, srv_cap + 1, srv_cap, cbv_cap),
            Some((srv_cap, true))
        );
        assert_eq!(title_root_shadow_len(1, 0, srv_cap, cbv_cap), None);
        assert_eq!(
            title_root_shadow_len(1, u64::MAX, srv_cap, cbv_cap),
            Some((srv_cap, true))
        );
        // UAVs are never shadowed; unknown kinds are rejected too.
        assert_eq!(title_root_shadow_len(2, 4096, srv_cap, cbv_cap), None);
        assert_eq!(title_root_shadow_len(3, 4096, srv_cap, cbv_cap), None);
    }

    #[test]
    fn title_shadow_kind_cap_separates_cbv_and_buffer_limits() {
        assert_eq!(title_shadow_kind_cap("cbv"), MAX_TITLE_CBV_SHADOW_BYTES);
        assert_eq!(
            title_shadow_kind_cap("root_cbv"),
            MAX_TITLE_CBV_SHADOW_BYTES
        );
        assert_eq!(
            title_shadow_kind_cap("srv"),
            MAX_TITLE_SHADOW_ENTRY_BYTES
        );
        assert_eq!(
            title_shadow_kind_cap("root_srv"),
            MAX_TITLE_ROOT_SRV_SHADOW_BYTES
        );
        assert_eq!(
            title_shadow_kind_cap("vertex"),
            MAX_TITLE_SHADOW_ENTRY_BYTES
        );
        assert_eq!(
            title_shadow_kind_cap("index"),
            MAX_TITLE_SHADOW_ENTRY_BYTES
        );
    }

    #[test]
    fn root_shadow_window_reuses_rotating_offsets() {
        let cap = MAX_TITLE_ROOT_SRV_SHADOW_BYTES;
        assert_eq!(cap, 1024 * 1024);
        let base = 0x0d80_0000u64;
        let size = 0x0100_0000u64;
        let first = root_shadow_window(0x0d83_ff80, base, size, cap).expect("first window");
        let second = root_shadow_window(0x0d85_ff80, base, size, cap).expect("second window");
        assert_eq!(first.resource_base, 0x0d80_0000);
        assert_eq!(second.resource_base, first.resource_base);
        assert_eq!(second.resource_len, first.resource_len);
        assert_eq!(first.resource_len, 2 * cap);
        assert_eq!(first.delta, 0x3_ff80);
        assert_eq!(second.delta, 0x5_ff80);
        assert_eq!(first.copy_len, cap);
        assert_eq!(second.copy_len, cap);
        for window in [first, second] {
            assert_eq!(window.delta % 16, 0);
            assert!(window.delta + window.copy_len <= window.resource_len);
            assert_eq!(window.resource_base + window.delta, match window.delta {
                0x3_ff80 => 0x0d83_ff80,
                _ => 0x0d85_ff80,
            });
        }
        // Four or more rotating binds inside one 1 MiB block share one window.
        for address in [
            0x0d83_ff80u64,
            0x0d85_ff80,
            0x0d87_ff80,
            0x0d89_ff80,
            0x0d8b_ff80,
            0x0d8d_ff80,
        ] {
            let window = root_shadow_window(address, base, size, cap).expect("rotating window");
            assert_eq!(window.resource_base, first.resource_base);
            assert_eq!(window.resource_len, first.resource_len);
            assert_eq!(window.delta % 16, 0);
            assert_eq!(window.resource_base + window.delta, address);
            assert!(window.delta + window.copy_len <= window.resource_len);
        }
        // Last aligned offset in a block and the first offset of the next.
        let last = root_shadow_window(0x0d8f_fff0, base, size, cap).expect("block end");
        assert_eq!(last.resource_base, 0x0d80_0000);
        assert_eq!(last.delta, 0xf_fff0);
        assert_eq!(last.delta % 16, 0);
        assert!(last.delta + last.copy_len <= last.resource_len);
        let next = root_shadow_window(0x0d90_0010, base, size, cap).expect("next block");
        assert_eq!(next.resource_base, 0x0d90_0000);
        assert_eq!(next.delta, 0x10);
        // Clamped at the backing end.
        let clamped = root_shadow_window(0x14_0000, 0x10_0000, 0x5_0000, cap).expect("clamp");
        assert_eq!(clamped.resource_base, 0x10_0000);
        assert_eq!(clamped.delta, 0x4_0000);
        assert_eq!(clamped.copy_len, 0x1_0000);
        assert_eq!(clamped.resource_len, 0x5_0000);
        assert_eq!(clamped.delta + clamped.copy_len, clamped.resource_len);
        // Backing base above the aligned window clamps the window to the base.
        let base_clamp =
            root_shadow_window(0x0d85_0000, 0x0d84_0000, size, cap).expect("base clamp");
        assert_eq!(base_clamp.resource_base, 0x0d84_0000);
        assert_eq!(base_clamp.delta, 0x1_0000);
        assert_eq!(base_clamp.delta % 16, 0);
        // Rejections: zero address, zero/small backing, out-of-range address,
        // zero cap.
        assert_eq!(root_shadow_window(0, base, size, cap), None);
        assert_eq!(root_shadow_window(base, base, 0, cap), None);
        assert_eq!(root_shadow_window(base, base, size, 0), None);
        assert_eq!(root_shadow_window(base - 16, base, size, cap), None);
        assert_eq!(root_shadow_window(base + size, base, size, cap), None);
        assert_eq!(root_shadow_window(0x2000, 0x1000, 0x1000, cap), None);
    }

    fn test_reserve_commit(
        cache: &mut TitleShadowCache,
        key: (u64, u64),
        bytes: u64,
        ptr: usize,
    ) -> Result<bool, TitleShadowEntry> {
        match cache.reserve_or_hit(key, bytes) {
            ShadowReserve::Hit(entry) => Ok(entry.ptr == ptr),
            ShadowReserve::Reserved => {
                cache
                    .commit_reservation(key, bytes, ptr, ptr as u64 * 0x1000)
                    .map(|_| true)
            }
            ShadowReserve::Capped => Ok(false),
        }
    }

    #[test]
    fn title_shadow_budget_dedups_and_counts_pending_entries() {
        let mut cache = TitleShadowCache::default();
        let key = (0x1000u64, 64 * 1024u64);
        assert!(matches!(
            cache.reserve_or_hit(key, 64 * 1024),
            ShadowReserve::Reserved
        ));
        assert_eq!(cache.pending_bytes, 64 * 1024);
        assert_eq!(cache.pending_entries, 1);
        let committed = cache
            .commit_reservation(key, 64 * 1024, 7, 0x7000)
            .expect("commit");
        assert_eq!(committed.ptr, 7);
        assert_eq!(cache.pending_bytes, 0);
        assert_eq!(cache.pending_entries, 0);
        assert_eq!(cache.live_bytes, 64 * 1024);
        assert_eq!(cache.map.len(), 1);
        // Same key hits and refreshes LRU without allocating.
        let hit = match cache.reserve_or_hit(key, 64 * 1024) {
            ShadowReserve::Hit(entry) => entry,
            _ => panic!("expected hit"),
        };
        assert_eq!(hit.ptr, 7);
        assert_eq!(cache.pending_entries, 0);
        assert_eq!(cache.map.len(), 1);
        // Two concurrent reservations for the same new key: the first commit
        // wins and the duplicate commit returns the existing entry while
        // keeping the pending accounting balanced.
        let key2 = (0x2000, 64 * 1024);
        assert!(matches!(
            cache.reserve_or_hit(key2, 64 * 1024),
            ShadowReserve::Reserved
        ));
        assert!(matches!(
            cache.reserve_or_hit(key2, 64 * 1024),
            ShadowReserve::Reserved
        ));
        assert_eq!(cache.pending_entries, 2);
        let committed = cache
            .commit_reservation(key2, 64 * 1024, 8, 0x8000)
            .expect("first commit");
        assert_eq!(committed.ptr, 8);
        assert_eq!(committed.va, 0x8000);
        let duplicate = cache
            .commit_reservation(key2, 64 * 1024, 9, 0x9000)
            .expect_err("duplicate key");
        assert_eq!(duplicate.ptr, 8);
        assert_eq!(cache.pending_entries, 0);
        assert_eq!(cache.pending_bytes, 0);
        assert_eq!(cache.map.len(), 2);
        // Pending reservations count against the byte budget.
        let mut pending = TitleShadowCache::default();
        let big = MAX_TITLE_SHADOW_BYTES / 2;
        assert!(matches!(
            pending.reserve_or_hit((1, big), big),
            ShadowReserve::Reserved
        ));
        assert!(matches!(
            pending.reserve_or_hit((2, big), big),
            ShadowReserve::Reserved
        ));
        assert!(matches!(
            pending.reserve_or_hit((3, big), big),
            ShadowReserve::Capped
        ));
        assert_eq!(pending.pending_bytes, MAX_TITLE_SHADOW_BYTES);
        pending.cancel_reservation(big);
        assert_eq!(pending.pending_bytes, big);
        assert_eq!(pending.pending_entries, 1);
    }

    #[test]
    fn title_shadow_budget_evicts_lru_into_retired_until_harvest() {
        let mut cache = TitleShadowCache::default();
        let chunk = MAX_TITLE_SHADOW_ENTRY_BYTES;
        let chunks = MAX_TITLE_SHADOW_BYTES / chunk;
        for index in 0..chunks {
            let key = (0x1000 + index, chunk);
            assert_eq!(
                test_reserve_commit(&mut cache, key, chunk, index as usize + 1),
                Ok(true)
            );
        }
        assert_eq!(cache.live_bytes, MAX_TITLE_SHADOW_BYTES);
        assert_eq!(cache.retired_bytes, 0);
        assert!(cache.retired.is_empty());
        // Touch entry 0 so entry 1 is the least recently used.
        assert!(matches!(
            cache.reserve_or_hit((0x1000, chunk), chunk),
            ShadowReserve::Hit(entry) if entry.ptr == 1
        ));
        // Over budget: the LRU entry is retired, but retired bytes still count
        // so the new key cannot be committed until harvest.
        assert_eq!(
            test_reserve_commit(&mut cache, (0x2000, chunk), chunk, 5),
            Ok(false)
        );
        assert_eq!(
            cache.live_bytes + cache.retired_bytes,
            MAX_TITLE_SHADOW_BYTES
        );
        assert_eq!(cache.retired.len(), 1);
        assert_eq!(cache.retired[0].ptr, 2);
        assert_eq!(cache.retired[0].bytes, chunk);
        assert!(!cache.map.contains_key(&(0x1001, chunk)));
        assert!(cache.map.contains_key(&(0x1000, chunk)));
        assert!(cache.map.contains_key(&(0x1002, chunk)));
        assert!(cache.map.contains_key(&(0x1003, chunk)));
        assert!(!cache.map.contains_key(&(0x2000, chunk)));
        // Retired buffers are not released until harvest.
        let retired = cache.take_retired();
        assert_eq!(retired.len(), 1);
        assert_eq!(retired[0].ptr, 2);
        assert_eq!(cache.retired_bytes, 0);
        assert!(cache.retired.is_empty());
        // After harvest the freed bytes allow the pending key to fit.
        assert_eq!(
            test_reserve_commit(&mut cache, (0x2000, chunk), chunk, 5),
            Ok(true)
        );
        assert_eq!(cache.live_bytes, MAX_TITLE_SHADOW_BYTES);
        assert_eq!(
            cache.live_bytes + cache.retired_bytes + cache.pending_bytes,
            MAX_TITLE_SHADOW_BYTES
        );
        // A request that cannot fit even after emptying everything is
        // rejected without over-committing or evicting live entries.
        let mut empty = TitleShadowCache::default();
        assert_eq!(
            test_reserve_commit(
                &mut empty,
                (1, MAX_TITLE_SHADOW_BYTES + 1),
                MAX_TITLE_SHADOW_BYTES + 1,
                1,
            ),
            Ok(false)
        );
        assert_eq!(empty.pending_bytes, 0);
        assert_eq!(empty.pending_entries, 0);
        assert!(empty.map.is_empty());
        assert!(empty.retired.is_empty());
    }

    #[test]
    fn title_shadow_budget_enforces_entry_limit() {
        let mut cache = TitleShadowCache::default();
        for index in 0..MAX_TITLE_SHADOW_ENTRIES as u64 {
            let key = (index + 1, 1);
            assert_eq!(test_reserve_commit(&mut cache, key, 1, index as usize + 1), Ok(true));
        }
        assert_eq!(cache.map.len(), MAX_TITLE_SHADOW_ENTRIES);
        assert_eq!(cache.pending_entries, 0);
        // Touch entry 0 so entry 1 (key 2) is the LRU victim.
        assert!(matches!(
            cache.reserve_or_hit((1, 1), 1),
            ShadowReserve::Hit(entry) if entry.ptr == 1
        ));
        let new_key = MAX_TITLE_SHADOW_ENTRIES as u64 + 10;
        assert_eq!(
            test_reserve_commit(&mut cache, (new_key, 1), 1, 99),
            Ok(false)
        );
        assert_eq!(cache.map.len(), MAX_TITLE_SHADOW_ENTRIES - 1);
        assert_eq!(cache.retired.len(), 1);
        assert_eq!(cache.retired[0].ptr, 2);
        assert!(cache.map.contains_key(&(1, 1)));
        assert_eq!(
            cache.map.len() + cache.retired.len() + cache.pending_entries,
            MAX_TITLE_SHADOW_ENTRIES
        );
        let retired = cache.take_retired();
        assert_eq!(retired.len(), 1);
        assert_eq!(
            test_reserve_commit(&mut cache, (new_key, 1), 1, 99),
            Ok(true)
        );
        assert_eq!(cache.map.len(), MAX_TITLE_SHADOW_ENTRIES);
        assert!(cache.retired.is_empty());
    }

    #[test]
    fn placed_texture_desc_key_ignores_padding_words() {
        let mut a = [0u32; 14];
        a[0] = 3;
        a[1] = 0xdead_beef;
        a[4] = 64;
        a[6] = 64;
        a[8] = 28;
        a[11] = 0x105;
        a[13] = 0xfeed_face;
        let mut b = a;
        b[1] = 0;
        b[13] = 0x1234_5678;
        let key_a = placed_texture_desc_key(&a);
        let key_b = placed_texture_desc_key(&b);
        assert_eq!(key_a, key_b);
        assert_eq!((key_a[1], key_a[13]), (0, 0));
        let mut c = a;
        c[4] = 128;
        assert_ne!(placed_texture_desc_key(&a), placed_texture_desc_key(&c));
    }

    #[test]
    fn placed_texture_shadow_budget_enforces_entry_total_and_count_caps() {
        let words = [0u32; 14];
        let key = |address: u64| (address, words);
        let half = MAX_PLACED_TEXTURE_SHADOW_ENTRY_BYTES;
        let slots = MAX_PLACED_TEXTURE_SHADOW_BYTES / MAX_PLACED_TEXTURE_SHADOW_ENTRY_BYTES;
        assert!(slots >= 2);
        assert_eq!(
            slots * MAX_PLACED_TEXTURE_SHADOW_ENTRY_BYTES,
            MAX_PLACED_TEXTURE_SHADOW_BYTES
        );
        let mut cache = PlacedTextureShadowCache::default();
        assert!(matches!(
            cache.reserve(key(1), MAX_PLACED_TEXTURE_SHADOW_ENTRY_BYTES + 1),
            PlacedTextureShadowReserve::Capped
        ));
        assert!(matches!(
            cache.reserve(key(1), 0),
            PlacedTextureShadowReserve::Capped
        ));
        assert_eq!(cache.total_bytes, 0);
        assert!(matches!(
            cache.reserve(key(1), half),
            PlacedTextureShadowReserve::Reserved
        ));
        assert_eq!(cache.total_bytes, half);
        assert_eq!(cache.lookup(&key(1)), None);
        cache.commit(key(1), 0x100);
        assert_eq!(cache.lookup(&key(1)), Some(0x100));
        assert!(matches!(
            cache.reserve(key(1), 16),
            PlacedTextureShadowReserve::Hit(ptr) if ptr == 0x100
        ));
        assert_eq!(cache.total_bytes, half);
        for slot in 2..=slots {
            assert!(matches!(
                cache.reserve(key(slot), half),
                PlacedTextureShadowReserve::Reserved
            ));
            cache.commit(key(slot), 0x100 + slot as usize);
        }
        assert_eq!(cache.total_bytes, MAX_PLACED_TEXTURE_SHADOW_BYTES);
        assert!(matches!(
            cache.reserve(key(slots + 1), 1),
            PlacedTextureShadowReserve::Capped
        ));
        assert_eq!(cache.total_bytes, MAX_PLACED_TEXTURE_SHADOW_BYTES);
        assert_eq!(cache.map.len(), slots as usize);
        // Cancelling a failed reservation frees the budget again.
        cache.cancel(half);
        assert_eq!(cache.total_bytes, MAX_PLACED_TEXTURE_SHADOW_BYTES - half);
        assert!(matches!(
            cache.reserve(key(slots + 1), 1),
            PlacedTextureShadowReserve::Reserved
        ));
        cache.cancel(1);

        let mut entries = PlacedTextureShadowCache::default();
        for index in 0..MAX_PLACED_TEXTURE_SHADOW_ENTRIES {
            let entry_key = (index as u64 + 1, [index as u32; 14]);
            assert!(matches!(
                entries.reserve(entry_key, 1),
                PlacedTextureShadowReserve::Reserved
            ));
            entries.commit(entry_key, index + 1);
        }
        assert_eq!(entries.map.len(), MAX_PLACED_TEXTURE_SHADOW_ENTRIES);
        assert!(matches!(
            entries.reserve((9_999, [0x55; 14]), 1),
            PlacedTextureShadowReserve::Capped
        ));
        assert_eq!(entries.map.len(), MAX_PLACED_TEXTURE_SHADOW_ENTRIES);
    }

    static TRACKED_RELEASE_PREV_CALLS: AtomicUsize = AtomicUsize::new(0);
    /// Serializes the two tests that share `TEST_TRACKED_RELEASE_FINALIZATIONS`
    /// and install the process-wide tracked Release hook.
    static TRACKED_RELEASE_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    // SAFETY: test stub for a previous COM Release; `_this` is never dereferenced.
    unsafe extern "system" fn fake_prev_release(_this: *mut c_void) -> u32 {
        TRACKED_RELEASE_PREV_CALLS.fetch_add(1, Ordering::SeqCst);
        0
    }

    #[repr(C)]
    struct FakeTrackedResource {
        vtbl: *const usize,
        marker: usize,
    }

    #[test]
    fn tracked_release_hook_chains_preserves_slots_and_finalizes_once() {
        let _serial = TRACKED_RELEASE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut vtbl = [0usize; RESOURCE_VTABLE_SLOTS];
        vtbl[2] = fake_prev_release as *const () as usize;
        vtbl[8] = 0x8888;
        vtbl[9] = 0x9999;
        vtbl[12] = 0xC0C0;
        // Leak the fake table: the tracked-release vtable cache is keyed by
        // original vtable pointer for the process lifetime.
        let vtbl = Box::leak(Box::new(vtbl));
        let mut fake = FakeTrackedResource {
            vtbl: vtbl.as_ptr(),
            marker: 0x1234,
        };
        let obj = &mut fake as *mut FakeTrackedResource as *mut c_void;
        TRACKED_RELEASE_PREV_CALLS.store(0, Ordering::SeqCst);
        let before_final = TEST_TRACKED_RELEASE_FINALIZATIONS.load(Ordering::SeqCst);
        // SAFETY: `obj` is a live fake COM object whose first word is a
        // 17-slot vtable; the hook only reads/caches the vtable and rewrites
        // the first word.
        unsafe { install_tracked_resource_release_hook(obj) };
        assert_ne!(fake.vtbl, vtbl.as_ptr(), "vtable must be patched");
        // SAFETY: `fake.vtbl` points to our cached 17-slot table.
        let slots = unsafe { std::slice::from_raw_parts(fake.vtbl, RESOURCE_VTABLE_SLOTS) };
        assert_eq!(slots[2], tracked_resource_release as *const () as usize);
        assert_eq!(slots[8], 0x8888);
        assert_eq!(slots[9], 0x9999);
        assert_eq!(slots[12], 0xC0C0);
        // Installing again on the same live object is a no-op.
        let patched = fake.vtbl;
        // SAFETY: same live fake object, already in the release-state map.
        unsafe { install_tracked_resource_release_hook(obj) };
        assert_eq!(fake.vtbl, patched);
        // SAFETY: slot 2 is our tracked release trampoline.
        let release: unsafe extern "system" fn(*mut c_void) -> u32 =
            unsafe { std::mem::transmute(slots[2]) };
        // SAFETY: `obj` is the live fake resource.
        assert_eq!(unsafe { release(obj) }, 0);
        assert_eq!(TRACKED_RELEASE_PREV_CALLS.load(Ordering::SeqCst), 1);
        assert_eq!(
            TEST_TRACKED_RELEASE_FINALIZATIONS.load(Ordering::SeqCst),
            before_final + 1
        );
        // A stray/duplicate Release after finalization is idempotent: it
        // neither chains the previous Release nor finalizes again.
        // SAFETY: `obj` memory is still alive in this test; state was removed.
        assert_eq!(unsafe { release(obj) }, 0);
        assert_eq!(TRACKED_RELEASE_PREV_CALLS.load(Ordering::SeqCst), 1);
        assert_eq!(
            TEST_TRACKED_RELEASE_FINALIZATIONS.load(Ordering::SeqCst),
            before_final + 1
        );
    }

    #[test]
    fn title_resource_allocations_track_multiple_and_release_once() {
        let mut map = HashMap::new();
        let first = TitleResourceAllocation {
            ptr: 0x1000,
            attributes: 0x11,
        };
        let second = TitleResourceAllocation {
            ptr: 0x2000,
            attributes: 0x22,
        };
        insert_title_resource_allocation_into(&mut map, 0x40, first);
        insert_title_resource_allocation_into(&mut map, 0x40, second);
        insert_title_resource_allocation_into(&mut map, 0, first);
        assert_eq!(map.get(&0x40).map(Vec::len), Some(2));
        assert!(!map.contains_key(&0));
        assert_eq!(
            take_title_resource_allocations_from(&mut map, 0x40),
            vec![first, second]
        );
        assert!(take_title_resource_allocations_from(&mut map, 0x40).is_empty());
        assert!(map.is_empty());
    }

    static TITLE_VA_TEST_REFS: std::sync::atomic::AtomicU32 =
        std::sync::atomic::AtomicU32::new(0);

    // SAFETY: test COM AddRef for a fake resource; `_this` is not dereferenced.
    unsafe extern "system" fn fake_title_va_add_ref(_this: *mut c_void) -> u32 {
        TITLE_VA_TEST_REFS.fetch_add(1, Ordering::SeqCst) + 1
    }

    // SAFETY: test COM Release for a fake resource; `_this` is not dereferenced.
    unsafe extern "system" fn fake_title_va_release(_this: *mut c_void) -> u32 {
        let previous = TITLE_VA_TEST_REFS.fetch_sub(1, Ordering::SeqCst);
        previous.saturating_sub(1)
    }

    // SAFETY: test GetGPUVirtualAddress for a fake resource; `_this` is ignored.
    unsafe extern "system" fn fake_title_va_get_va(_this: *mut c_void) -> u64 {
        0x1234_0000
    }

    #[test]
    fn tracked_release_balances_title_va_registry_reference() {
        let _serial = TRACKED_RELEASE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut vtbl = [0usize; RESOURCE_VTABLE_SLOTS];
        vtbl[1] = fake_title_va_add_ref as *const () as usize;
        vtbl[2] = fake_title_va_release as *const () as usize;
        vtbl[11] = fake_title_va_get_va as *const () as usize;
        // Leak the fake table: the tracked-release vtable cache is keyed by
        // original vtable pointer for the process lifetime.
        let vtbl = Box::leak(Box::new(vtbl));
        let mut fake = FakeTrackedResource {
            vtbl: vtbl.as_ptr(),
            marker: 0x55,
        };
        let obj = &mut fake as *mut FakeTrackedResource as *mut c_void;
        TITLE_VA_TEST_REFS.store(1, Ordering::SeqCst);
        let desc = mh_d3d12_raw::types::D3D12ResourceDesc {
            dimension: 1,
            width: 4096,
            ..Default::default()
        };
        let title_va = 0x7f00_0000_0000u64;
        // SAFETY: `obj` is a live fake COM resource with the vtable slots above.
        unsafe { crate::mh_bridge::register_title_va_backing(title_va, 4096, obj, &desc) };
        assert_eq!(TITLE_VA_TEST_REFS.load(Ordering::SeqCst), 2);
        assert_eq!(
            crate::mh_bridge::title_va_ref_count_for_resource(obj),
            1
        );
        // SAFETY: `obj` exposes a 17-slot vtable; the hook only patches slot 2.
        unsafe { install_tracked_resource_release_hook(obj) };
        // SAFETY: `fake.vtbl` points to our cached 17-slot table.
        let slots = unsafe { std::slice::from_raw_parts(fake.vtbl, RESOURCE_VTABLE_SLOTS) };
        let release: unsafe extern "system" fn(*mut c_void) -> u32 =
            unsafe { std::mem::transmute(slots[2]) };
        // The title's release drops its reference, then the hook balances the
        // registry's own reference and finalizes in the same call.
        assert_eq!(unsafe { release(obj) }, 0);
        assert_eq!(TITLE_VA_TEST_REFS.load(Ordering::SeqCst), 0);
        assert_eq!(
            crate::mh_bridge::title_va_ref_count_for_resource(obj),
            0
        );
        assert!(crate::mh_bridge::translate_title_va(title_va + 16).is_none());
    }

    #[repr(C)]
    struct FakeHeap {
        vtbl: *const usize,
        desc: mh_d3d12_raw::types::D3D12HeapDesc,
    }

    // SAFETY: `this` points to a `FakeHeap`; `out` is writable per GetDesc.
    unsafe extern "system" fn fake_heap_get_desc(
        this: *mut c_void,
        out: *mut mh_d3d12_raw::types::D3D12HeapDesc,
    ) -> *mut mh_d3d12_raw::types::D3D12HeapDesc {
        // SAFETY: caller passes a live FakeHeap pointer.
        let heap = unsafe { &*(this as *const FakeHeap) };
        if !out.is_null() {
            // SAFETY: out is the caller's writable D3D12_HEAP_DESC.
            unsafe { *out = heap.desc };
        }
        out
    }

    #[test]
    fn heap_type_from_heap_reads_desc_via_slot8() {
        let mut vtbl = [0usize; 9];
        vtbl[8] = fake_heap_get_desc as *const () as usize;
        let heap = FakeHeap {
            vtbl: vtbl.as_ptr(),
            desc: mh_d3d12_raw::types::D3D12HeapDesc {
                properties: mh_d3d12_raw::types::D3D12HeapProperties {
                    typ: mh_d3d12_raw::types::D3D12_HEAP_TYPE_UPLOAD,
                    ..Default::default()
                },
                ..Default::default()
            },
        };
        // SAFETY: `heap` is a live fake heap with slot 8 GetDesc.
        let kind =
            unsafe { heap_type_from_heap(&heap as *const FakeHeap as *mut c_void) };
        assert_eq!(kind, mh_d3d12_raw::types::D3D12_HEAP_TYPE_UPLOAD);
        // SAFETY: null heap falls back to DEFAULT.
        assert_eq!(
            unsafe { heap_type_from_heap(ptr::null_mut()) },
            mh_d3d12_raw::types::D3D12_HEAP_TYPE_DEFAULT
        );
    }

    #[test]
    fn dsv_dimension_registry_roundtrips_and_clears_unknown() {
        let handle = 0xABCD_0000_1234u64;
        record_dsv_dimensions(handle, Some((4096, 4096)));
        assert_eq!(dsv_dimensions(handle), Some((4096, 4096)));
        record_dsv_dimensions(handle, Some((2048, 1024)));
        assert_eq!(dsv_dimensions(handle), Some((2048, 1024)));
        record_dsv_dimensions(handle, None);
        assert_eq!(dsv_dimensions(handle), None);
        assert_eq!(dsv_dimensions(0), None);
        assert_eq!(dsv_dimensions(0xDEAD_BEEF), None);

        let first = 0xABCD_0000_2000u64;
        let second = first + 32;
        let third = first + 64;
        record_dsv_dimensions(first, Some((640, 480)));
        record_dsv_dimensions(second, Some((320, 240)));
        record_dsv_dimensions(third, Some((160, 120)));
        forget_dsv_dimensions_range(first, 2, 32);
        assert_eq!(dsv_dimensions(first), None);
        assert_eq!(dsv_dimensions(second), None);
        assert_eq!(dsv_dimensions(third), Some((160, 120)));
        record_dsv_dimensions(third, None);
    }

    #[test]
    fn view_desc_format_remaps_console_codes() {
        let mut words = [0u32; 10];
        words[0] = 118;
        words[1] = 1;
        let raw = [words];
        let mapped = remap_pc_view_desc(raw.as_ptr().cast::<c_void>()).expect("mapped");
        assert_eq!(mapped.0[0], 45);
        assert_eq!(mapped.0[1], 1);
        assert!(remap_pc_view_desc(ptr::null()).is_none());

        let mut small = [0u32; 6];
        small[0] = 120;
        small[1] = 4;
        let raw_small = [small];
        let mapped_small =
            remap_pc_small_view_desc(raw_small.as_ptr().cast::<c_void>()).expect("mapped");
        assert_eq!(mapped_small.0[0], 47);
        assert_eq!(mapped_small.0[1], 4);
        assert!(remap_pc_small_view_desc(ptr::null()).is_none());
    }

    #[test]
    fn pc_cbv_size_clamps_and_rounds_like_vodka() {
        assert_eq!(pc_cbv_size(0), 0);
        assert_eq!(pc_cbv_size(1), 256);
        assert_eq!(pc_cbv_size(256), 256);
        assert_eq!(pc_cbv_size(257), 512);
        assert_eq!(pc_cbv_size(64 * 1024), 64 * 1024);
        assert_eq!(pc_cbv_size(64 * 1024 + 1), 64 * 1024);
        assert_eq!(pc_cbv_size(u32::MAX), 64 * 1024);
    }

    #[test]
    fn pc_cbv_view_rejects_unaligned_or_empty_views() {
        assert_eq!(pc_cbv_view(0x1_0000_0000, 256), Some((0x1_0000_0000, 256)));
        assert_eq!(pc_cbv_view(0x1_0000_0000 + 0x70, 256), None);
        assert_eq!(pc_cbv_view(0, 256), None);
        assert_eq!(pc_cbv_view(0x1_0000_0000, 0), None);
    }

    #[test]
    fn wrapped_texture_gpu_va_returns_title_va_only_for_mapped_textures() {
        const TEX: u32 = RESOURCE_DIMENSION_TEXTURE2D;
        const BUF: u32 = mh_d3d12_raw::types::D3D12_RESOURCE_DIMENSION_BUFFER;
        assert_eq!(
            wrapped_texture_gpu_va(0xB6CC_00000, TEX, true, false, 0),
            0xB6CC_00000
        );
        assert_eq!(
            wrapped_texture_gpu_va(0xB6CC_00000, TEX, false, true, 0),
            0xB6CC_00000
        );
        assert_eq!(
            wrapped_texture_gpu_va(0x1_0000_0000, TEX, false, false, 0xDEAD),
            0xDEAD
        );
        assert_eq!(
            wrapped_texture_gpu_va(0xB6CC_00000, BUF, true, true, 0xBEEF),
            0xBEEF
        );
        assert_eq!(wrapped_texture_gpu_va(0, TEX, true, true, 0xDEAD), 0xDEAD);
    }
}

#[cfg(test)]
#[path = "d3d12_host_mesh_tests.rs"]
mod mesh_gpu_tests;
