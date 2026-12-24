//! Root signature rewriting (`space 999` aux params), canonicalization, and
//! deduplication per `(device, original_hash64)`.
//!
//! Mirrors `refs/mesh-hybrid-cpp/src/proxy/emu.cpp:1457-1848`.

use core::ffi::c_void;
use core::ptr;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, RwLock};

use mh_abi::sha256_u64;
use mh_d3d12_raw::guids::{IID_ID3D12_ROOT_SIGNATURE, IID_ID3D12_VERSIONED_ROOT_SIGNATURE_DESERIALIZER};
use mh_d3d12_raw::loader::{
    PfnD3D12CreateVersionedRootSignatureDeserializer, PfnD3D12SerializeVersionedRootSignature,
};
use mh_d3d12_raw::types::{
    D3D12DescriptorRange1, D3D12RootConstants, D3D12RootDescriptor1, D3D12RootParameter1,
    D3D12RootParameter1Union, D3D12RootSignatureDesc1, D3D12StaticSamplerDesc,
    D3D12VersionedRootSignatureDesc, D3D12VersionedRootSignatureDescUnion,
    D3D12_ROOT_DESCRIPTOR_FLAG_DATA_VOLATILE, D3D12_ROOT_DESCRIPTOR_FLAG_NONE,
    D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS, D3D12_ROOT_PARAMETER_TYPE_CBV,
    D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE, D3D12_ROOT_PARAMETER_TYPE_SRV,
    D3D12_ROOT_PARAMETER_TYPE_UAV,
    D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT,
    D3D12_ROOT_SIGNATURE_FLAG_ALLOW_STREAM_OUTPUT,
    D3D12_ROOT_SIGNATURE_FLAG_CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED,
    D3D12_ROOT_SIGNATURE_FLAG_DENY_AMPLIFICATION_SHADER_ROOT_ACCESS,
    D3D12_ROOT_SIGNATURE_FLAG_DENY_DOMAIN_SHADER_ROOT_ACCESS,
    D3D12_ROOT_SIGNATURE_FLAG_DENY_GEOMETRY_SHADER_ROOT_ACCESS,
    D3D12_ROOT_SIGNATURE_FLAG_DENY_HULL_SHADER_ROOT_ACCESS,
    D3D12_ROOT_SIGNATURE_FLAG_DENY_MESH_SHADER_ROOT_ACCESS,
    D3D12_ROOT_SIGNATURE_FLAG_DENY_PIXEL_SHADER_ROOT_ACCESS,
    D3D12_ROOT_SIGNATURE_FLAG_DENY_VERTEX_SHADER_ROOT_ACCESS,
    D3D12_ROOT_SIGNATURE_FLAG_LOCAL_ROOT_SIGNATURE,
    D3D12_ROOT_SIGNATURE_FLAG_SAMPLER_HEAP_DIRECTLY_INDEXED, D3D12_SHADER_VISIBILITY_ALL,
    D3D12_SHADER_VISIBILITY_AMPLIFICATION, D3D12_SHADER_VISIBILITY_HULL,
    D3D12_SHADER_VISIBILITY_MESH, D3D12_SHADER_VISIBILITY_PIXEL,
    D3D12_SHADER_VISIBILITY_VERTEX, D3D_ROOT_SIGNATURE_VERSION_1_1,
};
use mh_d3d12_raw::vtables::{
    ID3D12Device, ID3D12RootSignature, ID3D12VersionedRootSignatureDeserializer, ID3DBlob,
};
use mh_d3d12_raw::ComPtr;

use crate::cache::{get_pso_cache_state, queue_rs_sidecar};
use crate::engine::EmuDeviceOps;
use crate::logic::RootParamSigInfo;
use crate::EMU_SCRATCH_SPACE;

const EMU_OFF_DWORDS: u32 = 6;
/// Root signature DWORD budget.
const ROOT_SIG_BUDGET: u32 = 64;
/// Auxiliary parameters: `u0` (2) + `t0` (2) + `t1` (2) + `b0[6]` (6).
const OVERHEAD_FULL: u32 = 3 * 2 + EMU_OFF_DWORDS;
/// Compact auxiliary parameters: `u0` (2) + `t0` (2) + `t1` (2) + `b0` CBV (2).
const OVERHEAD_COMPACT: u32 = 3 * 2 + 2;

/// Every `DENY_*_SHADER_ROOT_ACCESS` flag: the converted GFX/compute host
/// root signatures must not deny access to any shader stage (the original
/// mesh pipeline may set DENY_PIXEL/DENY_MESH/etc., which makes a converted
/// vertex+pixel PSO fail with E_INVALIDARG).
const FLAG_DENY_ANY_SHADER_ROOT_ACCESS: u32 = D3D12_ROOT_SIGNATURE_FLAG_DENY_VERTEX_SHADER_ROOT_ACCESS
    | D3D12_ROOT_SIGNATURE_FLAG_DENY_HULL_SHADER_ROOT_ACCESS
    | D3D12_ROOT_SIGNATURE_FLAG_DENY_DOMAIN_SHADER_ROOT_ACCESS
    | D3D12_ROOT_SIGNATURE_FLAG_DENY_GEOMETRY_SHADER_ROOT_ACCESS
    | D3D12_ROOT_SIGNATURE_FLAG_DENY_PIXEL_SHADER_ROOT_ACCESS
    | D3D12_ROOT_SIGNATURE_FLAG_DENY_AMPLIFICATION_SHADER_ROOT_ACCESS
    | D3D12_ROOT_SIGNATURE_FLAG_DENY_MESH_SHADER_ROOT_ACCESS;

/// Converts original flags into GFX/host flags:
/// clears all `DENY_*` bits and adds `ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT`,
/// preserving `CBV/SRV/UAV_HEAP_DIRECTLY_INDEXED`, `SAMPLER_HEAP_DIRECTLY_INDEXED`
/// and `ALLOW_STREAM_OUTPUT` (LOCAL_ROOT_SIGNATURE is rejected earlier).
fn gfx_root_signature_flags(orig: u32) -> u32 {
    let without_deny = orig & !FLAG_DENY_ANY_SHADER_ROOT_ACCESS;
    let kept = without_deny
        & (D3D12_ROOT_SIGNATURE_FLAG_ALLOW_STREAM_OUTPUT
            | D3D12_ROOT_SIGNATURE_FLAG_CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED
            | D3D12_ROOT_SIGNATURE_FLAG_SAMPLER_HEAP_DIRECTLY_INDEXED);
    kept | D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT
}

#[derive(Clone, Copy, Debug, Default)]
pub struct RsParamLayout {
    pub typ: u32,
    pub shader_register: u32,
    pub space: u32,
    pub num_dwords: u32,
}

#[derive(Clone, Debug, Default)]
pub struct RootSigRewrite {
    pub rewrite_gfx: bool,
    pub gfx_blob: Vec<u8>,
    pub compute_blob: Vec<u8>,
    pub num_params: u32,
    pub node_mask: u32,
    /// Original root signature flags (from the game blobs).
    pub orig_flags: u32,
    /// Flags used for the GFX variant blob (all `DENY_*` cleared + ALLOW_IA).
    pub gfx_flags: u32,
    /// Flags used for the compute variant blob (heap flags only).
    pub compute_flags: u32,
    /// Compute-variant index of the `space999, u0` scratch UAV.
    pub emu_uav: i32,
    /// GFX-variant index of the `space999, t0` scratch SRV.
    pub emu_srv: i32,
    /// GFX-variant index of the `space999, t1` mesh-args SRV.
    pub emu_args_gfx: i32,
    /// Compute-variant index of the `space999, t1` mesh-args SRV.
    pub emu_args_compute: i32,
    /// GFX-variant index of the `space999, b0` offset parameter.
    pub emu_off_gfx: i32,
    /// Compute-variant index of the `space999, b0` offset parameter.
    pub emu_off_compute: i32,
    /// `true` when `b0` is a root CBV (compact mode, 8 overhead DWORDs)
    /// instead of `b0[6]` root constants (full mode, 12 overhead DWORDs).
    pub off_is_cbv: bool,
    /// Original parameter index -> trimmed GFX-variant index (`-1` removed).
    pub gfx_param_map: Vec<i32>,
    /// Original parameter index -> trimmed compute-variant index (`-1` removed).
    pub compute_param_map: Vec<i32>,
    /// Original (untrimmed) parameter layouts, indexed by game root args.
    pub params: Vec<RsParamLayout>,
}

pub struct RsEmuInfo {
    pub original_hash64: u64,
    pub original_blob: Vec<u8>,
    /// Original game root signature flags (for `driver_pso_failure_detail`).
    pub orig_flags: u32,
    /// Flags used for the converted GFX variant root signature.
    pub gfx_flags: u32,
    pub node_mask: u32,
    pub num_params: u32,
    pub emu_uav: i32,
    pub emu_srv: i32,
    pub emu_args_gfx: i32,
    pub emu_args_compute: i32,
    pub emu_off_gfx: i32,
    pub emu_off_compute: i32,
    pub off_is_cbv: bool,
    pub gfx_param_map: Arc<[i32]>,
    pub compute_param_map: Arc<[i32]>,
    pub params: Arc<[RsParamLayout]>,
    pub param_sig_info: Arc<[RootParamSigInfo]>,
    pub mesh: bool,
    pub variants_built: bool,
    /// Set when `register_root_signature_ext` was called with a null aux RS;
    /// disables lazy rebuilding so emulation stays off.
    pub variants_disabled: bool,
    pub gfx_variant_rs: Option<ComPtr<ID3D12RootSignature>>,
    pub compute_rs: Option<ComPtr<ID3D12RootSignature>>,
}

