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

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::c_void;
use std::fmt::Write as _;
use std::mem::{offset_of, size_of};
use std::panic::AssertUnwindSafe;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use atole_amd_fallback::AmdPolicy;
use atole_shader_replace::{ApplyOptions, ApplyOutcome, Replacements};
use larp_shader::emit::{
    HostShader, StaticSampler, UserData, PROMOTED_TABLE_SRV_SPACE, ROOT_CBV_SPACE, SAMPLER_SPACE,
    SLOT_TABLES, USER_DATA_SPACE,
};
use larp_shader::{HwStage, RootType};
use mh_d3d12_raw::com::ComPtr;
use mh_d3d12_raw::guids::IID_ID3D12_ROOT_SIGNATURE;
use mh_d3d12_raw::loader::{RealD3D12, PfnD3D12SerializeVersionedRootSignature};
use mh_d3d12_raw::types::{D3D12CommandSignatureDesc, D3D12PipelineStateStreamDesc};
use mh_d3d12_raw::vtables::{ID3D12Device, ID3D12RootSignature, ID3DBlob};
use windows_sys::core::{GUID, HRESULT};
use windows_sys::Win32::Foundation::{E_FAIL, E_INVALIDARG, E_NOINTERFACE, E_NOTIMPL};

use crate::console_list::{self, ConsoleListDesc};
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

/// Leading `ID3D12Device` vtable slots in the private copy: 83 real PC slots
/// (Windows SDK 10.0.26100 `ID3D12Device14Vtbl`). The console layout has 160
/// slots (refs/vodka device.rs); slots beyond 83 are console-only and default
/// to a fail-closed logging stub unless explicitly hooked.
const VTABLE_SLOTS: usize = 160;
const PC_DEVICE_VTABLE_SLOTS: usize = 83;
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
const SLOT_GET_RESOURCE_ALLOCATION_INFO2: usize = 68;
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

