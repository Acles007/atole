//! Synthetic DXIL validation for Hito 3 (Block 3.2).
//!
//! Compiles small HLSL compute shaders with `dxc.exe` (Windows SDK or an
//! explicit `DXC_EXE` / `DXC` path), creates real root signatures and compute
//! PSOs on the host Agility device, and inspects `ID3D12InfoQueue` when the
//! Debug Layer is available:
//!
//! * `no_dxr`: SM 6.6 compute shader with `[WaveSize(64)]`,
//!   `ResourceDescriptorHeap[0]`, and a 8-dword `cbuffer UserData` reading
//!   dword 4 (`ud[1].x`). Root signature v1.1 with 8 root constants at
//!   `b0 space0` and direct-heap flags `0xC00`.
//! * `guarded`: SM 6.6/6.7 wave64 compute shader with direct indexing into
//!   `ResourceDescriptorHeap[0]` (UAV) and `[1]` (SRV), separate root
//!   signature.
//! * `miss`: `#ifdef LARP_RT_MISS` shader that declares no `RayQuery` in miss
//!   mode and writes 0. Only the miss variant creates a PSO; the non-miss
//!   branch is compiled for syntax/DXC validation only (Vega 8 has no DXR).
//!
//! Temporary files live in `std::env::temp_dir()` with a
//! `pid+counter` unique directory name and are removed on drop.

#![allow(non_snake_case)]

use std::ffi::{c_void, OsStr, OsString};
use std::mem::{offset_of, size_of};
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicU64, Ordering};

use mh_d3d12_raw::com::ComPtr;
use mh_d3d12_raw::guids::{
    IID_ID3D12_INFO_QUEUE, IID_ID3D12_PIPELINE_STATE, IID_ID3D12_ROOT_SIGNATURE, IID_ID3D12_DEBUG,
};
use mh_d3d12_raw::loader::{RealD3D12, PfnD3D12SerializeVersionedRootSignature};
use mh_d3d12_raw::types::{
    D3D12Message, D3D12_MESSAGE_SEVERITY_CORRUPTION, D3D12_MESSAGE_SEVERITY_ERROR,
};
use mh_d3d12_raw::vtables::{
    ID3D12Debug, ID3D12Device, ID3D12InfoQueue, ID3D12PipelineState, ID3D12RootSignature, ID3DBlob,
};
use windows_sys::core::HRESULT;
use windows_sys::Win32::Foundation::E_INVALIDARG;

// ---------------------------------------------------------------------------
// D3D12 ABI structs (Windows SDK 10.0.26100.0, MSVC x64)
// ---------------------------------------------------------------------------

const D3D_ROOT_SIGNATURE_VERSION_1_1: u32 = 2;
const D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS: u32 = 1;
const D3D12_SHADER_VISIBILITY_ALL: u32 = 0;
const D3D12_ROOT_SIGNATURE_FLAG_CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED: u32 = 0x400;
const D3D12_ROOT_SIGNATURE_FLAG_SAMPLER_HEAP_DIRECTLY_INDEXED: u32 = 0x800;
const DIRECT_HEAP_ROOT_FLAGS: u32 = D3D12_ROOT_SIGNATURE_FLAG_CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED
    | D3D12_ROOT_SIGNATURE_FLAG_SAMPLER_HEAP_DIRECTLY_INDEXED;

const COMPUTE_PIPELINE_STATE_DESC_SIZE: usize = 56;
const COMPUTE_PIPELINE_STATE_STAGE_PREFIX: usize = 24;