// SAFETY: Always accessed behind `Mutex<RsEmuInfo>`.
unsafe impl Send for RsEmuInfo {}
// SAFETY: Always accessed behind `Mutex<RsEmuInfo>`.
unsafe impl Sync for RsEmuInfo {}

#[derive(Clone, Copy, Default)]
struct RootSigApi {
    serialize_vrs: Option<PfnD3D12SerializeVersionedRootSignature>,
    create_deser: Option<PfnD3D12CreateVersionedRootSignatureDeserializer>,
}

fn api_cell() -> &'static RwLock<RootSigApi> {
    static API: OnceLock<RwLock<RootSigApi>> = OnceLock::new();
    API.get_or_init(|| RwLock::new(RootSigApi::default()))
}

type RsMap = RwLock<HashMap<usize, &'static Mutex<RsEmuInfo>>>;

fn rs_map() -> &'static RsMap {
    static M: OnceLock<&'static RsMap> = OnceLock::new();
    M.get_or_init(|| Box::leak(Box::new(RwLock::new(HashMap::new()))))
}

pub fn set_root_sig_api(
    serialize_vrs: Option<PfnD3D12SerializeVersionedRootSignature>,
    create_deser: Option<PfnD3D12CreateVersionedRootSignatureDeserializer>,
) {
    if let Ok(mut g) = api_cell().write() {
        g.serialize_vrs = serialize_vrs;
        g.create_deser = create_deser;
    }
}

fn get_api() -> RootSigApi {
    api_cell().read().map(|g| *g).unwrap_or_default()
}

fn blob_to_vec(blob: &ComPtr<ID3DBlob>) -> Vec<u8> {
    // SAFETY: `blob` is a live `ID3DBlob`.
    unsafe {
        let p = ((*(*blob.as_ptr()).vtbl).get_buffer_pointer)(blob.as_ptr()) as *const u8;
        let n = ((*(*blob.as_ptr()).vtbl).get_buffer_size)(blob.as_ptr());
        if p.is_null() || n == 0 {
            Vec::new()
        } else {
            core::slice::from_raw_parts(p, n).to_vec()
        }
    }
}

fn serialize_desc1(
    serialize: PfnD3D12SerializeVersionedRootSignature,
    desc1: &D3D12RootSignatureDesc1,
) -> Option<Vec<u8>> {
    let vd = D3D12VersionedRootSignatureDesc {
        version: D3D_ROOT_SIGNATURE_VERSION_1_1,
        desc: D3D12VersionedRootSignatureDescUnion { desc_1_1: *desc1 },
    };
    let mut out_raw: *mut ID3DBlob = ptr::null_mut();
    let mut err_raw: *mut ID3DBlob = ptr::null_mut();
    // SAFETY: `vd` and its referenced slices live for the synchronous call.
    let hr = unsafe {
        serialize(
            &vd as *const _ as *const c_void,
            &mut out_raw,
            &mut err_raw,
        )
    };
    // SAFETY: Owning blob pointers returned by DX12 runtime (or null).
    let out_blob = unsafe { ComPtr::from_raw(out_raw) };
    // SAFETY: Same as above.
    let _err_blob = unsafe { ComPtr::from_raw(err_raw) };
    if hr < 0 {
        return None;
    }
    let bytes = blob_to_vec(out_blob.as_ref()?);
    if bytes.is_empty() {
        None
    } else {
        Some(bytes)
    }
}

fn root_cost(p: &D3D12RootParameter1) -> u32 {
    match p.parameter_type {
        D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE => 1,
        // SAFETY: `parameter_type` matches `constants` union member.
        D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS => unsafe { p.data.constants.num_32bit_values },
        _ => 2,
    }
}

fn remap_vis(v: u32) -> u32 {
    if v == D3D12_SHADER_VISIBILITY_MESH {
        D3D12_SHADER_VISIBILITY_VERTEX
    } else if v == D3D12_SHADER_VISIBILITY_AMPLIFICATION {
        D3D12_SHADER_VISIBILITY_HULL
    } else {
        v
    }
}

/// Builds a GFX auxiliary variant candidate from the original parameters and
/// static samplers.
///
/// - `include_mesh = true`: keeps `ALL`, `PIXEL`, `MESH`, `AMPLIFICATION`
///   remapping `MESH -> VERTEX` and `AMPLIFICATION -> HULL` (PIXEL/ALL stay).
/// - `include_mesh = false`: keeps only `ALL` and `PIXEL` (unchanged).
fn make_gfx_variant_attempt(
    params: &[D3D12RootParameter1],
    samplers: &[D3D12StaticSamplerDesc],
    include_mesh: bool,
) -> (Vec<D3D12RootParameter1>, Vec<i32>, u32, Vec<D3D12StaticSamplerDesc>) {
    let keeps = |vis: u32| -> bool {
        if include_mesh {
            vis == D3D12_SHADER_VISIBILITY_ALL
                || vis == D3D12_SHADER_VISIBILITY_PIXEL
                || vis == D3D12_SHADER_VISIBILITY_MESH
                || vis == D3D12_SHADER_VISIBILITY_AMPLIFICATION
        } else {
            vis == D3D12_SHADER_VISIBILITY_ALL || vis == D3D12_SHADER_VISIBILITY_PIXEL
        }
    };
    let mut out_params = Vec::with_capacity(params.len());
    let mut map = vec![-1; params.len()];
    let mut cost = 0u32;
    for (i, p) in params.iter().enumerate() {
        let vis = p.shader_visibility;
        if keeps(vis) {
            let mut q = *p;
            q.shader_visibility = remap_vis(vis);
            map[i] = out_params.len() as i32;
            out_params.push(q);
            cost = cost.saturating_add(root_cost(p));
        }
    }
    let mut out_samplers = Vec::new();
    for s in samplers {
        let vis = s.shader_visibility;
        if keeps(vis) {
            let mut q = *s;
            q.shader_visibility = remap_vis(vis);
            out_samplers.push(q);
        }
    }
    (out_params, map, cost, out_samplers)
}

/// Returns `Some(off_is_cbv)` if the compute/gfx costs fit in full (`false`)
/// or compact (`true`) mode; `None` if neither fits within 64 DWORDs.
fn choose_aux_mode(compute_cost: u32, gfx_cost: u32) -> Option<bool> {
    if compute_cost.saturating_add(OVERHEAD_FULL) <= ROOT_SIG_BUDGET
        && gfx_cost.saturating_add(OVERHEAD_FULL) <= ROOT_SIG_BUDGET
    {
        return Some(false);
    }
    if compute_cost.saturating_add(OVERHEAD_COMPACT) <= ROOT_SIG_BUDGET
        && gfx_cost.saturating_add(OVERHEAD_COMPACT) <= ROOT_SIG_BUDGET
    {
        return Some(true);
    }
    None
}

/// Reserializes a root signature blob (or embedded shader root signature) into its
/// canonical serialized form matching `mesh_warmer.exe`.
pub fn canonicalize_root_signature(blob: &[u8]) -> Option<Vec<u8>> {
    if blob.len() < 16 {
        return None;
    }
    let api = get_api();
    let (serialize, create_deser) = (api.serialize_vrs?, api.create_deser?);
    let mut des_raw: *mut c_void = ptr::null_mut();
    // SAFETY: `blob` is readable for `blob.len()` bytes.
    let hr = unsafe {
        create_deser(
            blob.as_ptr() as *const c_void,
            blob.len(),
            &IID_ID3D12_VERSIONED_ROOT_SIGNATURE_DESERIALIZER,
            &mut des_raw,
        )
    };
    if hr < 0 || des_raw.is_null() {
        return None;
    }
    // SAFETY: `create_deser` succeeded with `IID_ID3D12_VERSIONED_ROOT_SIGNATURE_DESERIALIZER`.
    let des = unsafe { ComPtr::from_raw(des_raw as *mut ID3D12VersionedRootSignatureDeserializer) }?;
    // SAFETY: `des` is valid and returns a pointer owned by `des`.
    let vd = unsafe {
        ((*(*des.as_ptr()).vtbl).get_unconverted_root_signature_desc)(des.as_ptr())
    };
    if vd.is_null() {
        return None;
    }
    let mut out_raw: *mut ID3DBlob = ptr::null_mut();
    let mut err_raw: *mut ID3DBlob = ptr::null_mut();
    // SAFETY: `vd` lives while `des` is alive.
    let hr = unsafe { serialize(vd as *const c_void, &mut out_raw, &mut err_raw) };
    // SAFETY: Owning blob pointers (or null).
    let out_blob = unsafe { ComPtr::from_raw(out_raw) };
    // SAFETY: Same.
    let _err_blob = unsafe { ComPtr::from_raw(err_raw) };
    if hr < 0 {
        return None;
    }
    let bytes = blob_to_vec(out_blob.as_ref()?);
    if bytes.is_empty() {
        None
    } else {
        Some(bytes)
    }
}