/// Strips console-only resource flags and converts console swizzle layout
/// encodings (`0x100 | mode`) into a PC `D3D12_TEXTURE_LAYOUT` value.
fn sanitize_resource_desc(d: &mut mh_d3d12_raw::types::D3D12ResourceDesc) {
    d.flags &= 0x3f;
    // PC rejects a resource that is both depth/stencil and UAV.
    if d.flags & 0x6 == 0x6 {
        d.flags &= !0x4;
    }
    if d.layout > 1 {
        d.layout = if d.dimension == 1 { 1 } else { 0 };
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
fn host_flags_digest(
    vendor_id: u32,
    device_id: u32,
    device_name: &str,
    policy: &AmdPolicy,
    replacements_identity: Option<&[u8; 32]>,
    env: impl Fn(&str) -> Option<String>,
    shader_opt: u32,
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
    ];
    // Hosts whose lanes allow a wave32 retry (min <= 32) can produce a
    // different HostShader for the same console shader than a wave64-only
    // host. Encode only when true so existing wave64-native keys stay valid.
    if larp_shader::emit::host_wave32_supported() {
        parts.push("host_wave32_supported=true".to_owned());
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
    larp_shader::emit::set_host_wave32_supported(probe.wave_lane_count_min <= 32);
    larp_shader::emit::set_host_nvidia(probe.adapter.vendor_id == 0x10de);
    let _ = larp_shader::emit::set_host_rx_9000(probe.adapter.vendor_id, probe.adapter.device_id);
    // Portable VODKA view heap limits: the null view sits at 999_999 and the
    // title's view slots end at 1_000_000.
    larp_shader::emit::set_view_heap_limit(999_999);
    larp_shader::emit::set_view_title_limit(1_000_000);
    larp_shader::emit::sites::set_host_no_rt(policy.no_dxr);

    let mesh_plan = crate::mesh::uma_memory_plan(atole_mh::topology_cache_budget_bytes());
    logging::info(format_args!(
        "stage=mesh_memory_plan scratch_ring_slots={} scratch_mib={} upload_ring_max_mib={} topo_cache_mib={} total_mib={}",
        mesh_plan.scratch_ring_slots,
        mesh_plan.scratch_bytes >> 20,
        mesh_plan.upload_ring_max_bytes >> 20,
        mesh_plan.topology_cache_bytes >> 20,
        mesh_plan.total_bytes >> 20,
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
    );
    logging::info(format_args!(
        "stage=host_shader_flags digest={} translator={}",
        hex32(&flags),
        TRANSLATOR_VERSION
    ));

    // Prepare and install the patched device vtable before the title can call
    // any method on the returned pointer.
    let device_ptr = device.as_ptr();
    // SAFETY: `device` owns a live COM object whose first word is the vtable
    // pointer. We copy only the 83 real PC `ID3D12Device14Vtbl` entries (never
    // reading past the real table) and zero-pad the console-only tail.
    let original_vtable = unsafe {
        let orig_ptr = *(device_ptr as *const *const usize);
        let mut table = vec![0usize; VTABLE_SLOTS];
        ptr::copy_nonoverlapping(orig_ptr, table.as_mut_ptr(), PC_DEVICE_VTABLE_SLOTS);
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
    patched[..PC_DEVICE_VTABLE_SLOTS]
        .copy_from_slice(&original_vtable[..PC_DEVICE_VTABLE_SLOTS]);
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
        hook_console_unknown_pipeline as *const () as usize;
    patched[SLOT_CONSOLE_CREATE_SAMPLER_X] =
        hook_console_create_sampler_x as *const () as usize;
    patched[SLOT_CONSOLE_CREATE_COMPUTE_X] =
        hook_console_create_compute_x as *const () as usize;
    patched[SLOT_CONSOLE_UNKNOWN_PIPELINE_67] =
        hook_console_unknown_pipeline as *const () as usize;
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

    let state = HostState {
        device,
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
        "stage=host_vtable_patched slots={} orig_graphics=0x{:x} orig_compute=0x{:x} orig_stream=0x{:x} patched_graphics=0x{:x} patched_compute=0x{:x}",
        state.original_vtable.len(),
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
    if has(D3D12_SHADER_VISIBILITY_VERTEX) {
        flags |= D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT;
    } else {
        flags |= D3D12_ROOT_SIGNATURE_FLAG_DENY_VERTEX_SHADER_ROOT_ACCESS;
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
    // Mesh/amplification deny flags require a mesh-shader-capable device
    // (matching upstream `host.rs::root_flags`).
    if mesh_shaders {
        flags |= D3D12_ROOT_SIGNATURE_FLAG_DENY_AMPLIFICATION_SHADER_ROOT_ACCESS
            | D3D12_ROOT_SIGNATURE_FLAG_DENY_MESH_SHADER_ROOT_ACCESS;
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
}

fn add_table_range(
    ranges: &mut Vec<TableRange>,
    base: u32,
    count: u32,
    flags: u32,
    what: &str,
) -> Result<(), String> {
    if count == 0 {
        return Err(format!("{what} has zero descriptors"));
    }
    let end = base
        .checked_add(count)
        .ok_or_else(|| format!("{what} range overflows"))?;
    for existing in ranges.iter() {
        let existing_end = existing.base + existing.count;
        let overlaps = base < existing_end && existing.base < end;
        if overlaps {
            if existing.base == base && existing.count == count && existing.flags == flags {
                return Ok(());
            }
            return Err(format!(
                "{what} descriptor ranges overlap at registers {base}..{end} and {}..{existing_end}",
                existing.base
            ));
        }
    }
    ranges.push(TableRange {
        base,
        count,
        flags,
    });
    Ok(())
}

struct RootSignaturePlan {
    params: Vec<RootParameter1>,
    /// Boxed so each `DescriptorRange1` address stays stable while the vec
    /// grows; table parameters point at these allocations.
    #[allow(clippy::vec_box)]
    ranges: Vec<Box<DescriptorRange1>>,
    samplers: Vec<StaticSamplerDesc>,
    flags: u32,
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

    // One union root-constants parameter covering the widest stage user data.
    let max_user_dwords = stages
        .iter()
        .map(|(stage, _)| stage.user_data_dwords())
        .max()
        .unwrap_or(0);
    if max_user_dwords > 0 {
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
        let tabled = (kind == 1 && slot == SLOT_TABLES) || (kind == 2 && slot < 64);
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

    // Promoted table SRVs in PROMOTED_TABLE_SRV_SPACE (space2).
    let mut promoted_srv_ranges: Vec<TableRange> = Vec::new();
    for (stage, _) in stages {
        let (own_tables, bundled) = stage.table_srv_split();
        for &(t_reg, _, _, encoded_shape) in own_tables {
            add_table_range(
                &mut promoted_srv_ranges,
                u32::from(t_reg),
                1,
                table_srv_range_flags(std::iter::once(encoded_shape)),
                "promoted table SRV",
            )?;
        }
        if let Some((first_reg, count)) = stage.bundle_range() {
            add_table_range(
                &mut promoted_srv_ranges,
                u32::from(first_reg),
                u32::from(count),
                table_srv_range_flags(bundled.iter().map(|entry| entry.3)),
                "promoted bundle SRV",
            )?;
        }
    }
    for range in promoted_srv_ranges {
        ranges.push(Box::new(DescriptorRange1 {
            range_type: D3D12_DESCRIPTOR_RANGE_TYPE_SRV,
            num_descriptors: range.count,
            base_shader_register: range.base,
            register_space: PROMOTED_TABLE_SRV_SPACE,
            flags: range.flags,
            offset_in_descriptors_from_table_start: 0,
        }));
        let range_ptr: *const DescriptorRange1 = &**ranges.last().expect("range pushed");
        params.push(root_table_parameter(
            range_ptr,
            D3D12_SHADER_VISIBILITY_ALL,
        ));
    }

    // Promoted sampler tables in space2 (volatile descriptors).
    let mut promoted_sampler_ranges: Vec<TableRange> = Vec::new();
    for (stage, _) in stages {
        for &(s_reg, _, _, count) in &stage.promoted_samplers {
            add_table_range(
                &mut promoted_sampler_ranges,
                u32::from(s_reg),
                u32::from(count),
                D3D12_DESCRIPTOR_RANGE_FLAG_DESCRIPTORS_VOLATILE,
                "promoted sampler table",
            )?;
        }
    }
    for range in promoted_sampler_ranges {
        ranges.push(Box::new(DescriptorRange1 {
            range_type: D3D12_DESCRIPTOR_RANGE_TYPE_SAMPLER,
            num_descriptors: range.count,
            base_shader_register: range.base,
            register_space: PROMOTED_TABLE_SRV_SPACE,
            flags: range.flags,
            offset_in_descriptors_from_table_start: 0,
        }));
        let range_ptr: *const DescriptorRange1 = &**ranges.last().expect("range pushed");
        params.push(root_table_parameter(
            range_ptr,
            D3D12_SHADER_VISIBILITY_ALL,
        ));
    }

    // Promoted table UAVs in space2: one contiguous range per stage when
    // multiple entries exist, matching upstream `host.rs`.
    let mut promoted_uav_ranges: Vec<TableRange> = Vec::new();
    for (stage, _) in stages {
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
            "promoted table UAV",
        )?;
    }
    for range in promoted_uav_ranges {
        ranges.push(Box::new(DescriptorRange1 {
            range_type: D3D12_DESCRIPTOR_RANGE_TYPE_UAV,
            num_descriptors: range.count,
            base_shader_register: range.base,
            register_space: PROMOTED_TABLE_SRV_SPACE,
            flags: range.flags,
            offset_in_descriptors_from_table_start: 0,
        }));
        let range_ptr: *const DescriptorRange1 = &**ranges.last().expect("range pushed");
        params.push(root_table_parameter(
            range_ptr,
            D3D12_SHADER_VISIBILITY_ALL,
        ));
    }

    // Union of static samplers by register index; differing declarations for
    // the same index are a hard error.
    let mut static_by_index: BTreeMap<usize, StaticSamplerDesc> = BTreeMap::new();
    for (stage, _) in stages {
        for (index, sampler) in stage.static_samplers.iter().enumerate() {
            let desc = static_sampler_desc(index as u32, sampler);
            match static_by_index.get(&index) {
                Some(existing) if !same_static_sampler(existing, &desc) => {
                    return Err(format!(
                        "static sampler s{index} conflicts between pipeline stages"
                    ));
                }
                Some(_) => {}
                None => {
                    static_by_index.insert(index, desc);
                }
            }
        }
    }
    let samplers: Vec<StaticSamplerDesc> = static_by_index.into_values().collect();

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
    let hr = unsafe {
        create(
            host.device.as_ptr().cast::<c_void>(),
            0,
            ptr.cast::<c_void>(),
            len,
            &IID_ID3D12_ROOT_SIGNATURE,
            &mut raw,
        )
    };
    if hr < 0 || raw.is_null() {
        return Err(format!("CreateRootSignature failed (0x{:08x})", hr as u32));
    }
    // SAFETY: CreateRootSignature returned one owning reference.
    unsafe { ComPtr::<ID3D12RootSignature>::from_raw(raw.cast::<ID3D12RootSignature>()) }
        .ok_or_else(|| "null root signature".to_owned())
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
    _root_keepalive: Arc<HostRootSignatureKeepAlive>,
    pub is_compute: bool,
    pub has_user_data: bool,
    pub root_bindings: std::collections::HashMap<(u8, u8), u32>,
    pub user_constants: std::collections::HashMap<(u8, u32), Vec<u32>>,
}

fn build_pso_root_binding(
    stages: &[(&HostShader, u32)],
    host_root: usize,
    is_compute: bool,
    root_keepalive: Arc<HostRootSignatureKeepAlive>,
) -> PsoRootBinding {
    let max_user_dwords = stages
        .iter()
        .map(|(stage, _)| stage.user_data_dwords())
        .max()
        .unwrap_or(0);
    let has_user_data = max_user_dwords > 0;
    let mut next = if has_user_data { 1u32 } else { 0u32 };
    let mut unique: BTreeSet<(u8, u8)> = BTreeSet::new();
    for (stage, _) in stages {
        for &slot in &stage.root_cbvs {
            unique.insert((slot, 0));
        }
        for &slot in &stage.root_srvs {
            unique.insert((slot, 1));
        }
        for &slot in &stage.root_uavs {
            unique.insert((slot, 2));
        }
    }
    let mut root_bindings = std::collections::HashMap::new();
    for (slot, kind) in unique {
        root_bindings.insert((slot, kind), next);
        next = next.saturating_add(1);
    }
    let mut user_constants: std::collections::HashMap<(u8, u32), Vec<u32>> =
        std::collections::HashMap::new();
    for (stage, _) in stages {
        for entry in &stage.user_data {
            if matches!(entry.root, larp_shader::RootType::Constants) {
                let list = user_constants
                    .entry((entry.slot, entry.dword))
                    .or_default();
                if !list.contains(&entry.index) {
                    list.push(entry.index);
                }
            }
        }
    }
    PsoRootBinding {
        host_root,
        _root_keepalive: root_keepalive,
        is_compute,
        has_user_data,
        root_bindings,
        user_constants,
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
    ));
    pso_root_bindings()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(pso as usize, binding);
}

#[derive(Default)]
struct ListRootContext {
    binding: Option<Arc<PsoRootBinding>>,
    title_graphics_rs: usize,
    title_compute_rs: usize,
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
    list_root_contexts()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entry(pc as usize)
        .or_default()
        .binding = binding;
}

/// Forgets all cached native root-binding state for a command list (called on
/// `Reset` so a later recording never reuses the previous PSO's mapping).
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

fn create_root_signature_for_stages(
    host: &HostState,
    stages: &[(&HostShader, u32)],
    is_compute: bool,
) -> Result<ComPtr<ID3D12RootSignature>, String> {
    let mesh_shaders = host.probe.mesh_shader_tier != 0;
    let plan = build_root_signature_plan(stages, is_compute, mesh_shaders)?;
    create_root_signature_from_plan(host, &plan)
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

fn log_pso_created_and_summary(host: &HostState, kind: &str) {
    let count = {
        let mut runtime = host.runtime.lock().unwrap_or_else(|e| e.into_inner());
        runtime.counters.pso_created += 1;
        runtime.counters.pso_created
    };
    logging::info(format_args!(
        "stage=pso_created kind={kind} count={count}"
    ));
    log_summary(host);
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

fn translate_shader(stage: &str, bytes: &[u8], host: &HostState) -> Result<HostShader, String> {
    let hash = blake3::hash(bytes);
    translate_shader_hashed(stage, bytes, &hash, host)
}

fn translate_shader_hashed(
    stage: &str,
    bytes: &[u8],
    hash: &blake3::Hash,
    host: &HostState,
) -> Result<HostShader, String> {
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
    if let Some(shader) = cached_host {
        counters.cached += 1;
        logging::info(format_args!(
            "stage=shader_cached hash={hash_hex} stage={stage}"
        ));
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
                        logging::warn(format_args!(
                            "stage=shader_replace_refused hash={hash_hex} stage={stage} reason=\"{}\" count={}",
                            sanitize_reason(&reason),
                            counters.refused,
                        ));
                    }
                    ApplyOutcome::NotPresent => {}
                }
            }
            if guarded {
                counters.guarded += 1;
            }
            counters.translated += 1;
            logging::info(format_args!(
                "stage=shader_translated hash={hash_hex} stage={stage} translated=1 replaced={} guarded={} miss={} refused={}",
                u8::from(replaced),
                u8::from(guarded),
                u8::from(miss),
                u8::from(refused),
            ));
            let payload = encode_host_shader(&shader);
            let store_failed = match cache.as_mut() {
                Some(cache) => cache.put(key, &payload).is_err(),
                None => false,
            };
            if store_failed {
                counters.cache_store_failures += 1;
                logging::warn(format_args!(
                    "stage=shader_cache_store_failed hash={hash_hex} stage={stage}"
                ));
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
                                logging::warn(format_args!(
                                    "stage=shader_replace_refused hash={hash_hex} stage={stage} reason=\"{}\" count={}",
                                    sanitize_reason(&reason),
                                    counters.refused,
                                ));
                            }
                            ApplyOutcome::NotPresent => {}
                        }
                    } else {
                        replacements.untranslated(&hash_hex, stage, &opts);
                    }
                }
            }
            if let Some((shader, miss)) = recovered {
                if guarded {
                    counters.guarded += 1;
                }
                counters.translated += 1;
                logging::info(format_args!(
                    "stage=shader_translated hash={hash_hex} stage={stage} translated=1 replaced=1 guarded={} miss={} via=without_translation",
                    u8::from(guarded),
                    u8::from(miss),
                ));
                let payload = encode_host_shader(&shader);
                let store_failed = match cache.as_mut() {
                    Some(cache) => cache.put(key, &payload).is_err(),
                    None => false,
                };
                if store_failed {
                    counters.cache_store_failures += 1;
                    logging::warn(format_args!(
                        "stage=shader_cache_store_failed hash={hash_hex} stage={stage}"
                    ));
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

    let original: unsafe extern "system" fn(
        *mut c_void,
        *const GraphicsPipelineStateDesc,
        *const GUID,
        *mut *mut c_void,
    ) -> HRESULT = unsafe { std::mem::transmute(host.orig_graphics_pso) };
    // SAFETY: `this` is the real device, `local` is a full valid descriptor
    // pointing at translated DXIL buffers and our root signature that all
    // stay alive until this call returns.
    let hr = unsafe { original(this, &local as *const _, riid, out) };
    if hr < 0 {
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
                register_pso_root_binding(pso, &stages, root, false);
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
            register_pso_root_binding(
                pso,
                &[(&shader, D3D12_SHADER_VISIBILITY_ALL)],
                root,
                true,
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
        _ => None,
    }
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
        // Console AS/MS stream: shift to PC AS=24 / MS=25 and let the in-process
        // mesh bridge own conversion and emulated pipeline state creation.
        let mut words: Vec<u64> = Vec::new();
        for it in &items {
            // SAFETY: `it.ptr..it.ptr+it.size` is inside the caller's stream.
            let mut raw = unsafe { std::slice::from_raw_parts(it.ptr, it.size) }.to_vec();
            if it.typ == 23 || it.typ == 24 {
                let pc_type = if it.typ == 23 { 24u32 } else { 25u32 };
                raw[0..4].copy_from_slice(&pc_type.to_le_bytes());
            }
            append_stream_words(&mut words, &raw);
        }
        let remapped = D3D12PipelineStateStreamDesc {
            size_in_bytes: words.len() * 8,
            p_pipeline_state_subobject_stream: words.as_mut_ptr().cast(),
        };
        // SAFETY: `remapped` points at aligned words live for this call; the
        // bridge parses PC subobjects and routes MS to atole-mh.
        return unsafe { mh_bridge::handle_create_pipeline_state(this, &remapped, riid, out) };
    }

    let mut shaders: Vec<HostShader> = Vec::new();
    let mut visibilities: Vec<u32> = Vec::new();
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
    let root_ptr = root.as_ptr() as usize as u64;
    let mut words: Vec<u64> = Vec::new();
    let mut wrote_root = false;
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
        } else {
            if it.typ == 14 && it.size >= 8 {
                // SAFETY: `it.ptr..it.ptr+it.size` is inside the caller's stream.
                let value = unsafe { *(it.ptr.add(4) as *const u32) };
                if value > 4 {
                    logging::warn(format_args!(
                        "stage=console_pso_topology value={value} stream_size={}",
                        it.size
                    ));
                }
            }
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
    let original: unsafe extern "system" fn(
        *mut c_void,
        *const D3D12PipelineStateStreamDesc,
        *const GUID,
        *mut *mut c_void,
    ) -> HRESULT = unsafe { std::mem::transmute(host.original_vtable[SLOT_CREATE_PIPELINE_STATE]) };
    // SAFETY: all pointed-to buffers (`words`, translated DXIL, root signature)
    // stay alive across the synchronous call.
    let hr = unsafe { original(this, &pc_desc, riid, out) };
    let kind = if is_compute { "compute" } else { "graphics" };
    if hr < 0 {
        if std::env::var_os("ATOLE_D3D12_DEBUG").is_some() {
            for message in crate::dxil_validation::info_queue_messages(this) {
                logging::warn(format_args!("stage=pso_debug {message}"));
            }
        }
        log_pso_failure_and_summary(host, &first_hash_hex, kind, hr, "CreatePipelineState");
    } else {
        if !out.is_null() && !(*out).is_null() {
            // SAFETY: `out` is a valid out pointer written by the original call.
            let pso = unsafe { *out };
            register_pso_root_binding(pso, &stages, root, is_compute);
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
            unsafe { *out } as usize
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
/// `unknown_pipeline`): fail closed with `E_NOTIMPL`.
unsafe extern "system" fn hook_console_unknown_pipeline(
    _this: *mut c_void,
    _desc: *const c_void,
    _iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    if !out.is_null() {
        // SAFETY: caller's writable COM out pointer.
        unsafe { *out = ptr::null_mut() };
    }
    logging::warn(format_args!("stage=console_unknown_pipeline"));
    windows_sys::Win32::Foundation::E_NOTIMPL
}

/// Console slot 61 `CreateSamplerX` (27-dword console sampler description).
/// Not yet translated; log and accept without creating a PC sampler.
unsafe extern "system" fn hook_console_create_sampler_x(
    _this: *mut c_void,
    desc: *const [u32; 27],
    handle: u64,
) {
    static COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = COUNT.fetch_add(1, Ordering::Relaxed);
    if trace_mesh_hooks() && n < 8 {
        let w = if desc.is_null() {
            [0u32; 27]
        } else {
            // SAFETY: non-null 27-dword console sampler description.
            unsafe { *desc }
        };
        logging::info(format_args!(
            "stage=trace_desc op=sampler_x handle=0x{handle:x} words={w:08x?}"
        ));
    }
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
/// views over title-placed memory. Logged for now; the descriptors are not yet
/// translated to host views.
unsafe extern "system" fn hook_console_create_placed_srv(
    _this: *mut c_void,
    resource_desc: *const [u32; 14],
    view_desc: *const [u32; 16],
    handle: u64,
) {
    static COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = COUNT.fetch_add(1, Ordering::Relaxed);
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
    if trace_mesh_hooks() && n < 8 {
        logging::info(format_args!(
            "stage=trace_desc op=placed_srv resource_desc=0x{:x} rwords={rwords:08x?} view_desc=0x{:x} vwords={vwords:08x?} handle=0x{handle:x} count={n}",
            resource_desc as usize, view_desc as usize
        ));
    }
}

/// Console slot 71 `CreatePlacedUnorderedAccessView` (see slot 70).
unsafe extern "system" fn hook_console_create_placed_uav(
    _this: *mut c_void,
    resource_desc: *const [u32; 14],
    view_desc: *const [u32; 16],
    handle: u64,
) {
    static COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = COUNT.fetch_add(1, Ordering::Relaxed);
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
    if trace_mesh_hooks() && n < 8 {
        logging::info(format_args!(
            "stage=trace_desc op=placed_uav resource_desc=0x{:x} rwords={rwords:08x?} view_desc=0x{:x} vwords={vwords:08x?} handle=0x{handle:x} count={n}",
            resource_desc as usize, view_desc as usize
        ));
    }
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
    if !out.is_null() {
        // SAFETY: caller's writable COM out pointer.
        unsafe { *out = ptr::null_mut() };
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
    // SAFETY: forwarded to the PC CreateCommittedResource with sanitized
    // descriptions and a legacy initial state.
    let mut hr = unsafe { original(this, heap, heap_flags_h, desc_ptr, state, clear, iid, out) };
    if hr >= 0 && !out.is_null() {
        if let Err(error) = unsafe { allocate_title_resource_memory(this, heap, desc_ptr) } {
            // SAFETY: original succeeded and returned a live host resource in `out`.
            release_com_resource(unsafe { *out });
            // SAFETY: out is writable.
            unsafe { *out = ptr::null_mut() };
            hr = error;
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
    let host = match host() {
        Ok(host) => host,
        Err(_) => return E_FAIL,
    };
    // Console resource description matches the PC 56-byte layout.
    // SAFETY: caller passes a readable resource description.
    let mut d = unsafe { *(desc as *const mh_d3d12_raw::types::D3D12ResourceDesc) };
    let console_flags = d.flags;
    // Host only accepts PC resource flags/layouts; drop console-only encodings.
    sanitize_resource_desc(&mut d);
    let heap = mh_d3d12_raw::types::D3D12HeapProperties {
        typ: mh_d3d12_raw::types::D3D12_HEAP_TYPE_DEFAULT,
        cpu_page_property: 0,
        memory_pool_preference: 0,
        creation_node_mask: 1,
        visible_node_mask: 1,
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
    let mut created = ptr::null_mut();
    // SAFETY: `this` is the real PC device, `heap`/`d` are valid host
    // descriptions and `created` is a writable out pointer. The console
    // resource IID is replaced by the host ID3D12Resource IID.
    let hr = unsafe {
        original(
            this,
            &heap,
            0,
            &d,
            mh_d3d12_raw::types::D3D12_RESOURCE_STATE_COMMON,
            clear,
            &mh_d3d12_raw::guids::IID_ID3D12_RESOURCE,
            &mut created,
        )
    };
    if hr >= 0 && !created.is_null() {
        // SAFETY: `out` is the caller's writable out pointer.
        unsafe { *out = created };
        crate::mh_bridge::register_title_va_backing(address, d.width, created, &d);
        if trace_mesh_hooks() {
            logging::info(format_args!(
                "stage=console_create_at_address_ok address=0x{address:x} width={} dim={} flags=0x{console_flags:x} layout={layout} out=0x{:x} gpu_va=0x{:x}",
                d.width, d.dimension, created as usize, unsafe { resource_gpu_va(created) }
            ));
        }
        return windows_sys::Win32::Foundation::S_OK;
    }
    logging::warn(format_args!(
        "stage=console_create_at_address_failed hr=0x{:08x} address=0x{address:x} dim={} width={} flags=0x{console_flags:x}",
        hr as u32, d.dimension, d.width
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

/// Console slot 108 `GetResourceAllocationInfo2`: translates the console
/// hidden-sret ABI to PC `ID3D12Device8::GetResourceAllocationInfo2` (slot 68)
/// with sanitized resource descriptions.
unsafe extern "system" fn hook_console_get_resource_allocation_info2(
    out: *mut AllocationInfo,
    this: *mut c_void,
    visible_node_mask: u32,
    count: u32,
    descs: *const mh_d3d12_raw::types::D3D12ResourceDesc1,
    each: *mut AllocationInfo1,
) -> *mut AllocationInfo {
    if !out.is_null() {
        // SAFETY: caller's writable hidden-sret output.
        unsafe {
            *out = AllocationInfo {
                size_in_bytes: u64::MAX,
                alignment: 0,
            }
        };
    }
    let host = match host() {
        Ok(host) => host,
        Err(_) => return out,
    };
    let sanitized: Option<Vec<mh_d3d12_raw::types::D3D12ResourceDesc1>> =
        if descs.is_null() || count == 0 {
            None
        } else {
            // SAFETY: caller passes `count` readable D3D12_RESOURCE_DESC1s.
            let slice = unsafe { std::slice::from_raw_parts(descs, count as usize) };
            Some(
                slice
                    .iter()
                    .map(|d| {
                        let mut d = *d;
                        d.flags &= 0x3f;
                        if d.flags & 0x6 == 0x6 {
                            d.flags &= !0x4;
                        }
                        if d.layout > 1 {
                            d.layout = if d.dimension == 1 { 1 } else { 0 };
                        }
                        d
                    })
                    .collect(),
            )
        };
    let desc_ptr = sanitized.as_ref().map_or(descs, Vec::as_ptr);
    if trace_mesh_hooks() {
        let first = sanitized.as_ref().and_then(|v| v.first()).copied();
        logging::info(format_args!(
            "stage=trace_resource op=alloc_info2 this=0x{:x} visible={visible_node_mask} count={count} first={:?}",
            this as usize,
            first.map(|d| (d.dimension, d.width, d.height, d.format, d.layout, d.flags, d.alignment))
        ));
    }
    // PC method keeps `this` in rcx and the hidden sret pointer in rdx.
    let original: unsafe extern "system" fn(
        *mut c_void,
        *mut AllocationInfo,
        u32,
        u32,
        *const mh_d3d12_raw::types::D3D12ResourceDesc1,
        *mut AllocationInfo1,
    ) -> *mut AllocationInfo =
        unsafe { std::mem::transmute(host.original_vtable[SLOT_GET_RESOURCE_ALLOCATION_INFO2]) };
    // SAFETY: forwarded to the real device method with sanitized descriptions
    // and valid caller output buffers.
    let _ = unsafe {
        original(
            this,
            out,
            visible_node_mask,
            count,
            desc_ptr,
            each,
        )
    };
    if !out.is_null() && unsafe { (*out).size_in_bytes } == u64::MAX {
        if let Some(v) = sanitized.as_ref() {
            if !v.is_empty() && v.iter().any(|d| d.flags != 0) {
                let stripped: Vec<mh_d3d12_raw::types::D3D12ResourceDesc1> = v
                    .iter()
                    .map(|d| {
                        let mut d = *d;
                        d.flags = 0;
                        d
                    })
                    .collect();
                let mut retry = AllocationInfo::default();
                // SAFETY: same live device and descriptions with PC-compatible
                // flags on the allocation-info fallback path.
                let _ = unsafe {
                    original(
                        this,
                        &mut retry,
                        visible_node_mask,
                        count,
                        stripped.as_ptr(),
                        each,
                    )
                };
                if retry.size_in_bytes != u64::MAX && retry.size_in_bytes != 0 {
                    // SAFETY: `out` was checked non-null above.
                    unsafe { *out = retry };
                    if trace_mesh_hooks() {
                        logging::info(format_args!(
                            "stage=alloc_info2_flags_stripped fmt={} size={}",
                            v[0].format, retry.size_in_bytes
                        ));
                    }
                }
            }
        }
    }
    if trace_mesh_hooks() && !out.is_null() {
        // SAFETY: original filled out on success.
        let info = unsafe { *out };
        logging::info(format_args!(
            "stage=trace_resource op=alloc_info2_done size={} alignment=0x{:x}",
            info.size_in_bytes, info.alignment
        ));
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

/// Keeps title allocator pointers alive for this bring-up pass. Resource
/// wrappers do not yet exist to call `XMemFree` when the title releases the
/// corresponding `ID3D12Resource`.
fn title_resource_allocations() -> &'static std::sync::Mutex<Vec<(usize, u64)>> {
    static ALLOCATIONS: std::sync::OnceLock<std::sync::Mutex<Vec<(usize, u64)>>> =
        std::sync::OnceLock::new();
    ALLOCATIONS.get_or_init(|| std::sync::Mutex::new(Vec::new()))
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
/// the console runtime. Returns `Err(E_OUTOFMEMORY)` if the title allocator
/// refuses the allocation (the caller releases the host resource).
unsafe fn allocate_title_resource_memory(
    this: *mut c_void,
    heap: *const mh_d3d12_raw::types::D3D12HeapProperties,
    desc: *const mh_d3d12_raw::types::D3D12ResourceDesc,
) -> Result<(), HRESULT> {
    let Some(info) = (unsafe { resource_allocation_info(this, desc) }) else {
        return Ok(());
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
    if let Ok(mut list) = title_resource_allocations().lock() {
        list.push((ptr as usize, attributes));
    }
    if trace_mesh_hooks() {
        logging::info(format_args!(
            "stage=title_resource_memory ptr=0x{:x} size={} align=0x{:x} attributes=0x{attributes:x}",
            ptr as usize, info.size_in_bytes, info.alignment
        ));
    }
    Ok(())
}

use crate::hle::xmem::XMemAlloc as CrateXMemAlloc;

/// Slot 25 `GetResourceAllocationInfo`: returns a 16-byte struct via the
/// hidden sret pointer in `rcx`; logs the request and result.
unsafe extern "system" fn hook_get_resource_allocation_info(
    out: *mut AllocationInfo,
    this: *mut c_void,
    visible_node_mask: u32,
    count: u32,
    descs: *const mh_d3d12_raw::types::D3D12ResourceDesc,
) {
    let host = match host() {
        Ok(host) => host,
        Err(_) => return,
    };
    // The PC COM method keeps `this` in rcx and passes the hidden sret
    // pointer in rdx; the console layout used by the title has the hidden
    // out-pointer in rcx and `this` in rdx.
    let original: unsafe extern "system" fn(
        *mut c_void,
        *mut AllocationInfo,
        u32,
        u32,
        *const mh_d3d12_raw::types::D3D12ResourceDesc,
    ) = unsafe {
        std::mem::transmute(host.original_vtable[SLOT_GET_RESOURCE_ALLOCATION_INFO])
    };
    if trace_mesh_hooks() {
        let first = if descs.is_null() || count == 0 {
            None
        } else {
            // SAFETY: caller passes `count` readable descriptions.
            Some(unsafe { *descs })
        };
        logging::info(format_args!(
            "stage=trace_resource op=alloc_info this=0x{:x} orig=0x{:x} visible={visible_node_mask} count={count} desc={:?} descs_ptr=0x{:x}",
            this as usize,
            original as usize,
            first.map(|d| (d.dimension, d.width, d.height, d.depth_or_array_size, d.mip_levels, d.format, d.sample_desc.count, d.sample_desc.quality, d.layout, d.flags, d.alignment)),
            descs as usize
        ));
    }
    if !out.is_null() {
        // SAFETY: sret buffer is the caller's writable output.
        unsafe { *out = AllocationInfo::default() };
    }
    // The console description carries console-only resource flags that the
    // PC runtime rejects (returning a zero allocation). Mask them out before
    // asking the host for the footprint.
    let sanitized: Option<Vec<mh_d3d12_raw::types::D3D12ResourceDesc>> =
        if descs.is_null() || count == 0 {
            None
        } else {
            // SAFETY: caller passes `count` readable descriptions.
            let slice = unsafe { std::slice::from_raw_parts(descs, count as usize) };
            Some(
                slice
                    .iter()
                    .map(|d| {
                        let mut d = *d;
                        sanitize_resource_desc(&mut d);
                        d
                    })
                    .collect(),
            )
        };
    let desc_ptr = sanitized
        .as_ref()
        .map_or(descs, |v| v.as_ptr());
    // Console `GetResourceAllocationInfo` passes `(visible_node_mask, count)`;
    // the PC method keeps `this` in rcx, the hidden sret pointer in rdx and
    // takes `(VisibleMask, NumResourceDescs, pResourceDescs)` after that.
    // SAFETY: forwarded with the PC ABI (`this` first, sret pointer second,
    // visible mask / count in the next integer registers) and sanitized
    // descriptions.
    unsafe { original(this, out, visible_node_mask, count, desc_ptr) };
    // Some console descriptions carry PC-incompatible flags for a format
    // (for example format 86 B5G5R5A1_UNORM with ALLOW_RENDER_TARGET or
    // ALLOW_UNORDERED_ACCESS): the PC runtime then returns UINT64_MAX while
    // the debug layer returns a valid allocation. Retry once with the flags
    // removed so the title does not take its unimplemented console fallback.
    if !out.is_null() && unsafe { (*out).size_in_bytes } == u64::MAX {
        if let Some(v) = sanitized.as_ref() {
            if !v.is_empty() && v.iter().any(|d| d.flags != 0) {
                let mut stripped: Vec<mh_d3d12_raw::types::D3D12ResourceDesc> = v
                    .iter()
                    .map(|d| {
                        let mut d = *d;
                        d.flags = 0;
                        d
                    })
                    .collect();
                let mut retry = AllocationInfo::default();
                // SAFETY: `this` is the live device; `retry` and stripped
                // descriptions are writable/readable for the call.
                unsafe {
                    original(
                        this,
                        &mut retry,
                        visible_node_mask,
                        count,
                        stripped.as_mut_ptr(),
                    )
                };
                if retry.size_in_bytes != u64::MAX && retry.size_in_bytes != 0 {
                    // SAFETY: `out` was checked non-null above.
                    unsafe { *out = retry };
                    if trace_mesh_hooks() {
                        logging::info(format_args!(
                            "stage=alloc_info_flags_stripped fmt={} size={}",
                            v[0].format, retry.size_in_bytes
                        ));
                    }
                }
            }
        }
    }
    if trace_mesh_hooks() && !out.is_null() {
        // SAFETY: out is writable and was just filled by the original call.
        let info = unsafe { *out };
        logging::info(format_args!(
            "stage=trace_resource op=alloc_info_done size={} alignment=0x{:x}",
            info.size_in_bytes, info.alignment
        ));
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
    let mut hr = unsafe {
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
    };
    if hr >= 0 && !out.is_null() {
        if let Err(error) = unsafe { allocate_title_resource_memory(this, heap, desc_ptr) } {
            // SAFETY: original succeeded and returned a live host resource in `out`.
            release_com_resource(unsafe { *out });
            // SAFETY: out is writable.
            unsafe { *out = ptr::null_mut() };
            hr = error;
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
    let hr = unsafe { original(this, heap, offset, desc_ptr, initial_state, clear, iid, out) };
    if trace_mesh_hooks() || hr < 0 {
        logging::info(format_args!(
            "stage=trace_resource op=create_placed_done hr=0x{:08x} out=0x{:x}",
            hr as u32,
            if out.is_null() { 0 } else { (unsafe { *out }) as usize }
        ));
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
    // as the CPU handle base the title expects.
    let placement_address = if d.is_some() && crate::console_list::newer_layout() {
        // SAFETY: the newer console ABI passes the 32-byte extended
        // description; reading the second 8 bytes stays inside it.
        unsafe { *((desc as *const u8).add(16) as *const u64) }
    } else {
        0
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
            "stage=create_descriptor_heap hr=0x{:08x} type={} count={} flags=0x{:x} node_mask={} placement=0x{:x} increment={} out=0x{:x}",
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
    hr
}

fn readable_range(addr: u64, len: usize) -> bool {
    if addr == 0 || len == 0 {
        return false;
    }
    use windows_sys::Win32::System::Memory::{
        VirtualQuery, MEMORY_BASIC_INFORMATION, MEM_COMMIT, PAGE_GUARD, PAGE_NOACCESS,
    };
    const READABLE: u32 = 0x02 | 0x04 | 0x08 | 0x20 | 0x40 | 0x80;
    let Some(end) = (addr as usize).checked_add(len) else {
        return false;
    };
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
            || info.Protect & READABLE == 0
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
            logging::info(format_args!(
                "stage=cbv_shadow_created location=0x{raw_location:x} size={size} resource=0x{:x} gpu_va=0x{gpu_va:x}",
                resource as usize
            ));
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

unsafe extern "system" fn hook_create_constant_buffer_view(
    this: *mut c_void,
    desc: *const c_void,
    dest: u64,
) {
    let host = match host() {
        Ok(host) => host,
        Err(_) => return,
    };
    let original: unsafe extern "system" fn(*mut c_void, *const c_void, u64) =
        unsafe { std::mem::transmute(host.original_vtable[SLOT_CREATE_CONSTANT_BUFFER_VIEW]) };
    let mut local = [0u32; 4];
    if !desc.is_null() {
        // SAFETY: non-null descriptor pointer passed by the caller.
        local = unsafe { *(desc as *const [u32; 4]) };
    }
    let raw_location = u64::from(local[0]) | (u64::from(local[1]) << 32);
    let mut size = local[2];
    let aligned_size = if size == 0 {
        0
    } else {
        (size + 255) & !255
    };
    if aligned_size != size {
        logging::info(format_args!(
            "stage=cbv_size_adjusted from={size} to={aligned_size}"
        ));
        size = aligned_size;
    }
    let translated_location = crate::mh_bridge::translate_title_va(raw_location);
    let direct_location = translated_location.filter(|location| location % 256 == 0);
    let location = if let Some(translated) = direct_location {
        translated
    } else if raw_location != 0 && size != 0 {
        match unsafe { shadow_cbv_buffer(host, raw_location, u64::from(size)) } {
            Some(shadowed) => shadowed,
            None => raw_location,
        }
    } else {
        raw_location
    };
    local[0] = location as u32;
    local[1] = (location >> 32) as u32;
    local[2] = size;
    if trace_mesh_hooks() {
        logging::info(format_args!(
            "stage=trace_desc op=cbv this=0x{:x} desc=0x{:x} local={local:08x?} raw_location=0x{raw_location:x} location=0x{location:x} title_translated={} dest=0x{dest:x}->0x{:x}",
            this as usize,
            desc as usize,
            translated_location.is_some(),
            translate_descriptor(dest)
        ));
    }
    // SAFETY: forwarded with a translated destination descriptor handle and
    // a 256-byte-aligned CBV size/address.
    unsafe { original(this, local.as_ptr().cast(), translate_descriptor(dest)) };
    if trace_mesh_hooks() {
        logging::info(format_args!("stage=trace_desc op=cbv_done"));
    }
}

unsafe extern "system" fn hook_create_shader_resource_view(
    this: *mut c_void,
    resource: *mut c_void,
    desc: *const c_void,
    dest: u64,
) {
    let host = match host() {
        Ok(host) => host,
        Err(_) => return,
    };
    let original: unsafe extern "system" fn(*mut c_void, *mut c_void, *const c_void, u64) =
        unsafe { std::mem::transmute(host.original_vtable[SLOT_CREATE_SHADER_RESOURCE_VIEW]) };
    if trace_mesh_hooks() {
        logging::info(format_args!(
            "stage=trace_desc op=srv this=0x{:x} resource=0x{:x} dest=0x{dest:x}->0x{:x}",
            this as usize,
            resource as usize,
            translate_descriptor(dest)
        ));
    }
    // SAFETY: forwarded with a translated destination descriptor handle.
    unsafe { original(this, resource, desc, translate_descriptor(dest)) };
}

unsafe extern "system" fn hook_create_unordered_access_view(
    this: *mut c_void,
    resource: *mut c_void,
    counter: *mut c_void,
    desc: *const c_void,
    dest: u64,
) {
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
    if trace_mesh_hooks() {
        logging::info(format_args!(
            "stage=trace_desc op=uav this=0x{:x} resource=0x{:x} counter=0x{:x} dest=0x{dest:x}->0x{:x}",
            this as usize,
            resource as usize,
            counter as usize,
            translate_descriptor(dest)
        ));
    }
    // SAFETY: forwarded with a translated destination descriptor handle.
    unsafe { original(this, resource, counter, desc, translate_descriptor(dest)) };
}

unsafe extern "system" fn hook_create_render_target_view(
    this: *mut c_void,
    resource: *mut c_void,
    desc: *const c_void,
    dest: u64,
) {
    let host = match host() {
        Ok(host) => host,
        Err(_) => return,
    };
    let original: unsafe extern "system" fn(*mut c_void, *mut c_void, *const c_void, u64) =
        unsafe { std::mem::transmute(host.original_vtable[SLOT_CREATE_RENDER_TARGET_VIEW]) };
    if trace_mesh_hooks() {
        logging::info(format_args!(
            "stage=trace_desc op=rtv this=0x{:x} resource=0x{:x} dest=0x{dest:x}->0x{:x}",
            this as usize,
            resource as usize,
            translate_descriptor(dest)
        ));
    }
    // SAFETY: forwarded with a translated destination descriptor handle.
    unsafe { original(this, resource, desc, translate_descriptor(dest)) };
}

unsafe extern "system" fn hook_create_depth_stencil_view(
    this: *mut c_void,
    resource: *mut c_void,
    desc: *const c_void,
    dest: u64,
) {
    let host = match host() {
        Ok(host) => host,
        Err(_) => return,
    };
    let original: unsafe extern "system" fn(*mut c_void, *mut c_void, *const c_void, u64) =
        unsafe { std::mem::transmute(host.original_vtable[SLOT_CREATE_DEPTH_STENCIL_VIEW]) };
    if trace_mesh_hooks() {
        logging::info(format_args!(
            "stage=trace_desc op=dsv this=0x{:x} resource=0x{:x} dest=0x{dest:x}->0x{:x}",
            this as usize,
            resource as usize,
            translate_descriptor(dest)
        ));
    }
    // SAFETY: forwarded with a translated destination descriptor handle.
    unsafe { original(this, resource, desc, translate_descriptor(dest)) };
}

unsafe extern "system" fn hook_create_sampler(
    this: *mut c_void,
    desc: *const c_void,
    dest: u64,
) {
    let host = match host() {
        Ok(host) => host,
        Err(_) => return,
    };
    let original: unsafe extern "system" fn(*mut c_void, *const c_void, u64) =
        unsafe { std::mem::transmute(host.original_vtable[SLOT_CREATE_SAMPLER]) };
    if trace_mesh_hooks() {
        logging::info(format_args!(
            "stage=trace_desc op=sampler this=0x{:x} dest=0x{dest:x}->0x{:x}",
            this as usize,
            translate_descriptor(dest)
        ));
    }
    // SAFETY: forwarded with a translated destination descriptor handle.
    unsafe { original(this, desc, translate_descriptor(dest)) };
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
        )
    };
}

unsafe extern "system" fn hook_copy_descriptors_simple(
    this: *mut c_void,
    num_descriptors: u32,
    dest_start: u64,
    src_start: u64,
    heap_type: u32,
) {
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
        )
    };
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
    let _ = heap_flags;
    // SAFETY: forwarded to the real slot 27 with sanitized description/flags.
    let mut hr = unsafe {
        original(
            this,
            heap,
            0,
            desc_ptr,
            state,
            clear,
            iid,
            out,
        )
    };
    if hr >= 0 && !out.is_null() {
        if let Err(error) = unsafe {
            allocate_title_resource_memory(
                this,
                heap as *const mh_d3d12_raw::types::D3D12HeapProperties,
                desc_ptr as *const mh_d3d12_raw::types::D3D12ResourceDesc,
            )
        } {
            // SAFETY: original succeeded and returned a live host resource in `out`.
            release_com_resource(unsafe { *out });
            // SAFETY: out is writable.
            unsafe { *out = ptr::null_mut() };
            hr = error;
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
    if trace_device_slots_enabled() {
        logging::info(format_args!("stage=frame_set_interval_ms length={length}"));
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
    static FRAME_TOKEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    static LAST_TICK: OnceLock<Mutex<Option<std::time::Instant>>> = OnceLock::new();
    if timeout_ms != 0 {
        crate::console_queue::wait_all_queues_idle();
    }
    let value = FRAME_TOKEN.fetch_add(1, Ordering::Relaxed);
    if !token.is_null() {
        // SAFETY: `token` is the caller's writable out pointer.
        unsafe { *token = value };
    }
    let mut hr: HRESULT = windows_sys::Win32::Foundation::S_OK;
    if timeout_ms == 0 {
        // Match VODKA frame pacing: a poll before the 16.6 ms origin tick
        // returns S_FALSE (still issuing a token when TOKEN_ON_TIMEOUT is set).
        let now = std::time::Instant::now();
        let mut last = LAST_TICK
            .get_or_init(|| Mutex::new(None))
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match *last {
            Some(at) if now.duration_since(at) < std::time::Duration::from_micros(16_667) => {
                hr = windows_sys::Win32::Foundation::S_FALSE;
            }
            Some(_) => {
                *last = Some(now);
                hr = windows_sys::Win32::Foundation::S_OK;
            }
            None => {
                *last = Some(now);
                hr = windows_sys::Win32::Foundation::S_FALSE;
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
    unsafe { mh_bridge::handle_create_root_signature(this, node_mask, blob, blob_len, riid, out) }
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
    fn root_signature_plan_rejects_conflicting_static_samplers() {
        let mut a = synthetic_host_shader();
        let mut b = synthetic_host_shader();
        a.static_samplers[0].filter = 0x55;
        b.static_samplers[0].filter = 0x15;
        let err = build_root_signature_plan(
            &[
                (&a, D3D12_SHADER_VISIBILITY_VERTEX),
                (&b, D3D12_SHADER_VISIBILITY_PIXEL),
            ],
            false,
            false,
        )
        .err()
        .expect("conflict rejected");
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
    fn host_device_and_root_signature_creation_are_tolerant() {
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
}