#[repr(C)]
#[derive(Clone, Copy)]
struct ShaderBytecode {
    p_shader_bytecode: *const c_void,
    bytecode_length: usize,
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
    p_descriptor_ranges: *const c_void,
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
struct RootSignatureDesc1 {
    num_parameters: u32,
    p_parameters: *const RootParameter1,
    num_static_samplers: u32,
    p_static_samplers: *const c_void,
    flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct VersionedRootSignatureDesc {
    version: u32,
    desc_1_1: RootSignatureDesc1,
}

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
    assert!(size_of::<RootParameterUnion>() == 16);
    assert!(size_of::<RootParameter1>() == 32);
    assert!(offset_of!(RootParameter1, anonymous) == 8);
    assert!(offset_of!(RootParameter1, shader_visibility) == 24);
    assert!(size_of::<RootSignatureDesc1>() == 40);
    assert!(offset_of!(RootSignatureDesc1, p_parameters) == 8);
    assert!(offset_of!(RootSignatureDesc1, num_static_samplers) == 16);
    assert!(offset_of!(RootSignatureDesc1, p_static_samplers) == 24);
    assert!(offset_of!(RootSignatureDesc1, flags) == 32);
    assert!(size_of::<VersionedRootSignatureDesc>() == 48);
    assert!(offset_of!(VersionedRootSignatureDesc, desc_1_1) == 8);
    assert!(size_of::<ComputePipelineStateDesc>() == COMPUTE_PIPELINE_STATE_DESC_SIZE);
    assert!(offset_of!(ComputePipelineStateDesc, cs) == 8);
    assert!(offset_of!(ComputePipelineStateDesc, tail) == 24);
};

// ---------------------------------------------------------------------------
// Synthetic HLSL sources
// ---------------------------------------------------------------------------

const NO_DXR_HLSL: &str = r#"
cbuffer UserData : register(b0, space0) { uint4 ud[2]; };

[WaveSize(64)]
[numthreads(64, 1, 1)]
void main(uint3 tid : SV_DispatchThreadID)
{
    if (tid.x == 0) {
        RWByteAddressBuffer dst = ResourceDescriptorHeap[0];
        dst.Store(0, ud[1].x);
    }
}
"#;

const GUARDED_HLSL: &str = r#"
cbuffer UserData : register(b0, space0) { uint4 ud[2]; };

[WaveSize(64)]
[numthreads(64, 1, 1)]
void main(uint3 tid : SV_DispatchThreadID)
{
    if (tid.x == 0) {
        Buffer<uint> src = ResourceDescriptorHeap[1];
        RWByteAddressBuffer dst = ResourceDescriptorHeap[0];
        dst.Store(0, ud[0].x + src[0]);
    }
}
"#;

const MISS_HLSL: &str = r#"
#ifdef LARP_RT_MISS
cbuffer UserData : register(b0, space0) { uint4 ud[2]; };
[WaveSize(64)]
[numthreads(64, 1, 1)]
void main(uint3 tid : SV_DispatchThreadID)
{
    if (tid.x == 0) {
        RWByteAddressBuffer dst = ResourceDescriptorHeap[0];
        dst.Store(0, 0);
    }
}
#else
RaytracingAccelerationStructure g_scene : register(t0, space0);
RWByteAddressBuffer g_out : register(u0, space0);
cbuffer UserData : register(b0, space0) { uint4 ud[2]; };
[WaveSize(64)]
[numthreads(64, 1, 1)]
void main(uint3 tid : SV_DispatchThreadID)
{
    RayDesc ray;
    ray.Origin = float3(0, 0, 0);
    ray.Direction = float3(0, 0, 1);
    ray.TMin = 0.0;
    ray.TMax = 1.0;
    RayQuery<RAY_FLAG_NONE> q;
    q.TraceRayInline(g_scene, RAY_FLAG_NONE, 0xFF, ray);
    while (q.Proceed()) { }
    g_out.Store(0, q.CommittedStatus() == COMMITTED_TRIANGLE_HIT ? 1u : 0u);
}
#endif
"#;

// ---------------------------------------------------------------------------
// DXC discovery
// ---------------------------------------------------------------------------

fn trim_env_path(value: Option<OsString>) -> Option<PathBuf> {
    let value = value?;
    let text = value.to_string_lossy();
    let trimmed = text.trim().trim_matches('"');
    if trimmed.is_empty() {
        None
    } else {
        Some(PathBuf::from(trimmed))
    }
}

fn env_dxc_candidate(var: &str) -> Option<PathBuf> {
    let path = trim_env_path(std::env::var_os(var))?;
    if path.is_dir() {
        Some(path.join("dxc.exe"))
    } else {
        Some(path)
    }
}

fn path_key(path: &Path) -> String {
    path.to_string_lossy()
        .replace('/', "\\")
        .trim_end_matches('\\')
        .to_ascii_lowercase()
}

fn push_unique_path(out: &mut Vec<PathBuf>, path: PathBuf) {
    if path.as_os_str().is_empty() {
        return;
    }
    let key = path_key(&path);
    if key.is_empty() || out.iter().any(|existing| path_key(existing) == key) {
        return;
    }
    out.push(path);
}

/// Builds the ordered, de-duplicated `dxc.exe` candidate list:
/// explicit env paths (`DXC_EXE`, `DXC`), `PATH` directories, then Windows
/// Kits `bin\<version>\x64` directories (already sorted newest first).
fn build_dxc_candidates(
    env_paths: &[Option<PathBuf>],
    path_var: Option<&OsStr>,
    kit_x64_dirs: &[PathBuf],
) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for candidate in env_paths.iter().flatten() {
        push_unique_path(&mut out, candidate.clone());
    }
    if let Some(path_var) = path_var {
        for dir in std::env::split_paths(path_var) {
            if dir.as_os_str().is_empty() {
                continue;
            }
            push_unique_path(&mut out, dir.join("dxc.exe"));
        }
    }
    for dir in kit_x64_dirs {
        push_unique_path(&mut out, dir.join("dxc.exe"));
    }
    out
}

fn kit_version_parts(name: &str) -> Vec<u64> {
    name.split('.')
        .map(|part| part.parse::<u64>().unwrap_or(0))
        .collect()
}

fn sort_kits_newest_first(entries: &mut [(String, PathBuf)]) {
    entries.sort_by(|a, b| {
        let ka = kit_version_parts(&a.0);
        let kb = kit_version_parts(&b.0);
        kb.cmp(&ka).then_with(|| b.0.cmp(&a.0))
    });
}