/// Builds a host-safe copy of a game root signature:
/// - Deserializes version 1.1 with the same validation as
///   [`build_root_signature_variants`].
/// - Preserves every parameter in the same order/type/register (no `space999`
///   additions).
/// - Remaps every parameter's and static sampler's visibility with
///   `MESH -> VERTEX` / `AMPLIFICATION -> HULL` (others unchanged).
/// - Clears `DENY_VERTEX_SHADER_ROOT_ACCESS | DENY_HULL_SHADER_ROOT_ACCESS`.
///
/// This ensures the driver never receives raw `MESH`/`AMPLIFICATION` visibility
/// in `CreateRootSignature`, even when auxiliary variants are disabled.
pub fn build_host_root_signature_blob(blob: &[u8]) -> Option<Vec<u8>> {
    if blob.len() < 16 {
        return None;
    }
    let api = get_api();
    let (serialize, create_deser) = (api.serialize_vrs?, api.create_deser?);
    let mut des_raw: *mut c_void = ptr::null_mut();
    // SAFETY: `blob` is readable for `blob.len()` bytes.
    let hr = unsafe {
        create_deser(
            blob.as_ptr() as *const c_void,
            blob.len(),
            &IID_ID3D12_VERSIONED_ROOT_SIGNATURE_DESERIALIZER,
            &mut des_raw,
        )
    };
    if hr < 0 || des_raw.is_null() {
        return None;
    }
    // SAFETY: `create_deser` succeeded.
    let des = unsafe { ComPtr::from_raw(des_raw as *mut ID3D12VersionedRootSignatureDeserializer) }?;
    let mut vd_ptr: *const D3D12VersionedRootSignatureDesc = ptr::null();
    // SAFETY: `des` is valid; `vd_ptr` stays owned by `des`.
    let hr = unsafe {
        ((*(*des.as_ptr()).vtbl).get_root_signature_desc_at_version)(
            des.as_ptr(),
            D3D_ROOT_SIGNATURE_VERSION_1_1,
            &mut vd_ptr,
        )
    };
    if hr < 0 || vd_ptr.is_null() {
        return None;
    }
    // SAFETY: `D3D_ROOT_SIGNATURE_VERSION_1_1` was requested, so `desc_1_1` is active.
    let d = unsafe { &(*vd_ptr).desc.desc_1_1 };
    if (d.flags & D3D12_ROOT_SIGNATURE_FLAG_LOCAL_ROOT_SIGNATURE) != 0 {
        return None;
    }
    if d.num_parameters > 64
        || (d.num_parameters > 0 && d.p_parameters.is_null())
        || d.num_static_samplers > 64
        || (d.num_static_samplers > 0 && d.p_static_samplers.is_null())
    {
        return None;
    }

    let mut params: Vec<D3D12RootParameter1> = if d.num_parameters > 0 {
        // SAFETY: Validated non-null and bounded to `<= 64`.
        unsafe { core::slice::from_raw_parts(d.p_parameters, d.num_parameters as usize).to_vec() }
    } else {
        Vec::new()
    };
    let mut samplers: Vec<D3D12StaticSamplerDesc> = if d.num_static_samplers > 0 {
        // SAFETY: Validated non-null and bounded to `<= 64`.
        unsafe {
            core::slice::from_raw_parts(d.p_static_samplers, d.num_static_samplers as usize)
                .to_vec()
        }
    } else {
        Vec::new()
    };
    for p in &mut params {
        p.shader_visibility = remap_vis(p.shader_visibility);
    }
    for s in &mut samplers {
        s.shader_visibility = remap_vis(s.shader_visibility);
    }
    let flags = gfx_root_signature_flags(d.flags);
    let desc = D3D12RootSignatureDesc1 {
        num_parameters: params.len() as u32,
        p_parameters: if params.is_empty() {
            ptr::null()
        } else {
            params.as_ptr()
        },
        num_static_samplers: samplers.len() as u32,
        p_static_samplers: if samplers.is_empty() {
            ptr::null()
        } else {
            samplers.as_ptr()
        },
        flags,
    };
    serialize_desc1(serialize, &desc)
}

/// Builds `gfx` and `compute` root signature variants appending `space 999`
/// (`u0`, `t0`, `t1`, `b0[6]`).
pub fn build_root_signature_variants(
    blob: &[u8],
    require_mesh_visibility: bool,
) -> Option<RootSigRewrite> {
    if blob.len() < 16 {
        return None;
    }
    let api = get_api();
    let (serialize, create_deser) = (api.serialize_vrs?, api.create_deser?);
    let mut des_raw: *mut c_void = ptr::null_mut();
    // SAFETY: `blob` is readable for `blob.len()` bytes.
    let hr = unsafe {
        create_deser(
            blob.as_ptr() as *const c_void,
            blob.len(),
            &IID_ID3D12_VERSIONED_ROOT_SIGNATURE_DESERIALIZER,
            &mut des_raw,
        )
    };
    if hr < 0 || des_raw.is_null() {
        return None;
    }
    // SAFETY: `create_deser` succeeded.
    let des = unsafe { ComPtr::from_raw(des_raw as *mut ID3D12VersionedRootSignatureDeserializer) }?;
    let mut vd_ptr: *const D3D12VersionedRootSignatureDesc = ptr::null();
    // SAFETY: `des` is valid; `vd_ptr` stays owned by `des`.
    let hr = unsafe {
        ((*(*des.as_ptr()).vtbl).get_root_signature_desc_at_version)(
            des.as_ptr(),
            D3D_ROOT_SIGNATURE_VERSION_1_1,
            &mut vd_ptr,
        )
    };
    if hr < 0 || vd_ptr.is_null() {
        return None;
    }
    // SAFETY: `D3D_ROOT_SIGNATURE_VERSION_1_1` was requested, so `desc_1_1` is active.
    let d = unsafe { &(*vd_ptr).desc.desc_1_1 };
    if (d.flags & D3D12_ROOT_SIGNATURE_FLAG_LOCAL_ROOT_SIGNATURE) != 0 {
        return None;
    }
    if d.num_parameters > 64
        || (d.num_parameters > 0 && d.p_parameters.is_null())
        || d.num_static_samplers > 64
        || (d.num_static_samplers > 0 && d.p_static_samplers.is_null())
    {
        return None;
    }

    let params: Vec<D3D12RootParameter1> = if d.num_parameters > 0 {
        // SAFETY: Validated non-null and bounded to `<= 64`.
        unsafe { core::slice::from_raw_parts(d.p_parameters, d.num_parameters as usize).to_vec() }
    } else {
        Vec::new()
    };
    let samplers: Vec<D3D12StaticSamplerDesc> = if d.num_static_samplers > 0 {
        // SAFETY: Validated non-null and bounded to `<= 64`.
        unsafe {
            core::slice::from_raw_parts(d.p_static_samplers, d.num_static_samplers as usize)
                .to_vec()
        }
    } else {
        Vec::new()
    };

    let has_mesh_vis = params.iter().any(|p| {
        p.shader_visibility == D3D12_SHADER_VISIBILITY_MESH
            || p.shader_visibility == D3D12_SHADER_VISIBILITY_AMPLIFICATION
    }) || samplers.iter().any(|s| {
        s.shader_visibility == D3D12_SHADER_VISIBILITY_MESH
            || s.shader_visibility == D3D12_SHADER_VISIBILITY_AMPLIFICATION
    });
    if require_mesh_visibility && !has_mesh_vis {
        return None;
    }

    let orig_layouts: Vec<RsParamLayout> = params
        .iter()
        .map(|p| match p.parameter_type {
            // SAFETY: Union field selected by `p.parameter_type`.
            D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS => unsafe {
                RsParamLayout {
                    typ: p.parameter_type,
                    shader_register: p.data.constants.shader_register,
                    space: p.data.constants.register_space,
                    num_dwords: p.data.constants.num_32bit_values,
                }
            },
            D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE => {
                // SAFETY: Union field selected by `p.parameter_type`.
                let dt = unsafe { p.data.descriptor_table };
                let (reg, sp) = if dt.num_descriptor_ranges > 0 && !dt.p_descriptor_ranges.is_null() {
                    // SAFETY: Descriptor range pointer is readable while `des` is alive.
                    let r0 = unsafe { &*(dt.p_descriptor_ranges as *const D3D12DescriptorRange1) };
                    (r0.base_shader_register, r0.register_space)
                } else {
                    (0, 0)
                };
                RsParamLayout {
                    typ: p.parameter_type,
                    shader_register: reg,
                    space: sp,
                    num_dwords: 0,
                }
            }
            // SAFETY: Remaining types (CBV/SRV/UAV) use `descriptor` union member.
            _ => unsafe {
                RsParamLayout {
                    typ: p.parameter_type,
                    shader_register: p.data.descriptor.shader_register,
                    space: p.data.descriptor.register_space,
                    num_dwords: 0,
                }
            },
        })
        .collect();

    // Compute variant: keep only ALL/MESH/AMPLIFICATION, remapped to ALL.
    let mut compute_param_map: Vec<i32> = vec![-1; params.len()];
    let mut compute_params: Vec<D3D12RootParameter1> = Vec::with_capacity(params.len());
    let mut compute_cost = 0u32;
    for (i, p) in params.iter().enumerate() {
        let vis = p.shader_visibility;
        if vis == D3D12_SHADER_VISIBILITY_ALL
            || vis == D3D12_SHADER_VISIBILITY_MESH
            || vis == D3D12_SHADER_VISIBILITY_AMPLIFICATION
        {
            let mut q = *p;
            q.shader_visibility = D3D12_SHADER_VISIBILITY_ALL;
            compute_param_map[i] = compute_params.len() as i32;
            compute_params.push(q);
            compute_cost = compute_cost.saturating_add(root_cost(p));
        }
    }

    let mut compute_samplers: Vec<D3D12StaticSamplerDesc> = Vec::new();
    for s in &samplers {
        if s.shader_visibility == D3D12_SHADER_VISIBILITY_ALL
            || s.shader_visibility == D3D12_SHADER_VISIBILITY_MESH
            || s.shader_visibility == D3D12_SHADER_VISIBILITY_AMPLIFICATION
        {
            let mut cs = *s;
            cs.shader_visibility = D3D12_SHADER_VISIBILITY_ALL;
            compute_samplers.push(cs);
        }
    }

    // GFX variant attempts:
    // 1. Keep ALL + PIXEL + MESH/AMP (remapping MESH->VERTEX, AMP->HULL) for
    //    Tier-0/v0.10.1 parity.
    // 2. Only if attempt 1 cannot fit in full or compact mode (including the
    //    compute variant cost), drop MESH/AMP and keep only ALL + PIXEL.
    let (mut gfx_params, mut gfx_param_map, gfx_cost_with_mesh, mut gfx_samplers) =
        make_gfx_variant_attempt(&params, &samplers, true);
    let off_is_cbv =
        if let Some(mode) = choose_aux_mode(compute_cost, gfx_cost_with_mesh) {
            mode
        } else {
            let (params2, map2, cost2, samplers2) =
                make_gfx_variant_attempt(&params, &samplers, false);
            let mode = choose_aux_mode(compute_cost, cost2)?;
            gfx_params = params2;
            gfx_param_map = map2;
            gfx_samplers = samplers2;
            mode
        };

    let uav = D3D12RootParameter1 {
        parameter_type: D3D12_ROOT_PARAMETER_TYPE_UAV,
        data: D3D12RootParameter1Union {
            descriptor: D3D12RootDescriptor1 {
                shader_register: 0,
                register_space: EMU_SCRATCH_SPACE,
                flags: D3D12_ROOT_DESCRIPTOR_FLAG_DATA_VOLATILE,
            },
        },
        shader_visibility: D3D12_SHADER_VISIBILITY_ALL,
    };
    let srv = D3D12RootParameter1 {
        parameter_type: D3D12_ROOT_PARAMETER_TYPE_SRV,
        ..uav
    };
    let args_srv = D3D12RootParameter1 {
        parameter_type: D3D12_ROOT_PARAMETER_TYPE_SRV,
        data: D3D12RootParameter1Union {
            descriptor: D3D12RootDescriptor1 {
                shader_register: 1,
                register_space: EMU_SCRATCH_SPACE,
                flags: D3D12_ROOT_DESCRIPTOR_FLAG_DATA_VOLATILE,
            },
        },
        shader_visibility: D3D12_SHADER_VISIBILITY_ALL,
    };
    let off = if off_is_cbv {
        D3D12RootParameter1 {
            parameter_type: D3D12_ROOT_PARAMETER_TYPE_CBV,
            data: D3D12RootParameter1Union {
                descriptor: D3D12RootDescriptor1 {
                    shader_register: 0,
                    register_space: EMU_SCRATCH_SPACE,
                    flags: D3D12_ROOT_DESCRIPTOR_FLAG_NONE,
                },
            },
            shader_visibility: D3D12_SHADER_VISIBILITY_ALL,
        }
    } else {
        D3D12RootParameter1 {
            parameter_type: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
            data: D3D12RootParameter1Union {
                constants: D3D12RootConstants {
                    shader_register: 0,
                    register_space: EMU_SCRATCH_SPACE,
                    num_32bit_values: EMU_OFF_DWORDS,
                },
            },
            shader_visibility: D3D12_SHADER_VISIBILITY_ALL,
        }
    };

    // Append the same [u0, t0, t1, b0] auxiliary block to both variants; their
    // indices differ because each variant has its own trimmed prefix.
    let mut cparams = compute_params;
    let emu_uav = cparams.len() as i32;
    cparams.push(uav);
    cparams.push(srv);
    let emu_args_compute = cparams.len() as i32;
    cparams.push(args_srv);
    let emu_off_compute = cparams.len() as i32;
    cparams.push(off);

    let mut gparams = gfx_params;
    gparams.push(uav);
    let emu_srv = gparams.len() as i32;
    gparams.push(srv);
    let emu_args_gfx = gparams.len() as i32;
    gparams.push(args_srv);
    let emu_off_gfx = gparams.len() as i32;
    gparams.push(off);

    let cflags = d.flags
        & (D3D12_ROOT_SIGNATURE_FLAG_CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED
            | D3D12_ROOT_SIGNATURE_FLAG_SAMPLER_HEAP_DIRECTLY_INDEXED);
    let cd = D3D12RootSignatureDesc1 {
        num_parameters: cparams.len() as u32,
        p_parameters: cparams.as_ptr(),
        num_static_samplers: compute_samplers.len() as u32,
        p_static_samplers: if compute_samplers.is_empty() {
            ptr::null()
        } else {
            compute_samplers.as_ptr()
        },
        flags: cflags,
    };
    let compute_blob = serialize_desc1(serialize, &cd)?;

    let gflags = gfx_root_signature_flags(d.flags);
    let gd = D3D12RootSignatureDesc1 {
        num_parameters: gparams.len() as u32,
        p_parameters: gparams.as_ptr(),
        num_static_samplers: gfx_samplers.len() as u32,
        p_static_samplers: if gfx_samplers.is_empty() {
            ptr::null()
        } else {
            gfx_samplers.as_ptr()
        },
        flags: gflags,
    };
    let gfx_blob = serialize_desc1(serialize, &gd)?;

    Some(RootSigRewrite {
        rewrite_gfx: true,
        gfx_blob,
        compute_blob,
        num_params: d.num_parameters,
        node_mask: 0,
        orig_flags: d.flags,
        gfx_flags: gflags,
        compute_flags: cflags,
        emu_uav,
        emu_srv,
        emu_args_gfx,
        emu_args_compute,
        emu_off_gfx,
        emu_off_compute,
        off_is_cbv,
        gfx_param_map,
        compute_param_map,
        params: orig_layouts,
    })
}

fn prepare_rs_hash(original_blob: &[u8], rw: &RootSigRewrite) -> (u64, Vec<u8>) {
    if original_blob.is_empty() {
        return (0, Vec::new());
    }
    let canonical = canonicalize_root_signature(original_blob);
    let id = canonical.as_deref().unwrap_or(original_blob);
    let h64 = sha256_u64(id);
    queue_rs_sidecar(h64, "orig", id);
    if !rw.gfx_blob.is_empty() {
        queue_rs_sidecar(h64, "gfx", &rw.gfx_blob);
    }
    if !rw.compute_blob.is_empty() {
        queue_rs_sidecar(h64, "compute", &rw.compute_blob);
    }
    let copy = if id.len() <= (4 << 20) {
        id.to_vec()
    } else {
        Vec::new()
    };
    (h64, copy)
}

#[allow(clippy::too_many_arguments)]
fn make_rs_info(
    hash64: u64,
    blob_copy: Vec<u8>,
    node_mask: u32,
    rw: &RootSigRewrite,
    mesh: bool,
    variants_built: bool,
    variants_disabled: bool,
    gfx_variant_rs: Option<ComPtr<ID3D12RootSignature>>,
    compute_rs: Option<ComPtr<ID3D12RootSignature>>,
) -> &'static Mutex<RsEmuInfo> {
    let params_arc: Arc<[RsParamLayout]> = Arc::from(rw.params.as_slice());
    let param_sig_info: Arc<[RootParamSigInfo]> = Arc::from(
        rw.params
            .iter()
            .map(|p| RootParamSigInfo {
                typ: p.typ,
                num_dwords: p.num_dwords,
            })
            .collect::<Vec<_>>(),
    );
    let gfx_param_map: Arc<[i32]> = Arc::from(rw.gfx_param_map.as_slice());
    let compute_param_map: Arc<[i32]> = Arc::from(rw.compute_param_map.as_slice());
    Box::leak(Box::new(Mutex::new(RsEmuInfo {
        original_hash64: hash64,
        original_blob: blob_copy,
        orig_flags: rw.orig_flags,
        gfx_flags: rw.gfx_flags,
        node_mask,
        num_params: rw.num_params,
        emu_uav: rw.emu_uav,
        emu_srv: rw.emu_srv,
        emu_args_gfx: rw.emu_args_gfx,
        emu_args_compute: rw.emu_args_compute,
        emu_off_gfx: rw.emu_off_gfx,
        emu_off_compute: rw.emu_off_compute,
        off_is_cbv: rw.off_is_cbv,
        gfx_param_map,
        compute_param_map,
        params: params_arc,
        param_sig_info,
        mesh,
        variants_built,
        variants_disabled,
        gfx_variant_rs,
        compute_rs,
    })))
}

/// Registers a created root signature and optionally adopts `compute_rs` (one COM ref).
///
/// Legacy proxy hook semantics: `rs` is the rewritten GFX variant returned to
/// the game. New integrations should use [`register_root_signature_ext`].
///
/// # Safety
/// `rs` and `compute_rs` (if non-null) must be valid COM `ID3D12RootSignature*` pointers.
pub unsafe fn register_root_signature(
    rs: *mut c_void,
    node_mask: u32,
    original_blob: &[u8],
    rw: &RootSigRewrite,
    compute_rs: *mut ID3D12RootSignature,
) {
    // SAFETY: Caller transferred ownership of one ref on `compute_rs` (or null).
    let compute_com = unsafe { ComPtr::from_raw(compute_rs) };
    let (hash64, blob_copy) = prepare_rs_hash(original_blob, rw);

    let mut gfx_com = None;
    let mut comp_com = None;
    let mut variants_built = false;
    if rw.rewrite_gfx && rw.emu_uav >= 0 && !rs.is_null() {
        // SAFETY: Retain our own reference to the game's root signature.
        unsafe {
            let unk = rs as *mut ID3D12RootSignature;
            ((*(*unk).vtbl).base.base.base.add_ref)(unk as *mut _);
            gfx_com = ComPtr::from_raw(unk);
        }
        variants_built = compute_com.is_some();
        comp_com = compute_com;
    }
    let mesh = rw.rewrite_gfx && rw.emu_uav >= 0;
    let info = make_rs_info(
        hash64,
        blob_copy,
        node_mask,
        rw,
        mesh,
        variants_built,
        false,
        gfx_com,
        comp_com,
    );
    if let Ok(mut g) = rs_map().write() {
        g.insert(rs as usize, info);
    }
}