fn windows_kits_x64_dirs() -> Vec<PathBuf> {
    let mut out = Vec::new();
    for var in ["ProgramFiles(x86)", "ProgramFiles"] {
        let Some(pf) = std::env::var_os(var) else {
            continue;
        };
        let pf = PathBuf::from(pf);
        if pf.as_os_str().is_empty() {
            continue;
        }
        let bin_root = pf.join("Windows Kits").join("10").join("bin");
        let Ok(entries) = std::fs::read_dir(&bin_root) else {
            continue;
        };
        let mut versions: Vec<(String, PathBuf)> = Vec::new();
        for entry in entries.flatten() {
            let x64_dir = entry.path().join("x64");
            if x64_dir.join("dxc.exe").is_file() {
                versions.push((entry.file_name().to_string_lossy().into_owned(), x64_dir));
            }
        }
        sort_kits_newest_first(&mut versions);
        for (_, dir) in versions {
            push_unique_path(&mut out, dir);
        }
    }
    out
}

fn discover_dxc() -> Option<PathBuf> {
    let env_paths = [env_dxc_candidate("DXC_EXE"), env_dxc_candidate("DXC")];
    let path_var = std::env::var_os("PATH");
    let kit_dirs = windows_kits_x64_dirs();
    let candidates = build_dxc_candidates(&env_paths, path_var.as_deref(), &kit_dirs);
    candidates.into_iter().find(|candidate| candidate.is_file())
}

// ---------------------------------------------------------------------------
// Temporary workspace (never inside the repository)
// ---------------------------------------------------------------------------

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new() -> Result<Self, String> {
        let base = std::env::temp_dir();
        for _ in 0..32 {
            let serial = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = base.join(format!(
                "atole-dxil-validation-{}-{serial}",
                std::process::id()
            ));
            match std::fs::create_dir(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => {
                    return Err(format!("create dxil validation temp dir failed: {err}"));
                }
            }
        }
        Err("create dxil validation temp dir failed: exhausted names".to_owned())
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn sanitize_diagnostic(text: &str, workdir: &Path) -> String {
    let work = workdir.to_string_lossy();
    let mut out = String::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let scrubbed = line.replace(work.as_ref(), "<tmp>");
        for ch in scrubbed.chars() {
            if out.len() >= 240 {
                break;
            }
            out.push(if ch.is_control() { ' ' } else { ch });
        }
        if out.len() >= 240 {
            break;
        }
        out.push_str("; ");
    }
    out.trim_end_matches([';', ' ']).to_owned()
}