/// Registers a created root signature with the split game/aux variants used by
/// the new proxy hook.
///
/// - `rs_original` is the root signature returned to the game (never rewritten).
/// - `gfx_aux_rs` / `compute_aux_rs` are the trimmed GFX / compute auxiliary
///   root signatures. The function adopts one COM reference of each.
/// - If either aux pointer is null, the root signature is registered with
///   variants disabled (no failure); `ensure_rs_variants` will not rebuild them.
///
/// # Safety
/// All non-null pointers must be live COM `ID3D12RootSignature*` objects. The
/// caller transfers ownership of one reference on each non-null aux pointer;
/// `rs_original` remains owned by the caller (an extra reference is taken here).
pub unsafe fn register_root_signature_ext(
    rs_original: *mut ID3D12RootSignature,
    node_mask: u32,
    original_blob: &[u8],
    rw: &RootSigRewrite,
    gfx_aux_rs: *mut ID3D12RootSignature,
    compute_aux_rs: *mut ID3D12RootSignature,
) {
    // SAFETY: Caller transfers ownership of one ref on each aux (or null).
    let mut gfx_com = unsafe { ComPtr::from_raw(gfx_aux_rs) };
    // SAFETY: Same as above.
    let mut comp_com = unsafe { ComPtr::from_raw(compute_aux_rs) };
    if rs_original.is_null() {
        // Dropping `gfx_com`/`comp_com` releases any aux ownership we received.
        return;
    }
    let (hash64, blob_copy) = prepare_rs_hash(original_blob, rw);
    // SAFETY: `rs_original` is a live COM root signature; retain it for the
    // process-lifetime registry so its address is not recycled.
    unsafe {
        ((*(*rs_original).vtbl).base.base.base.add_ref)(rs_original as *mut _);
    }
    let aux_ok = rw.rewrite_gfx
        && rw.emu_uav >= 0
        && rw.emu_srv >= 0
        && rw.emu_args_gfx >= 0
        && rw.emu_args_compute >= 0
        && rw.emu_off_gfx >= 0
        && rw.emu_off_compute >= 0
        && gfx_com.is_some()
        && comp_com.is_some();
    let (gfx_variant_rs, compute_rs, variants_built, mesh, variants_disabled) = if aux_ok {
        (gfx_com.take(), comp_com.take(), true, true, false)
    } else {
        (None, None, false, false, true)
    };
    let info = make_rs_info(
        hash64,
        blob_copy,
        node_mask,
        rw,
        mesh,
        variants_built,
        variants_disabled,
        gfx_variant_rs,
        compute_rs,
    );
    if let Ok(mut g) = rs_map().write() {
        g.insert(rs_original as usize, info);
    }
}

pub fn get_rs_info(rs: usize) -> Option<&'static Mutex<RsEmuInfo>> {
    if rs == 0 {
        return None;
    }
    let g = rs_map().read().ok()?;
    g.get(&rs).copied()
}

/// Lazily builds `gfx` and `compute` root signature variants for ALL-visibility
/// root signatures, deduplicating by `(device, original_hash64)`.
///
/// # Safety
/// `dev` must be a valid live `ID3D12Device*`.
pub unsafe fn ensure_rs_variants(
    dev: *mut ID3D12Device,
    info_cell: &'static Mutex<RsEmuInfo>,
    ops: &EmuDeviceOps,
) -> bool {
    let Ok(mut info) = info_cell.lock() else {
        return false;
    };
    if info.variants_disabled {
        return false;
    }
    if info.variants_built
        && info.gfx_variant_rs.is_some()
        && info.compute_rs.is_some()
        && info.emu_uav >= 0
        && info.emu_srv >= 0
        && info.emu_args_gfx >= 0
        && info.emu_args_compute >= 0
        && info.emu_off_gfx >= 0
        && info.emu_off_compute >= 0
    {
        return true;
    }
    if info.original_blob.is_empty() || dev.is_null() {
        return false;
    }
    let Some(create_rs) = ops.create_root_signature else {
        return false;
    };
    let Some(rw) = build_root_signature_variants(&info.original_blob, false) else {
        return false;
    };
    if !rw.rewrite_gfx
        || rw.gfx_blob.is_empty()
        || rw.compute_blob.is_empty()
        || rw.emu_uav < 0
        || rw.emu_srv < 0
        || rw.emu_args_gfx < 0
        || rw.emu_args_compute < 0
        || rw.emu_off_gfx < 0
        || rw.emu_off_compute < 0
    {
        return false;
    }

    // Deduplicate auxiliary root signatures per (device, original_hash64).
    let mut cached_pair: Option<(ComPtr<ID3D12RootSignature>, ComPtr<ID3D12RootSignature>)> = None;
    if info.original_hash64 != 0 {
        if let Some(pst_cell) = get_pso_cache_state(dev as usize) {
            if let Ok(pst) = pst_cell.lock() {
                if let Some((g, c)) = pst.rs_cache.get(&info.original_hash64) {
                    // SAFETY: AddRef both cached root signatures while holding `pst`.
                    unsafe {
                        ((*(*g.as_ptr()).vtbl).base.base.base.add_ref)(g.as_ptr() as *mut _);
                        ((*(*c.as_ptr()).vtbl).base.base.base.add_ref)(c.as_ptr() as *mut _);
                        if let (Some(cg), Some(cc)) =
                            (ComPtr::from_raw(g.as_ptr()), ComPtr::from_raw(c.as_ptr()))
                        {
                            cached_pair = Some((cg, cc));
                        }
                    }
                }
            }
        }
    }

    let (gfx_com, comp_com) = if let Some(pair) = cached_pair {
        pair
    } else {
        let mut gfx_raw: *mut c_void = ptr::null_mut();
        // SAFETY: `dev` is live and `rw.gfx_blob` is valid for the call.
        let hr_g = unsafe {
            create_rs(
                dev,
                info.node_mask,
                rw.gfx_blob.as_ptr() as *const c_void,
                rw.gfx_blob.len(),
                &IID_ID3D12_ROOT_SIGNATURE,
                &mut gfx_raw,
            )
        };
        if hr_g < 0 || gfx_raw.is_null() {
            return false;
        }
        // SAFETY: `create_rs` succeeded.
        let Some(gfx_com) = (unsafe { ComPtr::from_raw(gfx_raw as *mut ID3D12RootSignature) }) else {
            return false;
        };

        let mut comp_raw: *mut c_void = ptr::null_mut();
        // SAFETY: `dev` is live and `rw.compute_blob` is valid for the call.
        let hr_c = unsafe {
            create_rs(
                dev,
                info.node_mask,
                rw.compute_blob.as_ptr() as *const c_void,
                rw.compute_blob.len(),
                &IID_ID3D12_ROOT_SIGNATURE,
                &mut comp_raw,
            )
        };
        if hr_c < 0 || comp_raw.is_null() {
            return false;
        }
        // SAFETY: `create_rs` succeeded.
        let Some(comp_com) = (unsafe { ComPtr::from_raw(comp_raw as *mut ID3D12RootSignature) }) else {
            return false;
        };

        if info.original_hash64 != 0 {
            if let Some(pst_cell) = get_pso_cache_state(dev as usize) {
                if let Ok(mut pst) = pst_cell.lock() {
                    if let std::collections::hash_map::Entry::Vacant(e) =
                        pst.rs_cache.entry(info.original_hash64)
                    {
                        // SAFETY: AddRef to store independent refs inside `rs_cache`.
                        unsafe {
                            ((*(*gfx_com.as_ptr()).vtbl).base.base.base.add_ref)(
                                gfx_com.as_ptr() as *mut _,
                            );
                            ((*(*comp_com.as_ptr()).vtbl).base.base.base.add_ref)(
                                comp_com.as_ptr() as *mut _,
                            );
                            if let (Some(g2), Some(c2)) = (
                                ComPtr::from_raw(gfx_com.as_ptr()),
                                ComPtr::from_raw(comp_com.as_ptr()),
                            ) {
                                e.insert((g2, c2));
                            }
                        }
                    }
                }
            }
        }
        queue_rs_sidecar(info.original_hash64, "gfx", &rw.gfx_blob);
        queue_rs_sidecar(info.original_hash64, "compute", &rw.compute_blob);
        (gfx_com, comp_com)
    };

    info.gfx_variant_rs = Some(gfx_com);
    info.compute_rs = Some(comp_com);
    info.orig_flags = rw.orig_flags;
    info.gfx_flags = rw.gfx_flags;
    info.num_params = rw.num_params;
    info.emu_uav = rw.emu_uav;
    info.emu_srv = rw.emu_srv;
    info.emu_args_gfx = rw.emu_args_gfx;
    info.emu_args_compute = rw.emu_args_compute;
    info.emu_off_gfx = rw.emu_off_gfx;
    info.emu_off_compute = rw.emu_off_compute;
    info.off_is_cbv = rw.off_is_cbv;
    info.gfx_param_map = Arc::from(rw.gfx_param_map.as_slice());
    info.compute_param_map = Arc::from(rw.compute_param_map.as_slice());
    info.param_sig_info = Arc::from(
        rw.params
            .iter()
            .map(|p| RootParamSigInfo {
                typ: p.typ,
                num_dwords: p.num_dwords,
            })
            .collect::<Vec<_>>(),
    );
    info.params = Arc::from(rw.params);
    info.mesh = true;
    info.variants_built = true;
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use mh_d3d12_raw::types::{
        D3D12_SHADER_VISIBILITY_PIXEL, D3D12_SHADER_VISIBILITY_VERTEX,
    };
    use mh_d3d12_raw::RealD3D12;

    static TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn remap_vis_matches_cpp_vertex_and_hull() {
        assert_eq!(remap_vis(D3D12_SHADER_VISIBILITY_MESH), D3D12_SHADER_VISIBILITY_VERTEX);
        assert_eq!(
            remap_vis(D3D12_SHADER_VISIBILITY_AMPLIFICATION),
            D3D12_SHADER_VISIBILITY_HULL
        );
        assert_eq!(remap_vis(D3D12_SHADER_VISIBILITY_ALL), D3D12_SHADER_VISIBILITY_ALL);
        assert_eq!(remap_vis(D3D12_SHADER_VISIBILITY_PIXEL), D3D12_SHADER_VISIBILITY_PIXEL);
    }

    fn init_cpu_rs_api() -> (
        PfnD3D12SerializeVersionedRootSignature,
        PfnD3D12CreateVersionedRootSignatureDeserializer,
    ) {
        let real = RealD3D12::load(ptr::null_mut()).expect("System32\\d3d12.dll should load");
        let ser = real
            .serialize_versioned_root_signature
            .expect("D3D12SerializeVersionedRootSignature");
        let deser = real
            .create_versioned_rs_deserializer
            .expect("D3D12CreateVersionedRootSignatureDeserializer");
        set_root_sig_api(Some(ser), Some(deser));
        (ser, deser)
    }

    fn const_param(reg: u32, num: u32, vis: u32) -> D3D12RootParameter1 {
        D3D12RootParameter1 {
            parameter_type: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
            data: D3D12RootParameter1Union {
                constants: D3D12RootConstants {
                    shader_register: reg,
                    register_space: 0,
                    num_32bit_values: num,
                },
            },
            shader_visibility: vis,
        }
    }

    fn sampler(reg: u32, vis: u32) -> D3D12StaticSamplerDesc {
        D3D12StaticSamplerDesc {
            filter: 0,
            address_u: 1,
            address_v: 1,
            address_w: 1,
            mip_lod_bias: 0.0,
            max_anisotropy: 1,
            comparison_func: 0,
            border_color: 0,
            min_lod: 0.0,
            max_lod: 3.4,
            shader_register: reg,
            register_space: 0,
            shader_visibility: vis,
        }
    }

    fn serialize_test_rs(
        ser: PfnD3D12SerializeVersionedRootSignature,
        params: &[D3D12RootParameter1],
        samplers: &[D3D12StaticSamplerDesc],
    ) -> Vec<u8> {
        serialize_test_rs_flags(
            ser,
            params,
            samplers,
            mh_d3d12_raw::types::D3D12_ROOT_SIGNATURE_FLAG_NONE,
        )
    }

    fn serialize_test_rs_flags(
        ser: PfnD3D12SerializeVersionedRootSignature,
        params: &[D3D12RootParameter1],
        samplers: &[D3D12StaticSamplerDesc],
        flags: mh_d3d12_raw::types::D3D12RootSignatureFlags,
    ) -> Vec<u8> {
        let vd = D3D12VersionedRootSignatureDesc {
            version: D3D_ROOT_SIGNATURE_VERSION_1_1,
            desc: D3D12VersionedRootSignatureDescUnion {
                desc_1_1: D3D12RootSignatureDesc1 {
                    num_parameters: params.len() as u32,
                    p_parameters: if params.is_empty() {
                        ptr::null()
                    } else {
                        params.as_ptr()
                    },
                    num_static_samplers: samplers.len() as u32,
                    p_static_samplers: if samplers.is_empty() {
                        ptr::null()
                    } else {
                        samplers.as_ptr()
                    },
                    flags,
                },
            },
        };
        let mut out_raw: *mut ID3DBlob = ptr::null_mut();
        let mut err_raw: *mut ID3DBlob = ptr::null_mut();
        // SAFETY: `vd` and referenced arrays live for the synchronous call.
        let hr = unsafe { ser(&vd as *const _ as *const c_void, &mut out_raw, &mut err_raw) };
        // SAFETY: Owning blob pointers returned by the runtime (or null).
        let out_blob = unsafe { ComPtr::from_raw(out_raw) };
        // SAFETY: Same as above.
        let err_blob = unsafe { ComPtr::from_raw(err_raw) };
        if hr < 0 {
            let msg = err_blob
                .as_ref()
                .map(|b| String::from_utf8_lossy(&blob_to_vec(b)).into_owned())
                .unwrap_or_default();
            panic!("D3D12SerializeVersionedRootSignature failed hr=0x{:08x}: {msg}", hr as u32);
        }
        blob_to_vec(out_blob.as_ref().expect("non-null output blob"))
    }

    struct InspectedRs {
        flags: u32,
        cost: u32,
        param_types: Vec<u32>,
        param_vis: Vec<u32>,
        param_regs: Vec<u32>,
        sampler_regs: Vec<u32>,
        sampler_vis: Vec<u32>,
    }

    fn inspect_rs_blob(
        deser: PfnD3D12CreateVersionedRootSignatureDeserializer,
        blob: &[u8],
    ) -> InspectedRs {
        let mut des_raw: *mut c_void = ptr::null_mut();
        // SAFETY: `blob` is readable for `blob.len()` bytes.
        let hr = unsafe {
            deser(
                blob.as_ptr() as *const c_void,
                blob.len(),
                &IID_ID3D12_VERSIONED_ROOT_SIGNATURE_DESERIALIZER,
                &mut des_raw,
            )
        };
        assert!(hr >= 0 && !des_raw.is_null(), "deserialize failed hr=0x{:08x}", hr as u32);
        // SAFETY: `deser` succeeded with the requested IID.
        let des = unsafe {
            ComPtr::from_raw(des_raw as *mut ID3D12VersionedRootSignatureDeserializer)
        }
        .expect("non-null deserializer");
        let mut vd_ptr: *const D3D12VersionedRootSignatureDesc = ptr::null();
        // SAFETY: `des` is valid; `vd_ptr` stays owned by `des`.
        let hr = unsafe {
            ((*(*des.as_ptr()).vtbl).get_root_signature_desc_at_version)(
                des.as_ptr(),
                D3D_ROOT_SIGNATURE_VERSION_1_1,
                &mut vd_ptr,
            )
        };
        assert!(hr >= 0 && !vd_ptr.is_null());
        // SAFETY: version 1.1 requested above.
        let d = unsafe { &(*vd_ptr).desc.desc_1_1 };
        let params: &[D3D12RootParameter1] = if d.num_parameters > 0 {
            // SAFETY: Runtime returned a readable parameter array of `num_parameters`.
            unsafe { core::slice::from_raw_parts(d.p_parameters, d.num_parameters as usize) }
        } else {
            &[]
        };
        let samplers: &[D3D12StaticSamplerDesc] = if d.num_static_samplers > 0 {
            // SAFETY: Runtime returned a readable sampler array of `num_static_samplers`.
            unsafe { core::slice::from_raw_parts(d.p_static_samplers, d.num_static_samplers as usize) }
        } else {
            &[]
        };
        InspectedRs {
            flags: d.flags,
            cost: params.iter().map(root_cost).sum(),
            param_types: params.iter().map(|p| p.parameter_type).collect(),
            param_vis: params.iter().map(|p| p.shader_visibility).collect(),
            param_regs: params
                .iter()
                .map(|p| match p.parameter_type {
                    // SAFETY: Union member selected by `parameter_type`.
                    D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS => unsafe {
                        p.data.constants.shader_register
                    },
                    _ => {
                        // SAFETY: Remaining root descriptor kinds use `descriptor`.
                        unsafe { p.data.descriptor.shader_register }
                    }
                })
                .collect(),
            sampler_regs: samplers.iter().map(|s| s.shader_register).collect(),
            sampler_vis: samplers.iter().map(|s| s.shader_visibility).collect(),
        }
    }

    #[test]
    fn build_53_dwords_all_all_uses_compact_and_fits() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (ser, deser) = init_cpu_rs_api();
        let params = [
            const_param(0, 32, D3D12_SHADER_VISIBILITY_ALL),
            const_param(1, 21, D3D12_SHADER_VISIBILITY_ALL),
        ];
        let samplers = [
            sampler(0, D3D12_SHADER_VISIBILITY_MESH),
            sampler(1, D3D12_SHADER_VISIBILITY_PIXEL),
            sampler(2, D3D12_SHADER_VISIBILITY_ALL),
        ];
        let blob = serialize_test_rs(ser, &params, &samplers);
        let rw = build_root_signature_variants(&blob, false).expect("53 DW compact must fit");
        assert!(rw.rewrite_gfx);
        assert!(rw.off_is_cbv, "53+12=65 > 64 must select compact mode");
        assert_eq!(rw.gfx_param_map, vec![0, 1]);
        assert_eq!(rw.compute_param_map, vec![0, 1]);
        assert_eq!(rw.emu_uav, 2);
        assert_eq!(rw.emu_srv, 3);
        assert_eq!(rw.emu_args_compute, 4);
        assert_eq!(rw.emu_off_compute, 5);
        assert_eq!(rw.emu_args_gfx, 4);
        assert_eq!(rw.emu_off_gfx, 5);

        for blob in [&rw.gfx_blob, &rw.compute_blob] {
            let ins = inspect_rs_blob(deser, blob);
            assert!(ins.cost <= 64, "cost {} must stay within 64", ins.cost);
            assert_eq!(ins.cost, 53 + 8);
            assert_eq!(ins.param_types.last().copied(), Some(D3D12_ROOT_PARAMETER_TYPE_CBV));
            assert!(ins.param_vis.iter().all(|&v| v == D3D12_SHADER_VISIBILITY_ALL));
        }
        let cins = inspect_rs_blob(deser, &rw.compute_blob);
        assert_eq!(cins.sampler_regs, vec![0, 2], "compute keeps MESH+ALL samplers");
        assert!(cins.sampler_vis.iter().all(|&v| v == D3D12_SHADER_VISIBILITY_ALL));
        let gins = inspect_rs_blob(deser, &rw.gfx_blob);
        assert_eq!(
            gins.sampler_regs,
            vec![0, 1, 2],
            "gfx MESH attempt keeps MESH+PIXEL+ALL samplers"
        );
        assert_eq!(
            gins.sampler_vis,
            vec![
                D3D12_SHADER_VISIBILITY_VERTEX,
                D3D12_SHADER_VISIBILITY_PIXEL,
                D3D12_SHADER_VISIBILITY_ALL
            ],
            "gfx samplers remap MESH->VERTEX while keeping PIXEL/ALL unchanged"
        );
    }

    #[test]
    fn build_56_dwords_all_all_compact_boundary_is_64() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (ser, deser) = init_cpu_rs_api();
        let params = [
            const_param(0, 32, D3D12_SHADER_VISIBILITY_ALL),
            const_param(1, 24, D3D12_SHADER_VISIBILITY_ALL),
        ];
        let samplers = [
            sampler(0, D3D12_SHADER_VISIBILITY_MESH),
            sampler(1, D3D12_SHADER_VISIBILITY_PIXEL),
            sampler(2, D3D12_SHADER_VISIBILITY_ALL),
        ];
        let blob = serialize_test_rs(ser, &params, &samplers);
        let rw = build_root_signature_variants(&blob, false).expect("56 DW compact must fit");
        assert!(rw.off_is_cbv);
        let g = inspect_rs_blob(deser, &rw.gfx_blob);
        let c = inspect_rs_blob(deser, &rw.compute_blob);
        assert_eq!(g.cost, 64);
        assert_eq!(c.cost, 64);
        assert!(g.cost <= 64 && c.cost <= 64);
    }

    #[test]
    fn build_62_dwords_mixed_full_and_param_maps_remap() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (ser, deser) = init_cpu_rs_api();
        let params = [
            const_param(0, 20, D3D12_SHADER_VISIBILITY_MESH),
            const_param(1, 20, D3D12_SHADER_VISIBILITY_PIXEL),
            const_param(2, 22, D3D12_SHADER_VISIBILITY_ALL),
        ];
        let samplers = [
            sampler(0, D3D12_SHADER_VISIBILITY_MESH),
            sampler(1, D3D12_SHADER_VISIBILITY_PIXEL),
            sampler(2, D3D12_SHADER_VISIBILITY_ALL),
        ];
        let blob = serialize_test_rs(ser, &params, &samplers);
        let rw = build_root_signature_variants(&blob, false).expect("trimmed 62 DW must fit");
        assert!(!rw.off_is_cbv, "trimmed cost 42+12=54 fits full mode");
        assert_eq!(rw.gfx_param_map, vec![-1, 0, 1]);
        assert_eq!(rw.compute_param_map, vec![0, -1, 1]);
        assert_eq!(rw.emu_uav, 2);
        assert_eq!(rw.emu_args_compute, 4);
        assert_eq!(rw.emu_off_compute, 5);
        assert_eq!(rw.emu_srv, 3);
        assert_eq!(rw.emu_args_gfx, 4);
        assert_eq!(rw.emu_off_gfx, 5);

        let g = inspect_rs_blob(deser, &rw.gfx_blob);
        assert_eq!(g.cost, 54);
        assert_eq!(g.param_regs[..2], [1, 2], "gfx keeps PIXEL then ALL");
        assert_eq!(
            g.param_vis[..2],
            [D3D12_SHADER_VISIBILITY_PIXEL, D3D12_SHADER_VISIBILITY_ALL],
            "gfx PIXEL/ALL visibility stays unchanged"
        );
        assert_eq!(g.sampler_regs, vec![1, 2]);
        assert_eq!(
            g.sampler_vis,
            vec![D3D12_SHADER_VISIBILITY_PIXEL, D3D12_SHADER_VISIBILITY_ALL]
        );
        assert_eq!(g.param_types.last().copied(), Some(D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS));

        let c = inspect_rs_blob(deser, &rw.compute_blob);
        assert_eq!(c.cost, 54);
        assert_eq!(c.param_regs[..2], [0, 2], "compute keeps MESH then ALL");
        assert_eq!(
            c.param_vis[..2],
            [D3D12_SHADER_VISIBILITY_ALL, D3D12_SHADER_VISIBILITY_ALL]
        );
        assert_eq!(c.sampler_regs, vec![0, 2]);
    }

    #[test]
    fn build_64_dwords_mixed_full_and_maps_remap() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (ser, deser) = init_cpu_rs_api();
        let params = [
            const_param(0, 20, D3D12_SHADER_VISIBILITY_MESH),
            const_param(1, 20, D3D12_SHADER_VISIBILITY_PIXEL),
            const_param(2, 24, D3D12_SHADER_VISIBILITY_ALL),
        ];
        let samplers = [
            sampler(0, D3D12_SHADER_VISIBILITY_MESH),
            sampler(1, D3D12_SHADER_VISIBILITY_PIXEL),
            sampler(2, D3D12_SHADER_VISIBILITY_ALL),
        ];
        let blob = serialize_test_rs(ser, &params, &samplers);
        let rw = build_root_signature_variants(&blob, false).expect("trimmed 64 DW must fit");
        assert!(!rw.off_is_cbv);
        assert_eq!(rw.gfx_param_map, vec![-1, 0, 1]);
        assert_eq!(rw.compute_param_map, vec![0, -1, 1]);
        let g = inspect_rs_blob(deser, &rw.gfx_blob);
        let c = inspect_rs_blob(deser, &rw.compute_blob);
        assert_eq!(g.cost, 56);
        assert_eq!(c.cost, 56);
        assert!(g.cost <= 64 && c.cost <= 64);
    }

    #[test]
    fn build_64_dwords_all_all_returns_none_cleanly() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (ser, _deser) = init_cpu_rs_api();
        let params = [
            const_param(0, 32, D3D12_SHADER_VISIBILITY_ALL),
            const_param(1, 32, D3D12_SHADER_VISIBILITY_ALL),
        ];
        let samplers = [sampler(0, D3D12_SHADER_VISIBILITY_MESH)];
        let blob = serialize_test_rs(ser, &params, &samplers);
        assert!(
            build_root_signature_variants(&blob, false).is_none(),
            "64 DW all-ALL cannot fit even with compact 8 DW overhead"
        );
    }

    #[test]
    fn build_small_mesh_pixel_keeps_mesh_attempt_and_remaps_to_vertex() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (ser, deser) = init_cpu_rs_api();
        let params = [
            const_param(0, 4, D3D12_SHADER_VISIBILITY_MESH),
            const_param(1, 4, D3D12_SHADER_VISIBILITY_PIXEL),
            const_param(2, 2, D3D12_SHADER_VISIBILITY_ALL),
        ];
        let samplers = [
            sampler(0, D3D12_SHADER_VISIBILITY_MESH),
            sampler(1, D3D12_SHADER_VISIBILITY_PIXEL),
            sampler(2, D3D12_SHADER_VISIBILITY_ALL),
        ];
        let blob = serialize_test_rs(ser, &params, &samplers);
        let rw = build_root_signature_variants(&blob, false)
            .expect("small MESH/PIXEL root signature must fit");
        assert!(!rw.off_is_cbv, "cost 10 + 12 fits full mode");
        assert_eq!(rw.gfx_param_map, vec![0, 1, 2], "GFX keeps MESH attempt");
        assert_eq!(rw.compute_param_map, vec![0, -1, 1]);
        assert_eq!(rw.emu_uav, 2);
        assert_eq!(rw.emu_srv, 4);
        assert_eq!(rw.emu_args_gfx, 5);
        assert_eq!(rw.emu_off_gfx, 6);

        let g = inspect_rs_blob(deser, &rw.gfx_blob);
        assert_eq!(g.param_regs[..3], [0, 1, 2]);
        assert_eq!(
            g.param_vis[..3],
            [
                D3D12_SHADER_VISIBILITY_VERTEX,
                D3D12_SHADER_VISIBILITY_PIXEL,
                D3D12_SHADER_VISIBILITY_ALL
            ],
            "GFX remaps MESH->VERTEX and keeps PIXEL/ALL unchanged"
        );
        assert_eq!(g.sampler_regs, vec![0, 1, 2]);
        assert_eq!(
            g.sampler_vis,
            vec![
                D3D12_SHADER_VISIBILITY_VERTEX,
                D3D12_SHADER_VISIBILITY_PIXEL,
                D3D12_SHADER_VISIBILITY_ALL
            ]
        );
        assert_eq!(g.cost, 10 + 12);
        assert_eq!(
            g.param_types.last().copied(),
            Some(D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS)
        );

        let c = inspect_rs_blob(deser, &rw.compute_blob);
        assert_eq!(c.param_regs[..2], [0, 2]);
        assert_eq!(
            c.param_vis[..2],
            [D3D12_SHADER_VISIBILITY_ALL, D3D12_SHADER_VISIBILITY_ALL]
        );
        assert_eq!(c.sampler_regs, vec![0, 2]);
        assert!(c.sampler_vis.iter().all(|&v| v == D3D12_SHADER_VISIBILITY_ALL));
    }

    #[test]
    fn build_large_mesh_pixel_drops_mesh_attempt_to_fit() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (ser, deser) = init_cpu_rs_api();
        let params = [
            const_param(0, 30, D3D12_SHADER_VISIBILITY_MESH),
            const_param(1, 20, D3D12_SHADER_VISIBILITY_PIXEL),
            const_param(2, 20, D3D12_SHADER_VISIBILITY_ALL),
        ];
        let samplers = [
            sampler(0, D3D12_SHADER_VISIBILITY_MESH),
            sampler(1, D3D12_SHADER_VISIBILITY_PIXEL),
            sampler(2, D3D12_SHADER_VISIBILITY_ALL),
        ];
        let blob = serialize_test_rs(ser, &params, &samplers);
        let rw = build_root_signature_variants(&blob, false)
            .expect("dropping MESH must make the large root signature fit");
        assert!(!rw.off_is_cbv, "compute 50 + 12 = 62, gfx 40 + 12 = 52");
        assert_eq!(
            rw.gfx_param_map,
            vec![-1, 0, 1],
            "large GFX drops MESH and keeps PIXEL+ALL"
        );
        assert_eq!(rw.compute_param_map, vec![0, -1, 1]);

        let g = inspect_rs_blob(deser, &rw.gfx_blob);
        assert_eq!(g.cost, 40 + 12);
        assert_eq!(g.param_regs[..2], [1, 2]);
        assert_eq!(
            g.param_vis[..2],
            [D3D12_SHADER_VISIBILITY_PIXEL, D3D12_SHADER_VISIBILITY_ALL]
        );
        assert_eq!(g.sampler_regs, vec![1, 2]);
        assert_eq!(
            g.sampler_vis,
            vec![D3D12_SHADER_VISIBILITY_PIXEL, D3D12_SHADER_VISIBILITY_ALL]
        );

        let c = inspect_rs_blob(deser, &rw.compute_blob);
        assert_eq!(c.cost, 50 + 12);
        assert_eq!(c.param_regs[..2], [0, 2]);
        assert_eq!(
            c.param_vis[..2],
            [D3D12_SHADER_VISIBILITY_ALL, D3D12_SHADER_VISIBILITY_ALL]
        );
        assert_eq!(c.sampler_regs, vec![0, 2]);
        assert!(c.sampler_vis.iter().all(|&v| v == D3D12_SHADER_VISIBILITY_ALL));
    }

    #[test]
    fn host_root_signature_blob_remaps_mesh_amp_and_clears_deny_flags() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (ser, deser) = init_cpu_rs_api();
        let params = [
            const_param(0, 2, D3D12_SHADER_VISIBILITY_MESH),
            const_param(1, 2, D3D12_SHADER_VISIBILITY_AMPLIFICATION),
            const_param(2, 2, D3D12_SHADER_VISIBILITY_PIXEL),
            const_param(3, 2, D3D12_SHADER_VISIBILITY_ALL),
        ];
        let samplers = [
            sampler(0, D3D12_SHADER_VISIBILITY_MESH),
            sampler(1, D3D12_SHADER_VISIBILITY_AMPLIFICATION),
            sampler(2, D3D12_SHADER_VISIBILITY_PIXEL),
            sampler(3, D3D12_SHADER_VISIBILITY_ALL),
        ];
        let flags = D3D12_ROOT_SIGNATURE_FLAG_DENY_VERTEX_SHADER_ROOT_ACCESS
            | D3D12_ROOT_SIGNATURE_FLAG_DENY_HULL_SHADER_ROOT_ACCESS;
        let blob = serialize_test_rs_flags(ser, &params, &samplers, flags);
        let host = build_host_root_signature_blob(&blob)
            .expect("host-safe root signature blob must serialize");
        let ins = inspect_rs_blob(deser, &host);
        assert_eq!(
            ins.param_types.len(),
            4,
            "host blob keeps exact parameter count (no aux params)"
        );
        assert_eq!(ins.param_regs, vec![0, 1, 2, 3], "parameter order preserved");
        assert_eq!(
            ins.param_vis,
            vec![
                D3D12_SHADER_VISIBILITY_VERTEX,
                D3D12_SHADER_VISIBILITY_HULL,
                D3D12_SHADER_VISIBILITY_PIXEL,
                D3D12_SHADER_VISIBILITY_ALL
            ]
        );
        assert_eq!(ins.sampler_regs, vec![0, 1, 2, 3]);
        assert_eq!(
            ins.sampler_vis,
            vec![
                D3D12_SHADER_VISIBILITY_VERTEX,
                D3D12_SHADER_VISIBILITY_HULL,
                D3D12_SHADER_VISIBILITY_PIXEL,
                D3D12_SHADER_VISIBILITY_ALL
            ]
        );
        assert_eq!(
            ins.flags & (D3D12_ROOT_SIGNATURE_FLAG_DENY_VERTEX_SHADER_ROOT_ACCESS
                | D3D12_ROOT_SIGNATURE_FLAG_DENY_HULL_SHADER_ROOT_ACCESS),
            0,
            "DENY_VERTEX/DENY_HULL flags must be cleared"
        );
        assert_eq!(ins.cost, 8);
    }

    #[test]
    fn gfx_root_signature_flags_helper_clears_all_deny_and_preserves_optional_bits() {
        let all = D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT
            | FLAG_DENY_ANY_SHADER_ROOT_ACCESS
            | D3D12_ROOT_SIGNATURE_FLAG_ALLOW_STREAM_OUTPUT
            | D3D12_ROOT_SIGNATURE_FLAG_CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED
            | D3D12_ROOT_SIGNATURE_FLAG_SAMPLER_HEAP_DIRECTLY_INDEXED;
        let out = gfx_root_signature_flags(all);
        assert_eq!(out & FLAG_DENY_ANY_SHADER_ROOT_ACCESS, 0);
        assert_ne!(out & D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT, 0);
        assert_ne!(out & D3D12_ROOT_SIGNATURE_FLAG_ALLOW_STREAM_OUTPUT, 0);
        assert_ne!(out & D3D12_ROOT_SIGNATURE_FLAG_CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED, 0);
        assert_ne!(out & D3D12_ROOT_SIGNATURE_FLAG_SAMPLER_HEAP_DIRECTLY_INDEXED, 0);
        assert_eq!(
            gfx_root_signature_flags(0),
            D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT
        );
    }

    #[test]
    fn gfx_and_host_root_signatures_clear_all_deny_flags_and_allow_input_layout() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (ser, deser) = init_cpu_rs_api();
        let params = [
            const_param(0, 4, D3D12_SHADER_VISIBILITY_MESH),
            const_param(1, 4, D3D12_SHADER_VISIBILITY_PIXEL),
        ];
        let samplers = [sampler(0, D3D12_SHADER_VISIBILITY_PIXEL)];
        // Original has every DENY flag plus stream output (serializable on inbox D3D12).
        let deny_all = FLAG_DENY_ANY_SHADER_ROOT_ACCESS;
        let orig_flags = deny_all | D3D12_ROOT_SIGNATURE_FLAG_ALLOW_STREAM_OUTPUT;
        let blob = serialize_test_rs_flags(ser, &params, &samplers, orig_flags);

        let rw = build_root_signature_variants(&blob, false).expect("variants must fit");
        assert_eq!(rw.orig_flags, orig_flags);
        let g = inspect_rs_blob(deser, &rw.gfx_blob);
        assert_eq!(
            g.flags & FLAG_DENY_ANY_SHADER_ROOT_ACCESS,
            0,
            "GFX variant must clear every DENY_*_ROOT_ACCESS bit"
        );
        assert_ne!(
            g.flags & D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT,
            0,
            "GFX variant must allow input assembler input layout"
        );
        assert_ne!(
            g.flags & D3D12_ROOT_SIGNATURE_FLAG_ALLOW_STREAM_OUTPUT,
            0,
            "GFX variant preserves ALLOW_STREAM_OUTPUT"
        );
        assert_eq!(rw.gfx_flags, g.flags);

        // Compute variant keeps only heap-direct bits from the original (none set here).
        let c = inspect_rs_blob(deser, &rw.compute_blob);
        assert_eq!(c.flags, 0);
        assert_eq!(c.flags & D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT, 0);
        assert_eq!(c.flags & FLAG_DENY_ANY_SHADER_ROOT_ACCESS, 0);

        // Host-safe root signature variant applies the same GFX flag policy.
        let host = build_host_root_signature_blob(&blob).expect("host blob");
        let h = inspect_rs_blob(deser, &host);
        assert_eq!(h.flags & FLAG_DENY_ANY_SHADER_ROOT_ACCESS, 0);
        assert_ne!(h.flags & D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT, 0);
        assert_ne!(h.flags & D3D12_ROOT_SIGNATURE_FLAG_ALLOW_STREAM_OUTPUT, 0);
    }
}