fn compile_hlsl(
    dxc: &Path,
    workdir: &Path,
    name: &str,
    target: &str,
    hlsl: &str,
    extra_args: &[&str],
) -> Result<Vec<u8>, String> {
    let src_path = workdir.join(format!("{name}.hlsl"));
    let out_path = workdir.join(format!("{name}.dxil"));
    std::fs::write(&src_path, hlsl.as_bytes())
        .map_err(|err| format!("write hlsl {name} failed: {err}"))?;

    let mut command = std::process::Command::new(dxc);
    command.arg("-T").arg(target);
    command.arg("-E").arg("main");
    command.arg("-O3");
    for arg in extra_args {
        command.arg(arg);
    }
    command.arg("-Fo").arg(&out_path).arg(&src_path);
    let output = command
        .output()
        .map_err(|err| format!("spawn dxc failed for {name}: {err}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = sanitize_diagnostic(&stderr, workdir);
        return Err(if detail.is_empty() {
            format!(
                "dxc compile failed for {name} ({target}): status={:?}",
                output.status.code()
            )
        } else {
            format!(
                "dxc compile failed for {name} ({target}): status={:?} detail={detail}",
                output.status.code()
            )
        });
    }
    let bytes = std::fs::read(&out_path)
        .map_err(|err| format!("read compiled dxil {name} failed: {err}"))?;
    if bytes.is_empty() {
        return Err(format!("dxc produced empty dxil for {name}"));
    }
    Ok(bytes)
}

// ---------------------------------------------------------------------------
// D3D12 device, root signature, PSO and InfoQueue helpers
// ---------------------------------------------------------------------------

pub(crate) fn enable_debug_layer(d3d12: &RealD3D12) -> bool {
    let Some(get_debug_interface) = d3d12.get_debug_interface else {
        return false;
    };
    let mut raw: *mut c_void = ptr::null_mut();
    // SAFETY: `get_debug_interface` was resolved from System32\d3d12.dll,
    // `IID_ID3D12_DEBUG` matches `ID3D12Debug`, and `raw` is writable.
    let hr = unsafe { get_debug_interface(&IID_ID3D12_DEBUG, &mut raw) };
    if hr < 0 || raw.is_null() {
        return false;
    }
    // SAFETY: `D3D12GetDebugInterface` succeeded and returned one owning
    // reference to an `ID3D12Debug`.
    let Some(debug) = (unsafe { ComPtr::<ID3D12Debug>::from_raw(raw.cast::<ID3D12Debug>()) })
    else {
        return false;
    };
    // SAFETY: `debug` owns a live `ID3D12Debug`; `EnableDebugLayer` (slot 3)
    // returns void. `D3D12GetDebugInterface` already failed above if the
    // debug layer DLL is unavailable.
    unsafe { ((*(*debug.as_ptr()).vtbl).enable_debug_layer)(debug.as_ptr()) };
    true
}

fn blob_parts(blob: &ComPtr<ID3DBlob>) -> (*const u8, usize) {
    // SAFETY: `blob` owns a live `ID3DBlob`; vtbl slots 3/4 return its buffer.
    unsafe {
        let vtbl = &*(*blob.as_ptr()).vtbl;
        let ptr = (vtbl.get_buffer_pointer)(blob.as_ptr()) as *const u8;
        let len = (vtbl.get_buffer_size)(blob.as_ptr());
        (ptr, len)
    }
}

fn blob_text(blob: &ComPtr<ID3DBlob>) -> String {
    let (ptr, len) = blob_parts(blob);
    if ptr.is_null() || len == 0 {
        return String::new();
    }
    // SAFETY: `blob` keeps the buffer alive for the slice's lifetime; text is
    // copied out before the blob drops.
    let bytes = unsafe { std::slice::from_raw_parts(ptr, len) };
    let text = String::from_utf8_lossy(bytes);
    text.trim_end_matches('\0')
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect::<String>()
        .trim()
        .to_owned()
}

fn create_root_signature(
    device: &ComPtr<ID3D12Device>,
    d3d12: &RealD3D12,
    root_constants_dwords: u32,
    flags: u32,
) -> Result<ComPtr<ID3D12RootSignature>, String> {
    let serialize: PfnD3D12SerializeVersionedRootSignature = d3d12
        .serialize_versioned_root_signature
        .ok_or_else(|| "D3D12SerializeVersionedRootSignature unavailable".to_owned())?;

    let parameter = RootParameter1 {
        parameter_type: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
        anonymous: RootParameterUnion {
            constants: RootConstants {
                shader_register: 0,
                register_space: 0,
                num_32bit_values: root_constants_dwords,
            },
        },
        shader_visibility: D3D12_SHADER_VISIBILITY_ALL,
    };
    let desc = VersionedRootSignatureDesc {
        version: D3D_ROOT_SIGNATURE_VERSION_1_1,
        desc_1_1: RootSignatureDesc1 {
            num_parameters: 1,
            p_parameters: &parameter,
            num_static_samplers: 0,
            p_static_samplers: ptr::null(),
            flags,
        },
    };

    let mut blob_raw: *mut ID3DBlob = ptr::null_mut();
    let mut error_raw: *mut ID3DBlob = ptr::null_mut();
    // SAFETY: `desc` points at live stack data; both out pointers are writable.
    let hr = unsafe {
        serialize(
            (&desc as *const VersionedRootSignatureDesc).cast::<c_void>(),
            &mut blob_raw,
            &mut error_raw,
        )
    };
    // SAFETY: `error_raw` is either null or an owning `ID3DBlob` returned by D3D12.
    let error_blob = unsafe { ComPtr::<ID3DBlob>::from_raw(error_raw) };
    if hr < 0 || blob_raw.is_null() {
        let reason = error_blob.as_ref().map(blob_text).unwrap_or_default();
        if !blob_raw.is_null() {
            // SAFETY: release any blob returned alongside the error path.
            drop(unsafe { ComPtr::<ID3DBlob>::from_raw(blob_raw) });
        }
        return Err(if reason.is_empty() {
            format!(
                "D3D12SerializeVersionedRootSignature failed (0x{:08x})",
                hr as u32
            )
        } else {
            format!(
                "D3D12SerializeVersionedRootSignature failed (0x{:08x}): {reason}",
                hr as u32
            )
        });
    }
    // SAFETY: `blob_raw` is non-null and an owning `ID3DBlob` reference.
    let blob = unsafe { ComPtr::<ID3DBlob>::from_raw(blob_raw) }
        .ok_or_else(|| "null root signature blob".to_owned())?;
    drop(error_blob);
    let (blob_ptr, blob_len) = blob_parts(&blob);
    if blob_ptr.is_null() || blob_len == 0 {
        return Err("empty serialized root signature".to_owned());
    }

    // SAFETY: `device` owns a live `ID3D12Device`; `blob_ptr` covers
    // `blob_len` bytes while `blob` is alive; `raw_rs` is writable.
    let mut raw_rs: *mut c_void = ptr::null_mut();
    let hr = unsafe {
        let vtbl = &*(*device.as_ptr()).vtbl;
        (vtbl.create_root_signature)(
            device.as_ptr(),
            0,
            blob_ptr.cast::<c_void>(),
            blob_len,
            &IID_ID3D12_ROOT_SIGNATURE,
            &mut raw_rs,
        )
    };
    if hr < 0 || raw_rs.is_null() {
        if !raw_rs.is_null() {
            drop(unsafe { ComPtr::<ID3D12RootSignature>::from_raw(raw_rs.cast()) });
        }
        return Err(format!("CreateRootSignature failed (0x{:08x})", hr as u32));
    }
    // SAFETY: `CreateRootSignature` succeeded with `IID_ID3D12_ROOT_SIGNATURE`.
    unsafe { ComPtr::<ID3D12RootSignature>::from_raw(raw_rs.cast::<ID3D12RootSignature>()) }
        .ok_or_else(|| "null root signature".to_owned())
}

fn create_compute_pso(
    device: &ComPtr<ID3D12Device>,
    root_signature: &ComPtr<ID3D12RootSignature>,
    dxil: &[u8],
) -> Result<ComPtr<ID3D12PipelineState>, String> {
    let desc = ComputePipelineStateDesc {
        p_root_signature: root_signature.as_ptr().cast::<c_void>(),
        cs: ShaderBytecode {
            p_shader_bytecode: dxil.as_ptr().cast::<c_void>(),
            bytecode_length: dxil.len(),
        },
        tail: [0u8; COMPUTE_PIPELINE_STATE_DESC_SIZE - COMPUTE_PIPELINE_STATE_STAGE_PREFIX],
    };
    let mut raw_pso: *mut c_void = ptr::null_mut();
    // SAFETY: `device` owns a live `ID3D12Device`; `desc` points at a live
    // root signature and DXIL bytes; `raw_pso` is writable.
    let hr: HRESULT = unsafe {
        let vtbl = &*(*device.as_ptr()).vtbl;
        (vtbl.create_compute_pipeline_state)(
            device.as_ptr(),
            (&desc as *const ComputePipelineStateDesc).cast::<c_void>(),
            &IID_ID3D12_PIPELINE_STATE,
            &mut raw_pso,
        )
    };
    if hr < 0 || raw_pso.is_null() {
        if !raw_pso.is_null() {
            drop(unsafe { ComPtr::<ID3D12PipelineState>::from_raw(raw_pso.cast()) });
        }
        return Err(format!("CreateComputePipelineState failed (0x{:08x})", hr as u32));
    }
    // SAFETY: `CreateComputePipelineState` succeeded with `IID_ID3D12_PIPELINE_STATE`.
    unsafe { ComPtr::<ID3D12PipelineState>::from_raw(raw_pso.cast::<ID3D12PipelineState>()) }
        .ok_or_else(|| "null compute pipeline state".to_owned())
}

fn drain_info_queue_errors(queue: &ComPtr<ID3D12InfoQueue>) -> u64 {
    let mut errors = 0u64;
    // SAFETY: `queue` owns a live `ID3D12InfoQueue`; vtbl slots 4/5/8 are
    // ClearStoredMessages, GetMessage and GetNumStoredMessages.
    unsafe {
        let vtbl = &*(*queue.as_ptr()).vtbl;
        let count = (vtbl.get_num_stored_messages)(queue.as_ptr());
        for index in 0..count {
            let mut required: usize = 0;
            let _ = (vtbl.get_message)(queue.as_ptr(), index, ptr::null_mut(), &mut required);
            let bytes = required.max(size_of::<D3D12Message>());
            let words = bytes.div_ceil(8);
            let mut storage = vec![0u64; words];
            let mut length = words * 8;
            let hr = (vtbl.get_message)(
                queue.as_ptr(),
                index,
                storage.as_mut_ptr().cast::<D3D12Message>(),
                &mut length,
            );
            if hr < 0 || length < size_of::<D3D12Message>() {
                continue;
            }
            // SAFETY: `storage` is 8-byte aligned and at least the size of
            // `D3D12Message`; the runtime filled it on success.
            let message = &*(storage.as_ptr().cast::<D3D12Message>());
            if matches!(
                message.severity,
                D3D12_MESSAGE_SEVERITY_CORRUPTION | D3D12_MESSAGE_SEVERITY_ERROR
            ) || message.id == E_INVALIDARG as u32
            {
                errors = errors.saturating_add(1);
            }
        }
        (vtbl.clear_stored_messages)(queue.as_ptr());
    }
    errors
}

/// Keeps the debug layer from raising break exceptions or calling
/// `OutputDebugString` for every validation message. Stored messages remain
/// available through [`info_queue_messages`].
pub(crate) fn quiet_debug_layer(device: *mut c_void) {
    if device.is_null() {
        return;
    }
    // SAFETY: `device` is a live ID3D12Device pointer; slot 0 is QueryInterface.
    let raw_queue = unsafe {
        let vtbl = *(device as *const *const usize);
        if vtbl.is_null() {
            return;
        }
        let query_interface: unsafe extern "system" fn(
            *mut c_void,
            *const windows_sys::core::GUID,
            *mut *mut c_void,
        ) -> HRESULT = std::mem::transmute(*vtbl);
        let mut raw = ptr::null_mut();
        let hr = query_interface(device, &IID_ID3D12_INFO_QUEUE, &mut raw);
        if hr < 0 || raw.is_null() {
            return;
        }
        raw
    };
    // SAFETY: QueryInterface succeeded with IID_ID3D12_INFO_QUEUE.
    let Some(queue) = (unsafe { ComPtr::<ID3D12InfoQueue>::from_raw(raw_queue.cast()) }) else {
        return;
    };
    // SAFETY: `queue` owns a live ID3D12InfoQueue; slots 31/36 are
    // SetBreakOnSeverity and SetMuteDebugOutput.
    unsafe {
        let vtbl = &*(*queue.as_ptr()).vtbl;
        let set_break: unsafe extern "system" fn(*mut c_void, u32, i32) =
            std::mem::transmute(vtbl.set_break_on_severity);
        for severity in 0..=5u32 {
            set_break(queue.as_ptr().cast::<c_void>(), severity, 0);
        }
        let set_mute: unsafe extern "system" fn(*mut c_void, i32) =
            std::mem::transmute(vtbl.set_mute_debug_output);
        set_mute(queue.as_ptr().cast::<c_void>(), 1);
    }
}

/// Drains diagnostic text from a live debug device's `ID3D12InfoQueue`
/// (used when `ATOLE_D3D12_DEBUG` is set to diagnose host PSO failures and
/// device removals).
///
/// Returns up to the last 96 CORRUPTION/ERROR messages (the invalid call that
/// removes the device is usually an ERROR) and, when there are none, the last
/// 32 stored messages for context.
pub(crate) fn info_queue_messages(device: *mut c_void) -> Vec<String> {
    if device.is_null() {
        return Vec::new();
    }
    let mut out = Vec::new();
    // SAFETY: `device` is a live ID3D12Device pointer; slot 0 is QueryInterface.
    let raw_queue = unsafe {
        let vtbl = *(device as *const *const usize);
        if vtbl.is_null() {
            return out;
        }
        let query_interface: unsafe extern "system" fn(
            *mut c_void,
            *const windows_sys::core::GUID,
            *mut *mut c_void,
        ) -> HRESULT = std::mem::transmute(*vtbl);
        let mut raw = ptr::null_mut();
        let hr = query_interface(device, &IID_ID3D12_INFO_QUEUE, &mut raw);
        if hr < 0 || raw.is_null() {
            return out;
        }
        raw
    };
    // SAFETY: QueryInterface succeeded with IID_ID3D12_INFO_QUEUE.
    let Some(queue) = (unsafe { ComPtr::<ID3D12InfoQueue>::from_raw(raw_queue.cast()) }) else {
        return out;
    };
    // SAFETY: `queue` owns a live ID3D12InfoQueue; slots 4/5/8 are
    // ClearStoredMessages, GetMessage, GetNumStoredMessages.
    unsafe {
        let vtbl = &*(*queue.as_ptr()).vtbl;
        let count = (vtbl.get_num_stored_messages)(queue.as_ptr());
        let tail = count.min(65_536);
        let start = count - tail;
        let mut errors: Vec<String> = Vec::new();
        let mut recent: Vec<String> = Vec::new();
        for index in start..count {
            let mut required: usize = 0;
            let _ = (vtbl.get_message)(queue.as_ptr(), index, ptr::null_mut(), &mut required);
            let bytes = required.max(size_of::<D3D12Message>());
            let words = bytes.div_ceil(8);
            let mut storage = vec![0u64; words];
            let mut length = words * 8;
            let hr = (vtbl.get_message)(
                queue.as_ptr(),
                index,
                storage.as_mut_ptr().cast::<D3D12Message>(),
                &mut length,
            );
            if hr < 0 || length < size_of::<D3D12Message>() {
                continue;
            }
            let message = &*(storage.as_ptr().cast::<D3D12Message>());
            let text = if message.p_description.is_null() || message.description_byte_length == 0 {
                String::new()
            } else {
                let bytes = std::slice::from_raw_parts(
                    message.p_description.cast::<u8>(),
                    message.description_byte_length,
                );
                String::from_utf8_lossy(bytes)
                    .trim_end_matches('\0')
                    .replace(['\r', '\n'], " ")
            };
            let line = format!(
                "severity={} id=0x{:x} message=\"{}\"",
                message.severity,
                message.id,
                text.chars().take(400).collect::<String>()
            );
            if message.severity <= 1 {
                if errors.len() >= 96 {
                    errors.remove(0);
                }
                errors.push(line.clone());
            }
            if recent.len() >= 32 {
                recent.remove(0);
            }
            recent.push(line);
        }
        out.push(format!(
            "stored_messages={count} scanned={tail} error_messages={}",
            errors.len()
        ));
        if errors.is_empty() {
            out.extend(recent);
        } else {
            out.extend(errors);
        }
        (vtbl.clear_stored_messages)(queue.as_ptr());
    }
    out
}

fn run_compute_validation(
    name: &str,
    device: &ComPtr<ID3D12Device>,
    d3d12: &RealD3D12,
    dxil: &[u8],
    info_queue: Option<&ComPtr<ID3D12InfoQueue>>,
    total_errors: &mut u64,
) -> Result<(), String> {
    let root = create_root_signature(device, d3d12, 8, DIRECT_HEAP_ROOT_FLAGS)?;
    let pso_result = create_compute_pso(device, &root, dxil);
    if let Some(queue) = info_queue {
        *total_errors = total_errors.saturating_add(drain_info_queue_errors(queue));
    }
    pso_result
        .map(|_pso| ())
        .map_err(|err| format!("pso_{name} failed: {err}"))
}

/// Formats the sanitized one-line CLI summary (no paths).
pub fn format_validation_summary(debug_layer: bool, info_queue_errors: u64) -> String {
    format!(
        "validate_dxil: dxc=ok debug_layer={} pso_no_dxr=ok pso_guarded=ok pso_miss=ok info_queue_errors={}",
        if debug_layer { "on" } else { "unavailable" },
        info_queue_errors
    )
}

/// Runs the `atole-cli --validate-dxil` synthetic shader validation.
pub fn run_cli() -> Result<(), String> {
    let Some(dxc) = discover_dxc() else {
        println!("validate_dxil: skipped=dxc_missing");
        return Ok(());
    };

    let d3d12 = RealD3D12::load(ptr::null_mut()).map_err(|err| format!("d3d12 load: {err}"))?;
    let debug_enabled = enable_debug_layer(&d3d12);
    let (device, probe) = crate::gpu::probe_host_with_device()
        .map_err(|err| format!("host D3D12 device creation failed: {err}"))?;
    let info_queue = if debug_enabled {
        // SAFETY: `IID_ID3D12_INFO_QUEUE` matches `ID3D12InfoQueue`.
        unsafe { device.query_interface::<ID3D12InfoQueue>(&IID_ID3D12_INFO_QUEUE) }.ok()
    } else {
        None
    };
    let debug_layer_on = info_queue.is_some();
    if let Some(queue) = &info_queue {
        // SAFETY: `queue` owns a live `ID3D12InfoQueue`.
        unsafe {
            let vtbl = &*(*queue.as_ptr()).vtbl;
            (vtbl.clear_stored_messages)(queue.as_ptr());
        }
    }

    let work = TempDirGuard::new()?;
    let target_no_dxr = "cs_6_6";
    let target_guarded = if probe.highest_shader_model >= 0x67 {
        "cs_6_7"
    } else {
        "cs_6_6"
    };
    let target_miss = "cs_6_6";

    let no_dxr = compile_hlsl(&dxc, &work.path, "no_dxr", target_no_dxr, NO_DXR_HLSL, &[])?;
    let guarded = compile_hlsl(
        &dxc,
        &work.path,
        "guarded",
        target_guarded,
        GUARDED_HLSL,
        &[],
    )?;
    let miss = compile_hlsl(
        &dxc,
        &work.path,
        "miss",
        target_miss,
        MISS_HLSL,
        &["-D", "LARP_RT_MISS=1"],
    )?;
    // Compile-only check of the non-miss RayQuery branch; Vega 8 has no DXR,
    // so no PSO is created for this variant.
    let _miss_rt_compile_only = compile_hlsl(
        &dxc,
        &work.path,
        "miss_rt_compile_only",
        target_miss,
        MISS_HLSL,
        &[],
    )?;

    let mut total_errors = 0u64;
    run_compute_validation(
        "no_dxr",
        &device,
        &d3d12,
        &no_dxr,
        info_queue.as_ref(),
        &mut total_errors,
    )?;
    run_compute_validation(
        "guarded",
        &device,
        &d3d12,
        &guarded,
        info_queue.as_ref(),
        &mut total_errors,
    )?;
    run_compute_validation(
        "miss",
        &device,
        &d3d12,
        &miss,
        info_queue.as_ref(),
        &mut total_errors,
    )?;

    if debug_layer_on && total_errors != 0 {
        return Err(format!(
            "debug layer reported {total_errors} error(s) during DXIL validation"
        ));
    }
    println!("{}", format_validation_summary(debug_layer_on, total_errors));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn abi_struct_layouts_match_sdk() {
        assert_eq!(size_of::<ShaderBytecode>(), 16);
        assert_eq!(size_of::<RootConstants>(), 12);
        assert_eq!(size_of::<RootDescriptor1>(), 12);
        assert_eq!(size_of::<RootDescriptorTable1>(), 16);
        assert_eq!(offset_of!(RootDescriptorTable1, p_descriptor_ranges), 8);
        assert_eq!(size_of::<RootParameterUnion>(), 16);
        assert_eq!(size_of::<RootParameter1>(), 32);
        assert_eq!(offset_of!(RootParameter1, parameter_type), 0);
        assert_eq!(offset_of!(RootParameter1, anonymous), 8);
        assert_eq!(offset_of!(RootParameter1, shader_visibility), 24);
        assert_eq!(size_of::<RootSignatureDesc1>(), 40);
        assert_eq!(offset_of!(RootSignatureDesc1, p_parameters), 8);
        assert_eq!(offset_of!(RootSignatureDesc1, num_static_samplers), 16);
        assert_eq!(offset_of!(RootSignatureDesc1, p_static_samplers), 24);
        assert_eq!(offset_of!(RootSignatureDesc1, flags), 32);
        assert_eq!(size_of::<VersionedRootSignatureDesc>(), 48);
        assert_eq!(offset_of!(VersionedRootSignatureDesc, version), 0);
        assert_eq!(offset_of!(VersionedRootSignatureDesc, desc_1_1), 8);
        assert_eq!(size_of::<ComputePipelineStateDesc>(), 56);
        assert_eq!(offset_of!(ComputePipelineStateDesc, p_root_signature), 0);
        assert_eq!(offset_of!(ComputePipelineStateDesc, cs), 8);
        assert_eq!(offset_of!(ComputePipelineStateDesc, tail), 24);
        assert_eq!(size_of::<D3D12Message>(), 32);
        assert_eq!(offset_of!(D3D12Message, severity), 4);
        assert_eq!(offset_of!(D3D12Message, id), 8);
        assert_eq!(DIRECT_HEAP_ROOT_FLAGS, 0xC00);
        assert_eq!(D3D_ROOT_SIGNATURE_VERSION_1_1, 2);
    }

    #[test]
    fn dxc_candidates_follow_env_path_kits_order_and_dedupe() {
        let env_paths = [
            Some(PathBuf::from(r"C:\exe\dxc.exe")),
            Some(PathBuf::from(r"C:\tools\dxc.exe")),
        ];
        let path_var = OsStr::new(r"C:\path_a;C:\path_b;C:\exe;C:\path_a");
        let kits = [
            PathBuf::from(r"C:\kits\10.0.26100.0\x64"),
            PathBuf::from(r"C:\kits\10.0.22621.0\x64"),
        ];
        let got = build_dxc_candidates(&env_paths, Some(path_var), &kits);
        assert_eq!(
            got,
            vec![
                PathBuf::from(r"C:\exe\dxc.exe"),
                PathBuf::from(r"C:\tools\dxc.exe"),
                PathBuf::from(r"C:\path_a\dxc.exe"),
                PathBuf::from(r"C:\path_b\dxc.exe"),
                PathBuf::from(r"C:\kits\10.0.26100.0\x64\dxc.exe"),
                PathBuf::from(r"C:\kits\10.0.22621.0\x64\dxc.exe"),
            ]
        );
    }

    #[test]
    fn kits_versions_sort_newest_first() {
        let mut entries = vec![
            ("10.0.22621.0".to_owned(), PathBuf::from("old")),
            ("10.0.26100.0".to_owned(), PathBuf::from("new")),
            ("10.0.26100.1000".to_owned(), PathBuf::from("patch")),
        ];
        sort_kits_newest_first(&mut entries);
        let names: Vec<&str> = entries
            .iter()
            .map(|(_, path)| path.to_str().unwrap())
            .collect();
        assert_eq!(names, vec!["patch", "new", "old"]);
    }

    #[test]
    fn temp_dir_guard_is_unique_outside_repo_and_cleaned() {
        let first = TempDirGuard::new().expect("first temp dir");
        let second = TempDirGuard::new().expect("second temp dir");
        assert_ne!(first.path, second.path);
        assert!(first.path.starts_with(std::env::temp_dir()));
        assert!(first.path.is_dir());
        let first_path = first.path.clone();
        drop(first);
        assert!(!first_path.exists());
    }

    #[test]
    fn summary_line_reports_debug_layer_and_error_count() {
        assert_eq!(
            format_validation_summary(true, 0),
            "validate_dxil: dxc=ok debug_layer=on pso_no_dxr=ok pso_guarded=ok pso_miss=ok info_queue_errors=0"
        );
        let unavailable = format_validation_summary(false, 0);
        assert!(unavailable.contains("debug_layer=unavailable"));
        assert!(unavailable.contains("pso_no_dxr=ok"));
        assert!(unavailable.contains("pso_guarded=ok"));
        assert!(unavailable.contains("pso_miss=ok"));
        assert!(unavailable.contains("info_queue_errors=0"));
    }

    #[test]
    fn diagnostics_scrub_temp_workdir_path() {
        let work = PathBuf::from(r"C:\Temp\atole-dxil-1");
        let text = "C:\\Temp\\atole-dxil-1\\miss.hlsl:1:2: error: bad";
        let scrubbed = sanitize_diagnostic(text, &work);
        assert!(!scrubbed.contains(r"C:\Temp"));
        assert!(scrubbed.contains("<tmp>"));
        assert!(scrubbed.contains("error: bad"));
    }
}
