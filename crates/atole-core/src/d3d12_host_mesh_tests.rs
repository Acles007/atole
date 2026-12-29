//! Synthetic real-D3D12 integration tests for the pinned `mesh-hybrid-rs
//! v0.10.16` in-process path (`atole-mh` + `mh_bridge`).
//!
//! Tests are fully synthetic (inline HLSL compiled with DXC at test time; no
//! title data) and skip cleanly when no D3D12 device or DXC is available.

use super::*;
use crate::mh_bridge;
use atole_mh::mh_d3d12_raw::guids::{
    IID_ID3D12_COMMAND_ALLOCATOR, IID_ID3D12_COMMAND_QUEUE, IID_ID3D12_COMMAND_SIGNATURE,
    IID_ID3D12_DESCRIPTOR_HEAP, IID_ID3D12_FENCE, IID_ID3D12_PIPELINE_STATE,
    IID_ID3D12_RESOURCE, IID_ID3D12_ROOT_SIGNATURE,
};
use atole_mh::mh_d3d12_raw::types::{
    D3D12BlendDesc, D3D12CommandSignatureDesc, D3D12CpuDescriptorHandle, D3D12DepthStencilDesc,
    D3D12DescriptorHeapDesc, D3D12HeapProperties, D3D12IndexBufferView,
    D3D12IndirectArgumentDesc, D3D12Range,
    D3D12RasterizerDesc, D3D12ResourceBarrier, D3D12ResourceDesc,
    D3D12RtFormatArray, D3D12ShaderBytecode, DxgiSampleDesc, D3D12_BLEND_ONE,
    D3D12_BLEND_OP_ADD, D3D12_BLEND_ZERO, D3D12_COLOR_WRITE_ENABLE_ALL, D3D12_CULL_MODE_NONE,
    D3D12_DEPTH_WRITE_MASK_ZERO, D3D12_DESCRIPTOR_HEAP_FLAG_NONE,
    D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE, D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
    D3D12_DESCRIPTOR_HEAP_TYPE_RTV, D3D12_FILL_MODE_SOLID, D3D12_HEAP_FLAG_NONE,
    D3D12_HEAP_TYPE_DEFAULT, D3D12_HEAP_TYPE_READBACK, D3D12_HEAP_TYPE_UPLOAD,
    D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH_MESH, D3D12_LOGIC_OP_NOOP,
    D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_BLEND, D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL,
    D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL_FORMAT, D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_MS,
    D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PRIMITIVE_TOPOLOGY, D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PS,
    D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RASTERIZER, D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RENDER_TARGET_FORMATS,
    D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_ROOT_SIGNATURE, D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_DESC,
    D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_MASK, D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_VS,
    D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE, D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
    D3D12_RESOURCE_DIMENSION_BUFFER, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST,
    D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_GENERIC_READ,
    D3D12_STENCIL_OP_KEEP, D3D12_TEXTURE_LAYOUT_ROW_MAJOR, DXGI_FORMAT_R8G8B8A8_UNORM,
    DXGI_FORMAT_UNKNOWN,
};
use atole_mh::mh_d3d12_raw::DxcSession;
use core::ffi::c_void;
use std::collections::HashMap;
use std::ptr;
use std::time::{Duration, Instant};

use crate::TEST_MESH_ENV_LOCK as GPU_TEST_LOCK;

const STATE_RENDER_TARGET: u32 = 0x4;
const RESOURCE_FLAG_ALLOW_RENDER_TARGET: u32 = 0x1;
const RESOURCE_DIMENSION_TEXTURE2D: u32 = 3;
const TEXTURE_LAYOUT_UNKNOWN: u32 = 0;
const COMPARISON_FUNC_ALWAYS: u32 = 8;
const RT_WIDTH: u32 = 8;
const RT_HEIGHT: u32 = 8;
const READBACK_ROW_PITCH: u32 = 256;
const READBACK_BYTES: u64 = READBACK_ROW_PITCH as u64 * RT_HEIGHT as u64;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct D3D12SubresourceFootprint {
    format: u32,
    width: u32,
    height: u32,
    depth: u32,
    row_pitch: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct D3D12PlacedSubresourceFootprint {
    offset: u64,
    footprint: D3D12SubresourceFootprint,
}

#[repr(C)]
#[derive(Clone, Copy)]
union TextureCopyLocationData {
    placed_footprint: D3D12PlacedSubresourceFootprint,
    subresource_index: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct D3D12TextureCopyLocation {
    resource: *mut c_void,
    typ: u32,
    data: TextureCopyLocationData,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct RtvDesc {
    format: u32,
    view_dimension: u32,
    data: [u32; 4],
}

fn minimal_host_shader(stage: HwStage) -> HostShader {
    HostShader {
        stage,
        dxil: vec![0x44, 0x58, 0x42, 0x43, 1, 2, 3, 4, 5],
        user_data: Vec::new(),
        samplers: Vec::new(),
        static_samplers: Vec::new(),
        root_cbvs: Vec::new(),
        root_srvs: Vec::new(),
        root_uavs: Vec::new(),
        root_indexed_views: Vec::new(),
        half_views: Vec::new(),
        half_accesses: 0,
        lds_meetings: [0, 0],
        constant_reads: Vec::new(),
        slot_views: Vec::new(),
        promoted_cbvs: Vec::new(),
        promoted_srvs: Vec::new(),
        promoted_table_srvs: Vec::new(),
        promoted_bundle: 0,
        promoted_samplers: Vec::new(),
        promoted_table_uavs: Vec::new(),
        raw_uav_shift_base: 0,
        packed_shifts: false,
    }
}

fn ensure_mesh_init() {
    static INIT: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    INIT.get_or_init(|| {
        let base = std::env::temp_dir().join(format!(
            "atole-mesh-gpu-tests-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let cache = base.join("mh_cache");
        let runtime = base.join("D3D12");
        let logs = base.join("logs");
        let _ = std::fs::create_dir_all(&cache);
        let _ = std::fs::create_dir_all(&runtime);
        let _ = std::fs::create_dir_all(&logs);
        std::env::set_var("MESH_HYBRID_CACHE_DIR", &cache);
        std::env::set_var("MESH_HYBRID_CAPTURE", "0");
        std::env::set_var("MESH_HYBRID_AUTO_FAST", "1");
        std::env::set_var("MESH_HYBRID_PACKED_ATTR", "off");
        atole_mh::init(runtime, base.clone(), logs);
    });
}

fn acquire_host() -> Option<&'static HostState> {
    ensure_mesh_init();
    host().ok()
}

fn compile(dxc: &DxcSession, target: &str, source: &str) -> Option<Vec<u8>> {
    dxc.compile_hlsl(source, target, "main").ok()
}

fn drain_debug(dev: *mut c_void) -> (usize, usize, Vec<String>) {
    let messages = crate::dxil_validation::info_queue_messages(dev);
    let mut errors = 0usize;
    let mut warnings = 0usize;
    let mut details = Vec::new();
    for line in &messages {
        if line.starts_with("stored_messages=") {
            if let Some(pos) = line.find("error_messages=") {
                errors = line[pos + "error_messages=".len()..]
                    .parse::<usize>()
                    .unwrap_or(errors);
            }
            continue;
        }
        if line.contains("severity=0") || line.contains("severity=1") {
            errors = errors.max(1);
            details.push(line.clone());
        } else if line.contains("severity=2") {
            warnings += 1;
            details.push(line.clone());
        }
    }
    (errors, warnings, details)
}

fn assert_debug_clean(dev: *mut c_void, context: &str) {
    let (errors, warnings, details) = drain_debug(dev);
    assert_eq!(
        (errors, warnings),
        (0, 0),
        "{context}: Debug Layer messages: {details:#?}"
    );
}

fn create_registered_rs(host: &HostState, dev: *mut c_void) -> Option<*mut c_void> {
    let serialize = host.real_d3d12.serialize_versioned_root_signature?;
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
    if hr < 0 || blob.is_null() {
        return None;
    }
    if !error_blob.is_null() {
        drop(unsafe { ComPtr::<ID3DBlob>::from_raw(error_blob) });
    }
    let blob_com = unsafe { ComPtr::<ID3DBlob>::from_raw(blob) }?;
    let (blob_ptr, blob_len) = blob_bytes(&blob_com);
    let mut rs = ptr::null_mut();
    let hr = unsafe {
        mh_bridge::handle_create_root_signature(
            dev,
            0,
            blob_ptr.cast::<c_void>(),
            blob_len,
            &IID_ID3D12_ROOT_SIGNATURE,
            &mut rs,
        )
    };
    if hr >= 0 && !rs.is_null() {
        Some(rs)
    } else {
        None
    }
}

fn append_mesh_stream_subobjects(
    buf: &mut atole_mh::AlignedStreamBuf,
    rs: *mut c_void,
    ms: &[u8],
    ps: &[u8],
) {
    buf.append_subobj(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_ROOT_SIGNATURE, rs);
    buf.append_subobj(
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_MS,
        D3D12ShaderBytecode {
            p_shader_bytecode: ms.as_ptr().cast::<c_void>(),
            bytecode_length: ms.len(),
        },
    );
    buf.append_subobj(
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PS,
        D3D12ShaderBytecode {
            p_shader_bytecode: ps.as_ptr().cast::<c_void>(),
            bytecode_length: ps.len(),
        },
    );
    append_graphics_state_subobjects(buf);
}

fn append_graphics_state_subobjects(buf: &mut atole_mh::AlignedStreamBuf) {
    let mut blend = D3D12BlendDesc::default();
    let rt = &mut blend.render_target[0];
    rt.blend_enable = 0;
    rt.logic_op_enable = 0;
    rt.src_blend = D3D12_BLEND_ONE;
    rt.dest_blend = D3D12_BLEND_ZERO;
    rt.blend_op = D3D12_BLEND_OP_ADD;
    rt.src_blend_alpha = D3D12_BLEND_ONE;
    rt.dest_blend_alpha = D3D12_BLEND_ZERO;
    rt.blend_op_alpha = D3D12_BLEND_OP_ADD;
    rt.logic_op = D3D12_LOGIC_OP_NOOP;
    rt.render_target_write_mask = D3D12_COLOR_WRITE_ENABLE_ALL;
    buf.append_subobj(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_BLEND, blend);
    buf.append_subobj(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_MASK, 0xFFFF_FFFFu32);
    let raster = D3D12RasterizerDesc {
        fill_mode: D3D12_FILL_MODE_SOLID,
        cull_mode: D3D12_CULL_MODE_NONE,
        front_counter_clockwise: 0,
        depth_bias: 0,
        depth_bias_clamp: 0.0,
        slope_scaled_depth_bias: 0.0,
        depth_clip_enable: 1,
        multisample_enable: 0,
        antialiased_line_enable: 0,
        forced_sample_count: 0,
        conservative_raster: 0,
    };
    buf.append_subobj(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RASTERIZER, raster);
    let mut ds = D3D12DepthStencilDesc {
        depth_enable: 0,
        depth_write_mask: D3D12_DEPTH_WRITE_MASK_ZERO,
        depth_func: COMPARISON_FUNC_ALWAYS,
        stencil_enable: 0,
        stencil_read_mask: 0xFF,
        stencil_write_mask: 0xFF,
        ..Default::default()
    };
    for face in [&mut ds.front_face, &mut ds.back_face] {
        face.stencil_fail_op = D3D12_STENCIL_OP_KEEP;
        face.stencil_depth_fail_op = D3D12_STENCIL_OP_KEEP;
        face.stencil_pass_op = D3D12_STENCIL_OP_KEEP;
        face.stencil_func = COMPARISON_FUNC_ALWAYS;
    }
    buf.append_subobj(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL, ds);
    let mut targets = D3D12RtFormatArray::default();
    targets.rt_formats[0] = DXGI_FORMAT_R8G8B8A8_UNORM;
    targets.num_render_targets = 1;
    buf.append_subobj(
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RENDER_TARGET_FORMATS,
        targets,
    );
    buf.append_subobj(
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL_FORMAT,
        DXGI_FORMAT_UNKNOWN,
    );
    buf.append_subobj(
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_DESC,
        DxgiSampleDesc { count: 1, quality: 0 },
    );
    buf.append_subobj(
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PRIMITIVE_TOPOLOGY,
        D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
    );
}

fn create_mesh_pso(
    host: &HostState,
    _dev: *mut c_void,
    rs: *mut c_void,
    ms: &[u8],
    ps: &[u8],
) -> Option<*mut c_void> {
    let mut buf = atole_mh::AlignedStreamBuf::new();
    append_mesh_stream_subobjects(&mut buf, rs, ms, ps);
    let desc = buf.as_mut_stream_desc();
    let mut pso = ptr::null_mut();
    let hr = unsafe {
        mh_bridge::handle_create_pipeline_state(
            host.device.as_ptr().cast::<c_void>(),
            &desc,
            &IID_ID3D12_PIPELINE_STATE,
            &mut pso,
        )
    };
    (hr >= 0 && !pso.is_null()).then_some(pso)
}

fn create_graphics_pso_raw(
    host: &HostState,
    dev: *mut c_void,
    rs: *mut c_void,
    vs: &[u8],
    ps: &[u8],
) -> Option<*mut c_void> {
    let mut buf = atole_mh::AlignedStreamBuf::new();
    buf.append_subobj(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_ROOT_SIGNATURE, rs);
    buf.append_subobj(
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_VS,
        D3D12ShaderBytecode {
            p_shader_bytecode: vs.as_ptr().cast::<c_void>(),
            bytecode_length: vs.len(),
        },
    );
    buf.append_subobj(
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PS,
        D3D12ShaderBytecode {
            p_shader_bytecode: ps.as_ptr().cast::<c_void>(),
            bytecode_length: ps.len(),
        },
    );
    append_graphics_state_subobjects(&mut buf);
    let desc = buf.as_mut_stream_desc();
    let create: unsafe extern "system" fn(
        *mut c_void,
        *const D3D12PipelineStateStreamDesc,
        *const GUID,
        *mut *mut c_void,
    ) -> HRESULT = unsafe { std::mem::transmute(host.original_vtable[47]) };
    let mut pso = ptr::null_mut();
    let hr = unsafe { create(dev, &desc, &IID_ID3D12_PIPELINE_STATE, &mut pso) };
    (hr >= 0 && !pso.is_null()).then_some(pso)
}

#[repr(C)]
struct ClearValue {
    format: u32,
    color: [f32; 4],
}

fn create_committed(
    host: &HostState,
    dev: *mut c_void,
    heap_type: u32,
    mut desc: D3D12ResourceDesc,
    initial_state: u32,
    clear: Option<&ClearValue>,
) -> Option<*mut c_void> {
    let create: unsafe extern "system" fn(
        *mut c_void,
        *const D3D12HeapProperties,
        u32,
        *const D3D12ResourceDesc,
        u32,
        *const c_void,
        *const GUID,
        *mut *mut c_void,
    ) -> HRESULT = unsafe { std::mem::transmute(host.original_vtable[27]) };
    let hp = D3D12HeapProperties {
        typ: heap_type,
        ..Default::default()
    };
    if heap_type == D3D12_HEAP_TYPE_DEFAULT {
        desc.layout = if desc.dimension == D3D12_RESOURCE_DIMENSION_BUFFER {
            D3D12_TEXTURE_LAYOUT_ROW_MAJOR
        } else {
            TEXTURE_LAYOUT_UNKNOWN
        };
    } else {
        desc.layout = D3D12_TEXTURE_LAYOUT_ROW_MAJOR;
    }
    let mut resource = ptr::null_mut();
    let hr = unsafe {
        create(
            dev,
            &hp,
            D3D12_HEAP_FLAG_NONE,
            &desc,
            initial_state,
            clear.map_or(ptr::null(), |c| (c as *const ClearValue).cast()),
            &IID_ID3D12_RESOURCE,
            &mut resource,
        )
    };
    (hr >= 0 && !resource.is_null()).then_some(resource)
}

fn create_buffer(
    host: &HostState,
    dev: *mut c_void,
    bytes: u64,
    heap_type: u32,
    initial_state: u32,
) -> Option<*mut c_void> {
    let desc = D3D12ResourceDesc {
        dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        alignment: 0,
        width: bytes,
        height: 1,
        depth_or_array_size: 1,
        mip_levels: 1,
        format: DXGI_FORMAT_UNKNOWN,
        sample_desc: DxgiSampleDesc { count: 1, quality: 0 },
        layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        flags: D3D12_RESOURCE_FLAG_NONE,
    };
    create_committed(host, dev, heap_type, desc, initial_state, None)
}

fn create_rt(host: &HostState, dev: *mut c_void) -> Option<*mut c_void> {
    let desc = D3D12ResourceDesc {
        dimension: RESOURCE_DIMENSION_TEXTURE2D,
        alignment: 0,
        width: RT_WIDTH as u64,
        height: RT_HEIGHT,
        depth_or_array_size: 1,
        mip_levels: 1,
        format: DXGI_FORMAT_R8G8B8A8_UNORM,
        sample_desc: DxgiSampleDesc { count: 1, quality: 0 },
        layout: TEXTURE_LAYOUT_UNKNOWN,
        flags: RESOURCE_FLAG_ALLOW_RENDER_TARGET,
    };
    let clear = ClearValue {
        format: DXGI_FORMAT_R8G8B8A8_UNORM,
        color: [0.0, 0.0, 0.0, 1.0],
    };
    create_committed(
        host,
        dev,
        D3D12_HEAP_TYPE_DEFAULT,
        desc,
        STATE_RENDER_TARGET,
        Some(&clear),
    )
}

fn create_descriptor_heap(
    host: &HostState,
    dev: *mut c_void,
    typ: u32,
    count: u32,
    flags: u32,
) -> Option<*mut c_void> {
    let create: unsafe extern "system" fn(
        *mut c_void,
        *const D3D12DescriptorHeapDesc,
        *const GUID,
        *mut *mut c_void,
    ) -> HRESULT =
        unsafe { std::mem::transmute(host.patched_vtable[SLOT_CREATE_DESCRIPTOR_HEAP]) };
    let desc = D3D12DescriptorHeapDesc {
        typ,
        num_descriptors: count,
        flags,
        node_mask: 0,
    };
    let mut heap = ptr::null_mut();
    let hr = unsafe { create(dev, &desc, &IID_ID3D12_DESCRIPTOR_HEAP, &mut heap) };
    (hr >= 0 && !heap.is_null()).then_some(heap)
}

fn heap_cpu_start(heap: *mut c_void) -> u64 {
    let vtbl = unsafe { *(heap as *const *const usize) };
    let f: unsafe extern "system" fn(*mut c_void) -> u64 =
        unsafe { std::mem::transmute(*vtbl.add(9)) };
    unsafe { f(heap) }
}

fn create_rtv(host: &HostState, dev: *mut c_void, resource: *mut c_void, handle: u64) {
    let create: unsafe extern "system" fn(
        *mut c_void,
        *mut c_void,
        *const RtvDesc,
        D3D12CpuDescriptorHandle,
    ) = unsafe { std::mem::transmute(host.original_vtable[SLOT_CREATE_RENDER_TARGET_VIEW]) };
    let desc = RtvDesc {
        format: DXGI_FORMAT_R8G8B8A8_UNORM,
        view_dimension: 4,
        data: [0; 4],
    };
    unsafe {
        create(
            dev,
            resource,
            &desc,
            D3D12CpuDescriptorHandle {
                ptr: handle as usize,
            },
        );
    }
}

fn create_allocator(host: &HostState, dev: *mut c_void) -> Option<*mut c_void> {
    let create: unsafe extern "system" fn(
        *mut c_void,
        u32,
        *const GUID,
        *mut *mut c_void,
    ) -> HRESULT = unsafe { std::mem::transmute(host.original_vtable[9]) };
    let mut alloc = ptr::null_mut();
    let hr = unsafe { create(dev, 0, &IID_ID3D12_COMMAND_ALLOCATOR, &mut alloc) };
    (hr >= 0 && !alloc.is_null()).then_some(alloc)
}

fn create_console_list(
    host: &HostState,
    dev: *mut c_void,
    allocator: *mut c_void,
) -> Option<*mut c_void> {
    let create: unsafe extern "system" fn(
        *mut c_void,
        *const ConsoleListDesc,
        *mut c_void,
        *mut c_void,
        *const GUID,
        *mut *mut c_void,
    ) -> HRESULT =
        unsafe { std::mem::transmute(host.patched_vtable[SLOT_CREATE_COMMAND_LIST_X]) };
    let desc = ConsoleListDesc {
        kind: 0,
        flags: 0,
        nodes: 0,
        barrier_batch: 0,
    };
    let mut list = ptr::null_mut();
    let hr = unsafe {
        create(
            dev,
            &desc,
            allocator,
            ptr::null_mut(),
            &crate::console_list::CONSOLE_IID_GRAPHICS_COMMAND_LIST6,
            &mut list,
        )
    };
    (hr >= 0 && !list.is_null()).then_some(list)
}

#[repr(C)]
struct QueueDescX {
    kind: u32,
    flags: u32,
    engine_or_pipe: u32,
    queue: u32,
}

/// One shared console queue for all synthetic GPU tests. `mh-emu` binds its
/// internal submission fence to the first queue it sees and permanently
/// disables emulation (`multi_queue_disabled`) if a different queue is later
/// submitted, so each test process must reuse the same queue object.
fn shared_console_queue(host: &HostState, dev: *mut c_void) -> *mut c_void {
    static QUEUE: Mutex<Option<usize>> = Mutex::new(None);
    let mut guard = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(q) = *guard {
        return q as *mut c_void;
    }
    let q = create_console_queue(host, dev).expect("shared console queue");
    *guard = Some(q as usize);
    q
}

fn create_console_queue(host: &HostState, dev: *mut c_void) -> Option<*mut c_void> {
    let create: unsafe extern "system" fn(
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
    let hr = unsafe { create(dev, &qd, &IID_ID3D12_COMMAND_QUEUE, &mut queue) };
    (hr >= 0 && !queue.is_null()).then_some(queue)
}

fn create_fence(host: &HostState, dev: *mut c_void) -> Option<*mut c_void> {
    let create: unsafe extern "system" fn(
        *mut c_void,
        u64,
        u32,
        *const GUID,
        *mut *mut c_void,
    ) -> HRESULT = unsafe { std::mem::transmute(host.original_vtable[SLOT_CREATE_FENCE]) };
    let mut fence = ptr::null_mut();
    let hr = unsafe { create(dev, 0, 0, &IID_ID3D12_FENCE, &mut fence) };
    (hr >= 0 && !fence.is_null()).then_some(fence)
}

const fn console_slot(base: usize) -> usize {
    if base >= 59 {
        base + 2
    } else {
        base
    }
}

const fn queue_slot(base: usize) -> usize {
    if base >= 14 {
        base + 2
    } else {
        base
    }
}

unsafe fn vtable_entry(ptr: *mut c_void, slot: usize) -> usize {
    let vtbl = unsafe { *(ptr as *const *const usize) };
    assert!(!vtbl.is_null(), "null vtable");
    unsafe { *vtbl.add(slot) }
}

unsafe fn list_close(list: *mut c_void) -> HRESULT {
    let f: unsafe extern "system" fn(*mut c_void) -> HRESULT =
        unsafe { std::mem::transmute(vtable_entry(list, 9)) };
    unsafe { f(list) }
}

unsafe fn list_set_pso(list: *mut c_void, pso: *mut c_void) {
    let f: unsafe extern "system" fn(*mut c_void, *mut c_void) =
        unsafe { std::mem::transmute(vtable_entry(list, 25)) };
    unsafe { f(list, pso) };
}

unsafe fn list_set_rs(list: *mut c_void, rs: *mut c_void) {
    let f: unsafe extern "system" fn(*mut c_void, *mut c_void) =
        unsafe { std::mem::transmute(vtable_entry(list, 34)) };
    unsafe { f(list, rs) };
}

unsafe fn list_set_gfx_consts(list: *mut c_void, slot: u32, values: &[u32], offset: u32) {
    let f: unsafe extern "system" fn(*mut c_void, u32, u32, *const c_void, u32) =
        unsafe { std::mem::transmute(vtable_entry(list, 40)) };
    unsafe { f(list, slot, values.len() as u32, values.as_ptr().cast(), offset) };
}

unsafe fn list_set_gfx_root_srv(list: *mut c_void, slot: u32, address: u64) {
    let f: unsafe extern "system" fn(*mut c_void, u32, u64) =
        unsafe { std::mem::transmute(vtable_entry(list, 44)) };
    unsafe { f(list, slot, address) };
}

unsafe fn list_set_topology(list: *mut c_void, topology: u32) {
    let f: unsafe extern "system" fn(*mut c_void, u32) =
        unsafe { std::mem::transmute(vtable_entry(list, 20)) };
    unsafe { f(list, topology) };
}

unsafe fn list_set_viewport(list: *mut c_void, x: f32, y: f32, w: f32, h: f32) {
    let vp: [f32; 6] = [x, y, w, h, 0.0, 1.0];
    let f: unsafe extern "system" fn(*mut c_void, u32, *const c_void) =
        unsafe { std::mem::transmute(vtable_entry(list, 21)) };
    unsafe { f(list, 1, vp.as_ptr().cast()) };
}

unsafe fn list_set_scissor(list: *mut c_void, left: i32, top: i32, right: i32, bottom: i32) {
    let rect: [i32; 4] = [left, top, right, bottom];
    let f: unsafe extern "system" fn(*mut c_void, u32, *const c_void) =
        unsafe { std::mem::transmute(vtable_entry(list, 22)) };
    unsafe { f(list, 1, rect.as_ptr().cast()) };
}

unsafe fn list_set_rtv(list: *mut c_void, rtv: u64) {
    let handles: [u64; 1] = [rtv];
    let f: unsafe extern "system" fn(*mut c_void, u32, *const u64, i32, *const u64) =
        unsafe { std::mem::transmute(vtable_entry(list, 50)) };
    unsafe { f(list, 1, handles.as_ptr(), 0, ptr::null()) };
}

unsafe fn list_clear_rtv(list: *mut c_void, rtv: u64) {
    let color: [f32; 4] = [0.0, 0.0, 0.0, 1.0];
    let f: unsafe extern "system" fn(*mut c_void, u64, *const f32, u32, *const c_void) =
        unsafe { std::mem::transmute(vtable_entry(list, 52)) };
    unsafe { f(list, rtv, color.as_ptr(), 0, ptr::null()) };
}

unsafe fn list_set_descriptor_heaps(list: *mut c_void, heaps: &[*mut c_void]) {
    let f: unsafe extern "system" fn(*mut c_void, u32, *const *mut c_void) =
        unsafe { std::mem::transmute(vtable_entry(list, 32)) };
    unsafe { f(list, heaps.len() as u32, heaps.as_ptr()) };
}

unsafe fn list_set_index_buffer(list: *mut c_void, view: &D3D12IndexBufferView) {
    let f: unsafe extern "system" fn(*mut c_void, *const D3D12IndexBufferView) =
        unsafe { std::mem::transmute(vtable_entry(list, 47)) };
    unsafe { f(list, view) };
}

unsafe fn list_draw_indexed(list: *mut c_void, index_count: u32, instances: u32) {
    let f: unsafe extern "system" fn(*mut c_void, u32, u32, u32, i32, u32) =
        unsafe { std::mem::transmute(vtable_entry(list, 13)) };
    unsafe { f(list, index_count, instances, 0, 0, 0) };
}

unsafe fn list_dispatch_mesh(list: *mut c_void, x: u32, y: u32, z: u32) {
    let f: unsafe extern "system" fn(*mut c_void, u32, u32, u32) =
        unsafe { std::mem::transmute(vtable_entry(list, console_slot(127))) };
    unsafe { f(list, x, y, z) };
}

unsafe fn list_execute_indirect(
    list: *mut c_void,
    sig: *mut c_void,
    max_count: u32,
    args: *mut c_void,
    args_off: u64,
) {
    let f: unsafe extern "system" fn(
        *mut c_void,
        *mut c_void,
        u32,
        *mut c_void,
        u64,
        *mut c_void,
        u64,
    ) = unsafe { std::mem::transmute(vtable_entry(list, console_slot(59))) };
    unsafe { f(list, sig, max_count, args, args_off, ptr::null_mut(), 0) };
}

unsafe fn list_barrier_transition(
    list: *mut c_void,
    resource: *mut c_void,
    before: u32,
    after: u32,
) {
    let barrier = D3D12ResourceBarrier {
        typ: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
        flags: 0,
        data: mh_d3d12_raw::types::D3D12ResourceBarrierUnion {
            transition: mh_d3d12_raw::types::D3D12ResourceTransitionBarrier {
                p_resource: resource,
                subresource: 0,
                state_before: before,
                state_after: after,
            },
        },
    };
    let f: unsafe extern "system" fn(*mut c_void, u32, *const D3D12ResourceBarrier) -> u32 =
        unsafe { std::mem::transmute(vtable_entry(list, 26)) };
    unsafe { f(list, 1, &barrier) };
}

unsafe fn list_copy_rt_to_readback(
    pc_list: *mut c_void,
    rt: *mut c_void,
    readback: *mut c_void,
) {
    let src = D3D12TextureCopyLocation {
        resource: rt,
        typ: 0,
        data: TextureCopyLocationData { subresource_index: 0 },
    };
    let dst = D3D12TextureCopyLocation {
        resource: readback,
        typ: 1,
        data: TextureCopyLocationData {
            placed_footprint: D3D12PlacedSubresourceFootprint {
                offset: 0,
                footprint: D3D12SubresourceFootprint {
                    format: DXGI_FORMAT_R8G8B8A8_UNORM,
                    width: RT_WIDTH,
                    height: RT_HEIGHT,
                    depth: 1,
                    row_pitch: READBACK_ROW_PITCH,
                },
            },
        },
    };
    let f: unsafe extern "system" fn(
        *mut c_void,
        *const c_void,
        u32,
        u32,
        u32,
        *const c_void,
        *const c_void,
    ) = unsafe { std::mem::transmute(vtable_entry(pc_list, 16)) };
    unsafe {
        f(
            pc_list,
            (&dst as *const D3D12TextureCopyLocation).cast(),
            0,
            0,
            0,
            (&src as *const D3D12TextureCopyLocation).cast(),
            ptr::null(),
        )
    };
}

unsafe fn queue_execute_lists(queue: *mut c_void, lists: &[*mut c_void]) {
    let f: unsafe extern "system" fn(*mut c_void, u32, *const *mut c_void) =
        unsafe { std::mem::transmute(vtable_entry(queue, 10)) };
    unsafe { f(queue, lists.len() as u32, lists.as_ptr()) };
}

unsafe fn queue_signal(queue: *mut c_void, fence: *mut c_void, value: u64) -> HRESULT {
    let f: unsafe extern "system" fn(*mut c_void, *mut c_void, u64) -> HRESULT =
        unsafe { std::mem::transmute(vtable_entry(queue, queue_slot(14))) };
    unsafe { f(queue, fence, value) }
}

unsafe fn wait_fence(fence: *mut c_void, value: u64, timeout: Duration) -> bool {
    let f: unsafe extern "system" fn(*mut c_void) -> u64 =
        unsafe { std::mem::transmute(vtable_entry(fence, 8)) };
    let deadline = Instant::now() + timeout;
    loop {
        if unsafe { f(fence) } >= value {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

unsafe fn readback_pixel(readback: *mut c_void, x: u32, y: u32) -> [u8; 4] {
    let map: unsafe extern "system" fn(
        *mut c_void,
        u32,
        *const D3D12Range,
        *mut *mut c_void,
    ) -> HRESULT = unsafe { std::mem::transmute(vtable_entry(readback, 8)) };
    let unmap: unsafe extern "system" fn(*mut c_void, u32, *const D3D12Range) =
        unsafe { std::mem::transmute(vtable_entry(readback, 9)) };
    let mut data: *mut c_void = ptr::null_mut();
    let range = D3D12Range {
        begin: 0,
        end: READBACK_BYTES as usize,
    };
    let hr = unsafe { map(readback, 0, &range, &mut data) };
    assert!(hr >= 0 && !data.is_null(), "readback Map hr=0x{:08x}", hr as u32);
    let offset = y as usize * READBACK_ROW_PITCH as usize + x as usize * 4;
    let px = unsafe { std::ptr::read_unaligned((data as *const u8).add(offset) as *const [u8; 4]) };
    // Readback heaps must Unmap with an empty written range.
    let empty = D3D12Range { begin: 0, end: 0 };
    unsafe { unmap(readback, 0, &empty) };
    px
}

unsafe fn device_removed_reason(host: &HostState, dev: *mut c_void) -> i32 {
    let get_reason: unsafe extern "system" fn(*mut c_void) -> i32 =
        unsafe { std::mem::transmute(host.original_vtable[37]) };
    unsafe { get_reason(dev) }
}

unsafe fn create_command_signature(
    host: &HostState,
    dev: *mut c_void,
) -> Option<*mut c_void> {
    let arg = D3D12IndirectArgumentDesc {
        typ: D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH_MESH,
        data: unsafe { std::mem::zeroed() },
    };
    let desc = D3D12CommandSignatureDesc {
        byte_stride: 16,
        num_argument_descs: 1,
        p_argument_descs: &arg,
        node_mask: 0,
    };
    let create: unsafe extern "system" fn(
        *mut c_void,
        *const D3D12CommandSignatureDesc,
        *mut c_void,
        *const GUID,
        *mut *mut c_void,
    ) -> HRESULT =
        unsafe { std::mem::transmute(host.patched_vtable[SLOT_CREATE_COMMAND_SIGNATURE]) };
    let mut sig = ptr::null_mut();
    // A command signature without root-argument changes must pass a null root
    // signature (D3D12 debug layer id 0x2e7 otherwise rejects it).
    let hr = unsafe { create(dev, &desc, ptr::null_mut(), &IID_ID3D12_COMMAND_SIGNATURE, &mut sig) };
    if hr < 0 {
        let (e, w, details) = drain_debug(dev);
        eprintln!(
            "command signature create failed hr=0x{:08x} debug={e}/{w} {details:#?}",
            hr as u32
        );
    }
    (hr >= 0 && !sig.is_null()).then_some(sig)
}

fn force_ps_input_reg(
    ll: &str,
    name: &str,
    sem_idx: i64,
    start_row: i64,
    start_col: i64,
) -> String {
    let mut sem_vals: HashMap<i64, i64> = HashMap::new();
    for ln in ll.lines() {
        let Some((id, body)) = ln.strip_prefix('!').and_then(|r| r.split_once(" = ")) else {
            continue;
        };
        let Ok(id) = id.trim().parse::<i64>() else {
            continue;
        };
        let Some(inner) = body
            .trim()
            .strip_prefix("!{")
            .and_then(|x| x.strip_suffix('}'))
        else {
            continue;
        };
        let items: Vec<&str> = inner.split(',').map(|x| x.trim()).collect();
        if items.len() == 1 {
            if let Some(v) = items[0].strip_prefix("i32 ") {
                if let Ok(v) = v.trim().parse::<i64>() {
                    sem_vals.insert(id, v);
                }
            }
        }
    }
    let mut replaced = 0usize;
    let mut out_lines = Vec::new();
    for ln in ll.split('\n') {
        let (content, has_cr) = match ln.strip_suffix('\r') {
            Some(c) => (c, true),
            None => (ln, false),
        };
        let mut new_line = content.to_string();
        if let Some(after) = content.strip_prefix('!') {
            if let Some((idpart, body)) = after.split_once(" = ") {
                if let Some(inner) = body
                    .trim()
                    .strip_prefix("!{")
                    .and_then(|x| x.strip_suffix('}'))
                {
                    let mut items: Vec<String> =
                        inner.split(',').map(|x| x.trim().to_string()).collect();
                    if items.len() >= 10 && items[1] == format!("!\"{name}\"") {
                        let sem_match = items[4]
                            .strip_prefix('!')
                            .and_then(|r| r.parse::<i64>().ok())
                            .and_then(|r| sem_vals.get(&r).copied())
                            == Some(sem_idx);
                        if sem_match {
                            items[8] = format!("i32 {start_row}");
                            items[9] = format!("i8 {start_col}");
                            new_line = format!("!{} = !{{{}}}", idpart, items.join(", "));
                            replaced += 1;
                        }
                    }
                }
            }
        }
        if has_cr {
            new_line.push('\r');
        }
        out_lines.push(new_line);
    }
    assert_eq!(replaced, 1, "expected one PS signature element {name}{sem_idx}");
    out_lines.join("\n")
}

const MS_LINKAGE_WAVE: &str = r#"
struct VSOut {
    float4 pos : SV_Position;
    float4 c0 : COLOR0;
    float4 c1 : COLOR1;
    float4 t0 : TEXCOORD0;
    float3 t1 : TEXCOORD1;
    float4 t4 : TEXCOORD4;
    float3 t3 : TEXCOORD3;
    float  t9 : TEXCOORD9;
    float2 t7 : TEXCOORD7;
    float4 t10 : TEXCOORD10;
};
[numthreads(128, 1, 1)]
[outputtopology("triangle")]
void main(uint gtid : SV_GroupThreadID, uint gid : SV_GroupID,
          out vertices VSOut verts[64], out indices uint3 tris[128])
{
    uint lane = WaveReadLaneFirst(gtid);
    SetMeshOutputCounts(4, 2);
    if (gtid < 4u) {
        uint i = gtid & 3u;
        float x = ((i & 1u) == 0u) ? -1.0 : 1.0;
        float y = ((i & 2u) == 0u) ?  1.0 : -1.0;
        VSOut v;
        v.pos = float4(x, y, 0.5, 1.0);
        v.c0 = float4(11.0 / 255.0, 0.0, 0.0, 0.0);
        v.c1 = float4(22.0 / 255.0, 0.0, 0.0, 0.0);
        v.t0 = float4(33.0 / 255.0, 0.0, 0.0, 0.0);
        v.t1 = float3(44.0 / 255.0, 0.0, 0.0);
        v.t4 = float4(55.0 / 255.0, 0.0, 0.0, 0.0);
        v.t3 = float3(66.0 / 255.0, 0.0, 0.0);
        v.t9 = (77.0 + float(lane)) / 255.0;
        v.t7 = float2(88.0 / 255.0, 99.0 / 255.0);
        v.t10 = float4(111.0 / 255.0, 0.0, 0.0, 0.0);
        verts[gtid] = v;
    }
    if (gtid < 2u) {
        tris[gtid] = ((gtid & 1u) == 0u) ? uint3(0, 1, 2) : uint3(2, 1, 3);
    }
}
"#;

const PS_LINKAGE: &str = r#"
struct PSIn {
    float4 pos : SV_Position;
    float4 c0 : COLOR0;
    float4 c1 : COLOR1;
    float4 t0 : TEXCOORD0;
    float3 t1 : TEXCOORD1;
    float4 t4 : TEXCOORD4;
    float3 t3 : TEXCOORD3;
    float  t9 : TEXCOORD9;
    float2 t7 : TEXCOORD7;
    float4 t10 : TEXCOORD10;
};
float4 main(PSIn i) : SV_Target {
    return float4(i.t4.x, i.t9, i.t7.y, 1.0);
}
"#;

const MS_WAVE_QUAD: &str = r#"
struct VSOut { float4 pos : SV_Position; };
[numthreads(4, 1, 1)]
[outputtopology("triangle")]
void main(uint gtid : SV_GroupThreadID, out vertices VSOut verts[4], out indices uint3 tris[2])
{
    uint lane = WaveReadLaneFirst(gtid);
    SetMeshOutputCounts(4, 2);
    if (gtid < 4u) {
        float x = ((gtid & 1u) == 0u) ? -1.0 : 1.0;
        float y = ((gtid & 2u) == 0u) ?  1.0 : -1.0;
        VSOut v;
        v.pos = float4(x, y, 0.5 + float(lane) * 0.0001, 1.0);
        verts[gtid] = v;
    }
    if (gtid < 2u) {
        tris[gtid] = ((gtid & 1u) == 0u) ? uint3(0, 1, 2) : uint3(2, 1, 3);
    }
}
"#;

const MS_FAST_QUAD: &str = r#"
struct VSOut { float4 pos : SV_Position; };
[numthreads(4, 1, 1)]
[outputtopology("triangle")]
void main(uint gtid : SV_GroupThreadID, out vertices VSOut verts[4], out indices uint3 tris[2])
{
    SetMeshOutputCounts(4, 2);
    if (gtid < 4u) {
        float x = ((gtid & 1u) == 0u) ? -1.0 : 1.0;
        float y = ((gtid & 2u) == 0u) ?  1.0 : -1.0;
        VSOut v;
        v.pos = float4(x, y, 0.5, 1.0);
        verts[gtid] = v;
    }
    if (gtid < 2u) {
        tris[gtid] = ((gtid & 1u) == 0u) ? uint3(0, 1, 2) : uint3(2, 1, 3);
    }
}
"#;

const PS_FIXED_55_77_99: &str = r#"
float4 main() : SV_Target { return float4(55.0 / 255.0, 77.0 / 255.0, 99.0 / 255.0, 1.0); }
"#;
const PS_FIXED_77_88_99: &str = r#"
float4 main() : SV_Target { return float4(77.0 / 255.0, 88.0 / 255.0, 99.0 / 255.0, 1.0); }
"#;
const PS_FIXED_11_22_33: &str = r#"
float4 main() : SV_Target { return float4(11.0 / 255.0, 22.0 / 255.0, 33.0 / 255.0, 1.0); }
"#;
const PS_FIXED_44_55_66: &str = r#"
float4 main() : SV_Target { return float4(44.0 / 255.0, 55.0 / 255.0, 66.0 / 255.0, 1.0); }
"#;

const VS_INDEXED_TRI: &str = r#"
struct VSOut { float4 pos : SV_Position; };
VSOut main(uint vid : SV_VertexID)
{
    float x = (vid == 1u) ? 3.0 : -1.0;
    float y = (vid == 2u) ? 3.0 : -1.0;
    VSOut o;
    o.pos = float4(x, y, 0.5, 1.0);
    return o;
}
"#;

fn release(obj: *mut c_void) {
    if obj.is_null() {
        return;
    }
    let vtbl = unsafe { *(obj as *const *const usize) };
    let f: unsafe extern "system" fn(*mut c_void) -> u32 =
        unsafe { std::mem::transmute(*vtbl.add(2)) };
    let _ = unsafe { f(obj) };
}

fn reset_overrides() {
    atole_mh::set_topo_cache_enabled_override(None);
    atole_mh::set_barrier_fusion_override(None);
    atole_mh::set_max_inflight_override(None);
    atole_mh::set_scratch_pool_mb_override(None);
}

unsafe fn write_upload(resource: *mut c_void, bytes: &[u8]) {
    let map: unsafe extern "system" fn(
        *mut c_void,
        u32,
        *const D3D12Range,
        *mut *mut c_void,
    ) -> HRESULT = unsafe { std::mem::transmute(vtable_entry(resource, 8)) };
    let unmap: unsafe extern "system" fn(*mut c_void, u32, *const D3D12Range) =
        unsafe { std::mem::transmute(vtable_entry(resource, 9)) };
    let mut data: *mut c_void = ptr::null_mut();
    let hr = unsafe { map(resource, 0, ptr::null(), &mut data) };
    assert!(hr >= 0 && !data.is_null(), "upload Map hr=0x{:08x}", hr as u32);
    unsafe {
        ptr::copy_nonoverlapping(bytes.as_ptr(), data as *mut u8, bytes.len());
        unmap(resource, 0, ptr::null());
    }
}

#[test]
fn gpu_fallback_pso_linkage_and_pixels_v01016() {
    let _guard = GPU_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _layout_guard = crate::console_list::TEST_NEWER_LAYOUT_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    crate::console_list::set_newer_layout(true);
    let Some(host) = acquire_host() else {
        eprintln!("mesh GPU test skipped: no D3D12 host device");
        return;
    };
    let Ok(dxc) = DxcSession::discover() else {
        eprintln!("mesh GPU test skipped: DXC unavailable");
        return;
    };
    let dev = host.device.as_ptr().cast::<c_void>();
    let _ = drain_debug(dev);
    atole_mh::set_topo_cache_enabled_override(Some(false));
    atole_mh::set_barrier_fusion_override(Some(false));
    atole_mh::set_scratch_pool_mb_override(Some(96));
    atole_mh::debug_reset_scratch_stats();
    atole_mh::debug_reset_inflight_stats();
    atole_mh::variant::clear();

    let ms = compile(&dxc, "ms_6_5", MS_LINKAGE_WAVE).expect("compile wave MS");
    let ms_ll = atole_mh::mh_dxil::ir::disassemble_dxbc_to_ll(&ms).expect("disassemble MS");
    match atole_mh::mh_dxil::vs_mode_blocker(&ms_ll) {
        Ok(Some(reason)) => assert!(
            reason.contains("wave") || reason.contains("barrier"),
            "unexpected blocker: {reason}"
        ),
        other => panic!("expected vs_mode_blocker, got {other:?}"),
    }
    let ps_raw = compile(&dxc, "ps_6_5", PS_LINKAGE).expect("compile PS");
    let ps_ll =
        atole_mh::mh_dxil::ir::disassemble_dxbc_to_ll(&ps_raw).expect("disassemble PS");
    let ps_ll = force_ps_input_reg(&ps_ll, "TEXCOORD", 9, 6, 3);
    let ps = dxc
        .assemble_and_validate(&ps_ll)
        .expect("assemble rewritten PS");
    let ps_check =
        atole_mh::mh_dxil::ir::disassemble_dxbc_to_ll(&ps).expect("disassemble rewritten PS");
    let inputs =
        atole_mh::mh_dxil::ir::parse_ps_inputs(&ps_check).expect("parse rewritten PS inputs");
    let t9 = inputs
        .iter()
        .find(|e| e.name.eq_ignore_ascii_case("TEXCOORD") && e.sem_idx == [9])
        .expect("TEXCOORD9 input");
    assert_eq!((t9.start_row, t9.start_col), (6, 3));

    let rs = create_registered_rs(host, dev).expect("registered root signature");
    assert!(atole_mh::root_sig::get_rs_info(rs as usize).is_some());

    // Host-planned root signatures (used by the console Mesh stream path) must
    // also register with atole-mh, including the space 999 aux variants.
    let planned_shader = minimal_host_shader(HwStage::Ps);
    let planned_rs = create_root_signature_for_stages(
        host,
        &[(&planned_shader, D3D12_SHADER_VISIBILITY_PIXEL)],
        false,
    )
    .expect("host-planned root signature");
    assert!(
        atole_mh::root_sig::get_rs_info(planned_rs.as_ptr() as usize).is_some(),
        "host-planned root signature must register with atole-mh"
    );
    drop(planned_rs);

    let stats_before = mh_bridge::stats();
    let (e0, w0, _) = drain_debug(dev);
    let pso = create_mesh_pso(host, dev, rs, &ms, &ps).expect("mesh PSO creation");
    let (e1, w1, details) = drain_debug(dev);
    assert_eq!(
        (e1.saturating_sub(e0), w1.saturating_sub(w0)),
        (0, 0),
        "PSO creation Debug Layer messages: {details:#?}"
    );
    assert_eq!(
        atole_mh::variant::is_fast_eligible(pso as usize),
        Some(false),
        "wave-blocked MS must be classified FALLBACK"
    );
    assert_eq!(atole_mh::debug_scratch_clamped(), 0);

    let rt = create_rt(host, dev).expect("render target");
    let readback = create_buffer(
        host,
        dev,
        READBACK_BYTES,
        D3D12_HEAP_TYPE_READBACK,
        D3D12_RESOURCE_STATE_COPY_DEST,
    )
    .expect("readback buffer");
    let rtv_heap = create_descriptor_heap(host, dev, D3D12_DESCRIPTOR_HEAP_TYPE_RTV, 1, D3D12_DESCRIPTOR_HEAP_FLAG_NONE)
        .expect("rtv heap");
    let rtv = heap_cpu_start(rtv_heap);
    create_rtv(host, dev, rt, rtv);
    let srv_heap = create_descriptor_heap(
        host,
        dev,
        D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
        1,
        D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
    )
    .expect("shader visible heap");
    let allocator = create_allocator(host, dev).expect("allocator");
    let list = create_console_list(host, dev, allocator).expect("console list");
    let queue = shared_console_queue(host, dev);
    let fence = create_fence(host, dev).expect("fence");
    let pc_list = unsafe { crate::console_list::resolve_pc_list(list) };

    unsafe {
        list_set_rs(list, rs);
        list_set_pso(list, pso);
        list_set_topology(list, 4);
        list_set_descriptor_heaps(list, &[srv_heap]);
        list_set_rtv(list, rtv);
        list_set_viewport(list, 0.0, 0.0, RT_WIDTH as f32, RT_HEIGHT as f32);
        list_set_scissor(list, 0, 0, RT_WIDTH as i32, RT_HEIGHT as i32);
        list_clear_rtv(list, rtv);
        list_set_gfx_consts(list, 0, &[0, 0, 0, 0], 0);
        list_dispatch_mesh(list, 1, 1, 1);
        list_barrier_transition(pc_list, rt, STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_COPY_SOURCE);
        list_copy_rt_to_readback(pc_list, rt, readback);
    }
    let hr = unsafe { list_close(list) };
    assert_eq!(hr, 0, "Close hr=0x{:08x}", hr as u32);
    unsafe {
        queue_execute_lists(queue, &[list]);
        let hr = queue_signal(queue, fence, 1);
        assert!(hr >= 0, "Signal hr=0x{:08x}", hr as u32);
        assert!(wait_fence(fence, 1, Duration::from_secs(10)), "fence timeout");
    }
    assert_eq!(unsafe { device_removed_reason(host, dev) }, 0);
    for y in 0..RT_HEIGHT {
        for x in 0..RT_WIDTH {
            let px = unsafe { readback_pixel(readback, x, y) };
            assert_eq!(px, [55, 77, 99, 255], "pixel ({x},{y})");
        }
    }
    let stats = mh_bridge::stats();
    assert_eq!(
        stats.driver_pso_failure, stats_before.driver_pso_failure,
        "no driver PSO failure expected"
    );
    assert_eq!(stats.scratch_alloc_failed, stats_before.scratch_alloc_failed);
    assert!(stats.dispatch_mesh_total > stats_before.dispatch_mesh_total);
    assert!(stats.fallback_count > stats_before.fallback_count);
    assert_eq!(stats.codegen_rev, "v11_cg14");
    assert_debug_clean(dev, "fallback linkage test");

    unsafe {
        crate::mh_bridge::on_cl_destroyed(pc_list);
    }
    release(list);
    release(allocator);
    release(fence);
    release(srv_heap);
    release(rtv_heap);
    release(readback);
    release(rt);
    release(pso);
    release(rs);
    reset_overrides();
}

#[test]
fn internal_descriptor_heaps_use_runtime_increment() {
    let _guard = GPU_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let Some(host) = acquire_host() else {
        eprintln!("mesh GPU test skipped: no D3D12 host device");
        return;
    };
    let dev = host.device.as_ptr().cast::<c_void>();
    let expected_view = descriptor_increment(host, dev, 0);
    let expected_sampler = descriptor_increment(host, dev, 1);
    assert!(expected_view >= 32, "view stride {expected_view}");
    assert!(expected_sampler >= 16, "sampler stride {expected_sampler}");
    let _ = drain_debug(dev);
    let (view_stride, sampler_stride, view_gpu, table_gpu) =
        with_internal(host, |resources| {
            let handles = handles_of(resources);
            (
                resources.view_stride,
                resources.sampler_stride,
                resources.view_gpu,
                handles.table_gpu,
            )
        })
        .expect("internal descriptor resources");
    assert_eq!(view_stride, expected_view);
    assert_eq!(sampler_stride, expected_sampler);
    assert_eq!(
        table_gpu,
        view_gpu + u64::from(TABLE_LIST_SLOT) * view_stride,
        "internal table-list slot must be addressed with the runtime descriptor increment"
    );
    assert_eq!(unsafe { device_removed_reason(host, dev) }, 0);
    assert_debug_clean(dev, "internal descriptor heaps runtime increment");
}

#[test]
fn gpu_scratch_cross_cl_reuse_96mib_v01016() {
    let _guard = GPU_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _layout_guard = crate::console_list::TEST_NEWER_LAYOUT_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    crate::console_list::set_newer_layout(true);
    let Some(host) = acquire_host() else {
        eprintln!("mesh GPU test skipped: no D3D12 host device");
        return;
    };
    let Ok(dxc) = DxcSession::discover() else {
        eprintln!("mesh GPU test skipped: DXC unavailable");
        return;
    };
    let dev = host.device.as_ptr().cast::<c_void>();
    let _ = drain_debug(dev);
    atole_mh::set_topo_cache_enabled_override(Some(false));
    atole_mh::set_barrier_fusion_override(Some(true));
    atole_mh::set_scratch_pool_mb_override(Some(96));
    atole_mh::debug_reset_scratch_stats();
    atole_mh::debug_reset_inflight_stats();
    atole_mh::variant::clear();

    let ms = compile(&dxc, "ms_6_5", MS_WAVE_QUAD).expect("compile wave MS");
    let ps = compile(&dxc, "ps_6_0", PS_FIXED_55_77_99).expect("compile PS");
    let rs = create_registered_rs(host, dev).expect("registered root signature");
    let pso = create_mesh_pso(host, dev, rs, &ms, &ps).expect("mesh PSO");
    assert_eq!(atole_mh::variant::is_fast_eligible(pso as usize), Some(false));
    let sig = unsafe { create_command_signature(host, dev) }.expect("mesh command signature");
    let args_buf = create_buffer(
        host,
        dev,
        256,
        D3D12_HEAP_TYPE_UPLOAD,
        D3D12_RESOURCE_STATE_GENERIC_READ,
    )
    .expect("indirect args buffer");
    let mut records = [0u8; 10 * 16];
    for rec in 0..10usize {
        let off = rec * 16;
        records[off..off + 4].copy_from_slice(&1u32.to_le_bytes());
        records[off + 4..off + 8].copy_from_slice(&1u32.to_le_bytes());
        records[off + 8..off + 12].copy_from_slice(&1u32.to_le_bytes());
    }
    unsafe { write_upload(args_buf, &records) };

    let rt = create_rt(host, dev).expect("render target");
    let rtv_heap = create_descriptor_heap(
        host,
        dev,
        D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
        1,
        D3D12_DESCRIPTOR_HEAP_FLAG_NONE,
    )
    .expect("rtv heap");
    let rtv = heap_cpu_start(rtv_heap);
    create_rtv(host, dev, rt, rtv);
    let srv_heap = create_descriptor_heap(
        host,
        dev,
        D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
        1,
        D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
    )
    .expect("shader visible heap");
    let queue = shared_console_queue(host, dev);
    let fence = create_fence(host, dev).expect("fence");

    const CLS: usize = 8;
    const DIRECT_PER_CL: usize = 15;
    const INDIRECT_PER_CL: u32 = 10;
    let baseline = mh_bridge::stats();
    let mut allocators = Vec::with_capacity(CLS);
    let mut lists = Vec::with_capacity(CLS);
    for _ in 0..CLS {
        let alloc = create_allocator(host, dev).expect("allocator");
        let list = create_console_list(host, dev, alloc).expect("console list");
        unsafe {
            list_set_rs(list, rs);
            list_set_pso(list, pso);
            list_set_topology(list, 4);
            list_set_descriptor_heaps(list, &[srv_heap]);
            list_set_rtv(list, rtv);
            list_set_viewport(list, 0.0, 0.0, RT_WIDTH as f32, RT_HEIGHT as f32);
            list_set_scissor(list, 0, 0, RT_WIDTH as i32, RT_HEIGHT as i32);
            list_clear_rtv(list, rtv);
            list_set_gfx_consts(list, 0, &[0, 0, 0, 0], 0);
            for _ in 0..DIRECT_PER_CL {
                list_dispatch_mesh(list, 1, 1, 1);
            }
            list_execute_indirect(list, sig, INDIRECT_PER_CL, args_buf, 0);
        }
        let hr = unsafe { list_close(list) };
        assert_eq!(hr, 0, "Close hr=0x{:08x}", hr as u32);
        allocators.push(alloc);
        lists.push(list);
    }

    assert_eq!(atole_mh::debug_scratch_clamped(), 0, "no scratch_clamped");
    assert_eq!(
        atole_mh::debug_scratch_total_bytes(dev),
        96 << 20,
        "compact 96 MiB scratch pool"
    );
    assert_eq!(
        atole_mh::debug_scratch_fast_slot_count(dev),
        749,
        "749 compact slots at 96 MiB"
    );
    let stats_mid = mh_bridge::stats();
    assert_eq!(
        stats_mid.scratch_alloc_failed, baseline.scratch_alloc_failed,
        "no scratch_alloc_failed while 8 CLs are unsubmitted"
    );
    assert_eq!(
        stats_mid.emulated_false, baseline.emulated_false,
        "no emulated=false while recording unsubmitted CLs"
    );
    let ranges = atole_mh::debug_scratch_ranges(dev);
    assert!(
        ranges.iter().all(|r| r.fence == 0),
        "owners are unsubmitted before ExecuteCommandLists: {ranges:?}"
    );

    unsafe {
        queue_execute_lists(queue, &lists);
        let hr = queue_signal(queue, fence, 1);
        assert!(hr >= 0, "Signal hr=0x{:08x}", hr as u32);
        assert!(wait_fence(fence, 1, Duration::from_secs(15)), "fence timeout");
    }
    assert_eq!(unsafe { device_removed_reason(host, dev) }, 0);
    let stats = mh_bridge::stats();
    assert_eq!(
        stats.scratch_alloc_failed, baseline.scratch_alloc_failed,
        "scratch_alloc_failed must stay 0"
    );
    assert_eq!(
        stats.emulated_false, baseline.emulated_false,
        "emulated_false must stay 0"
    );
    assert!(
        stats.dispatch_emulated >= baseline.dispatch_emulated + (CLS * DIRECT_PER_CL) as u64,
        "direct fallback dispatches emulated: {} vs {}",
        stats.dispatch_emulated - baseline.dispatch_emulated,
        CLS * DIRECT_PER_CL
    );
    assert!(
        stats.indirect_emulated >= baseline.indirect_emulated + CLS as u64,
        "indirect mesh executions emulated"
    );
    assert_eq!(atole_mh::debug_indirect_skip_count(), 0);
    assert_eq!(atole_mh::debug_scratch_clamped(), 0);
    // After the submission fence completes, owner ranges drain cleanly.
    let drained = atole_mh::debug_scratch_ranges(dev);
    assert!(
        drained.is_empty(),
        "expected scratch owners retired after fence completion: {drained:?}"
    );
    assert_debug_clean(dev, "scratch cross-CL test");

    for list in &lists {
        let pc = unsafe { crate::console_list::resolve_pc_list(*list) };
        unsafe { crate::mh_bridge::on_cl_destroyed(pc) };
        release(*list);
    }
    for alloc in allocators {
        release(alloc);
    }
    release(fence);
    release(srv_heap);
    release(rtv_heap);
    release(rt);
    release(args_buf);
    release(sig);
    release(pso);
    release(rs);
    reset_overrides();
}

#[test]
fn gpu_console_list_coexistence_state_restore_v01016() {
    let _guard = GPU_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _layout_guard = crate::console_list::TEST_NEWER_LAYOUT_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    crate::console_list::set_newer_layout(true);
    let Some(host) = acquire_host() else {
        eprintln!("mesh GPU test skipped: no D3D12 host device");
        return;
    };
    let Ok(dxc) = DxcSession::discover() else {
        eprintln!("mesh GPU test skipped: DXC unavailable");
        return;
    };
    let dev = host.device.as_ptr().cast::<c_void>();
    let _ = drain_debug(dev);
    atole_mh::set_topo_cache_enabled_override(Some(false));
    atole_mh::set_barrier_fusion_override(Some(true));
    atole_mh::set_scratch_pool_mb_override(Some(96));
    atole_mh::debug_reset_scratch_stats();
    atole_mh::debug_reset_inflight_stats();
    atole_mh::variant::clear();
    let baseline = mh_bridge::stats();

    let rs = create_registered_rs(host, dev).expect("registered root signature");
    let vs = compile(&dxc, "vs_6_0", VS_INDEXED_TRI).expect("compile VS");
    let ps_a = compile(&dxc, "ps_6_0", PS_FIXED_11_22_33).expect("compile PS A");
    let ps_b = compile(&dxc, "ps_6_0", PS_FIXED_44_55_66).expect("compile PS B");
    let pso_a = create_graphics_pso_raw(host, dev, rs, &vs, &ps_a).expect("native PSO A");
    let pso_b = create_graphics_pso_raw(host, dev, rs, &vs, &ps_b).expect("native PSO B");
    let ms_fb = compile(&dxc, "ms_6_5", MS_WAVE_QUAD).expect("compile wave MS");
    let ms_fast = compile(&dxc, "ms_6_5", MS_FAST_QUAD).expect("compile fast MS");
    let ps_fb = compile(&dxc, "ps_6_0", PS_FIXED_55_77_99).expect("compile mesh PS fallback");
    let ps_fast = compile(&dxc, "ps_6_0", PS_FIXED_77_88_99).expect("compile mesh PS fast");
    let mesh_fb = create_mesh_pso(host, dev, rs, &ms_fb, &ps_fb).expect("mesh FALLBACK PSO");
    let mesh_fast = create_mesh_pso(host, dev, rs, &ms_fast, &ps_fast).expect("mesh FAST PSO");
    assert_eq!(atole_mh::variant::is_fast_eligible(mesh_fb as usize), Some(false));
    assert_eq!(atole_mh::variant::is_fast_eligible(mesh_fast as usize), Some(true));

    let index_buf = create_buffer(
        host,
        dev,
        256,
        D3D12_HEAP_TYPE_UPLOAD,
        D3D12_RESOURCE_STATE_GENERIC_READ,
    )
    .expect("index buffer");
    let mut indices = [0u8; 6];
    indices[0..2].copy_from_slice(&0u16.to_le_bytes());
    indices[2..4].copy_from_slice(&1u16.to_le_bytes());
    indices[4..6].copy_from_slice(&2u16.to_le_bytes());
    unsafe { write_upload(index_buf, &indices) };
    let idx_desc = D3D12ResourceDesc {
        dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        alignment: 0,
        width: 256,
        height: 1,
        depth_or_array_size: 1,
        mip_levels: 1,
        format: DXGI_FORMAT_UNKNOWN,
        sample_desc: DxgiSampleDesc { count: 1, quality: 0 },
        layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        flags: D3D12_RESOURCE_FLAG_NONE,
    };
    let title_va = 0x1_0000_0000u64;
    unsafe {
        crate::mh_bridge::register_title_va_backing(title_va, 256, index_buf, &idx_desc);
    }

    let rt = create_rt(host, dev).expect("render target");
    let readback = create_buffer(
        host,
        dev,
        READBACK_BYTES,
        D3D12_HEAP_TYPE_READBACK,
        D3D12_RESOURCE_STATE_COPY_DEST,
    )
    .expect("readback");
    let rtv_heap = create_descriptor_heap(
        host,
        dev,
        D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
        1,
        D3D12_DESCRIPTOR_HEAP_FLAG_NONE,
    )
    .expect("rtv heap");
    let rtv = heap_cpu_start(rtv_heap);
    create_rtv(host, dev, rt, rtv);
    let srv_heap = create_descriptor_heap(
        host,
        dev,
        D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
        1,
        D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
    )
    .expect("srv heap");
    let allocator = create_allocator(host, dev).expect("allocator");
    let list = create_console_list(host, dev, allocator).expect("console list");
    let queue = shared_console_queue(host, dev);
    let fence = create_fence(host, dev).expect("fence");
    let pc_list = unsafe { crate::console_list::resolve_pc_list(list) };
    let index_view = D3D12IndexBufferView {
        buffer_location: title_va,
        size_in_bytes: 6,
        format: atole_mh::mh_d3d12_raw::types::DXGI_FORMAT_R16_UINT,
    };

    unsafe {
        list_set_rs(list, rs);
        list_set_topology(list, 4);
        list_set_descriptor_heaps(list, &[srv_heap]);
        list_set_rtv(list, rtv);
        list_clear_rtv(list, rtv);
        list_set_index_buffer(list, &index_view);
        list_set_gfx_consts(list, 0, &[0, 0, 0, 0], 0);

        // Phase 0: native DrawIndexedInstanced.
        list_set_pso(list, pso_a);
        assert_eq!(mh_bridge::cl_stage_flags(pc_list), (false, false));
        list_set_viewport(list, 0.0, 0.0, 1.0, RT_HEIGHT as f32);
        list_set_scissor(list, 0, 0, 1, RT_HEIGHT as i32);
        list_draw_indexed(list, 3, 1);

        // Phase 1: FALLBACK DispatchMesh on the same console list.
        list_set_pso(list, mesh_fb);
        list_set_viewport(list, 1.0, 0.0, 1.0, RT_HEIGHT as f32);
        list_set_scissor(list, 1, 0, 2, RT_HEIGHT as i32);
        list_dispatch_mesh(list, 1, 1, 1);

        // Phase 2: back to a native DrawIndexedInstanced (different PSO).
        list_set_pso(list, pso_b);
        assert_eq!(mh_bridge::cl_stage_flags(pc_list), (false, false));
        list_set_viewport(list, 2.0, 0.0, 1.0, RT_HEIGHT as f32);
        list_set_scissor(list, 2, 0, 3, RT_HEIGHT as i32);
        list_draw_indexed(list, 3, 1);

        // Phase 3: FAST DispatchMesh on the same console list.
        list_set_pso(list, mesh_fast);
        list_set_viewport(list, 3.0, 0.0, 1.0, RT_HEIGHT as f32);
        list_set_scissor(list, 3, 0, 4, RT_HEIGHT as i32);
        list_dispatch_mesh(list, 1, 1, 1);

        // Phase 4: native DrawIndexedInstanced again.
        list_set_pso(list, pso_a);
        assert_eq!(mh_bridge::cl_stage_flags(pc_list), (false, false));
        list_set_viewport(list, 4.0, 0.0, 1.0, RT_HEIGHT as f32);
        list_set_scissor(list, 4, 0, 5, RT_HEIGHT as i32);
        list_draw_indexed(list, 3, 1);

        list_barrier_transition(pc_list, rt, STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_COPY_SOURCE);
        list_copy_rt_to_readback(pc_list, rt, readback);
    }
    let hr = unsafe { list_close(list) };
    assert_eq!(hr, 0, "Close hr=0x{:08x}", hr as u32);
    unsafe {
        queue_execute_lists(queue, &[list]);
        let hr = queue_signal(queue, fence, 1);
        assert!(hr >= 0, "Signal hr=0x{:08x}", hr as u32);
        assert!(wait_fence(fence, 1, Duration::from_secs(15)), "fence timeout");
    }
    assert_eq!(unsafe { device_removed_reason(host, dev) }, 0);
    let expected = [
        [11u8, 22, 33, 255],
        [55u8, 77, 99, 255],
        [44u8, 55, 66, 255],
        [77u8, 88, 99, 255],
        [11u8, 22, 33, 255],
    ];
    for (col, want) in expected.iter().enumerate() {
        let px = unsafe { readback_pixel(readback, col as u32, 0) };
        assert_eq!(px, *want, "coexistence column {col}");
    }
    let stats = mh_bridge::stats();
    assert_eq!(stats.emulated_false, baseline.emulated_false);
    assert_eq!(stats.scratch_alloc_failed, baseline.scratch_alloc_failed);
    assert_eq!(stats.driver_pso_failure, baseline.driver_pso_failure);
    assert!(stats.fast_count > baseline.fast_count);
    assert!(stats.fallback_count > baseline.fallback_count);
    assert_eq!(stats.codegen_rev, "v11_cg14");
    assert_eq!(atole_mh::debug_scratch_clamped(), 0);
    assert_debug_clean(dev, "console coexistence test");

    unsafe { crate::mh_bridge::on_cl_destroyed(pc_list) };
    release(list);
    release(allocator);
    release(fence);
    release(srv_heap);
    release(rtv_heap);
    release(readback);
    release(rt);
    let _ = crate::mh_bridge::remove_title_va_backings_for_resource(index_buf);
    release(index_buf);
    release(mesh_fast);
    release(mesh_fb);
    release(pso_b);
    release(pso_a);
    release(rs);
    reset_overrides();
}

const PS_ROOT_CONST_COLOR: &str = r#"
cbuffer Color : register(b0) { float4 color; };
float4 main() : SV_Target { return color; }
"#;

/// Real-title topology: the mesh PSO stream carries a synthesized host-plan
/// root signature while the console command list binds a *different* title
/// root signature, and root constants are set in title parameter/dword space.
/// The root binding must translate the signature and constants into host-plan
/// space so `DispatchMesh` emulates instead of skipping with
/// `pso_rejected_or_rs_mismatch`.
#[test]
fn gpu_mesh_plan_root_binding_translates_title_rs_and_constants_v01016() {
    let _guard = GPU_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _layout_guard = crate::console_list::TEST_NEWER_LAYOUT_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    crate::console_list::set_newer_layout(true);
    let Some(host) = acquire_host() else {
        eprintln!("mesh GPU test skipped: no D3D12 host device");
        return;
    };
    let Ok(dxc) = DxcSession::discover() else {
        eprintln!("mesh GPU test skipped: DXC unavailable");
        return;
    };
    let dev = host.device.as_ptr().cast::<c_void>();
    let _ = drain_debug(dev);
    atole_mh::set_topo_cache_enabled_override(Some(false));
    atole_mh::set_barrier_fusion_override(Some(true));
    atole_mh::set_scratch_pool_mb_override(Some(96));
    atole_mh::debug_reset_scratch_stats();
    atole_mh::debug_reset_inflight_stats();
    atole_mh::variant::clear();
    let baseline = mh_bridge::stats();

    // Title root signature: one root-constants parameter at b0 space 0.
    let title_rs = create_registered_rs(host, dev).expect("title root signature");

    // Translated-stage fixture: the title constant at (slot 0, dword 1..5)
    // fills the synthesized plan's user-data dwords 0..4.
    let plan_ps = HostShader {
        stage: HwStage::Ps,
        dxil: vec![0x44, 0x58, 0x42, 0x43],
        user_data: (0..4u32)
            .map(|i| UserData {
                index: i,
                slot: 0,
                root: RootType::Constants,
                dword: i + 1,
            })
            .collect(),
        samplers: Vec::new(),
        static_samplers: Vec::new(),
        root_cbvs: Vec::new(),
        root_srvs: vec![3],
        root_uavs: Vec::new(),
        root_indexed_views: Vec::new(),
        half_views: Vec::new(),
        half_accesses: 0,
        lds_meetings: [0, 0],
        constant_reads: Vec::new(),
        slot_views: Vec::new(),
        promoted_cbvs: Vec::new(),
        promoted_srvs: Vec::new(),
        promoted_table_srvs: Vec::new(),
        promoted_bundle: 0,
        promoted_samplers: Vec::new(),
        promoted_table_uavs: Vec::new(),
        raw_uav_shift_base: 0,
        packed_shifts: false,
    };
    let stages = [(&plan_ps, D3D12_SHADER_VISIBILITY_PIXEL)];
    let plan_root =
        create_root_signature_for_stages(host, &stages, false).expect("plan root signature");
    let plan_root_ptr = plan_root.as_ptr() as *mut c_void;
    assert_ne!(
        plan_root_ptr as usize, title_rs as usize,
        "title and synthesized host root signatures must be distinct objects"
    );

    let ms = compile(&dxc, "ms_6_5", MS_WAVE_QUAD).expect("compile MS");
    let ps = compile(&dxc, "ps_6_0", PS_ROOT_CONST_COLOR).expect("compile PS");
    let ps_fixed = compile(&dxc, "ps_6_0", PS_FIXED_55_77_99).expect("compile fixed PS");
    let mut mesh_pso = ptr::null_mut();
    {
        let mut buf = atole_mh::AlignedStreamBuf::new();
        append_mesh_stream_subobjects(&mut buf, plan_root_ptr, &ms, &ps);
        let desc = buf.as_mut_stream_desc();
        let hr = unsafe {
            mh_bridge::handle_create_pipeline_state(
                dev,
                &desc,
                &IID_ID3D12_PIPELINE_STATE,
                &mut mesh_pso,
            )
        };
        assert!(
            hr >= 0 && !mesh_pso.is_null(),
            "mesh plan PSO hr=0x{:08x}",
            hr as u32
        );
    }
    let mut mesh_fixed = ptr::null_mut();
    {
        let mut buf = atole_mh::AlignedStreamBuf::new();
        append_mesh_stream_subobjects(&mut buf, plan_root_ptr, &ms, &ps_fixed);
        let desc = buf.as_mut_stream_desc();
        let hr = unsafe {
            mh_bridge::handle_create_pipeline_state(
                dev,
                &desc,
                &IID_ID3D12_PIPELINE_STATE,
                &mut mesh_fixed,
            )
        };
        assert!(
            hr >= 0 && !mesh_fixed.is_null(),
            "mesh fixed plan PSO hr=0x{:08x}",
            hr as u32
        );
    }
    let plan_root_control =
        create_root_signature_for_stages(host, &stages, false).expect("plan root signature 2");
    register_pso_root_binding(mesh_fixed, &stages, plan_root, false, Vec::new());
    register_pso_root_binding(mesh_pso, &stages, plan_root_control, false, Vec::new());

    let rt = create_rt(host, dev).expect("render target");
    let readback = create_buffer(
        host,
        dev,
        READBACK_BYTES,
        D3D12_HEAP_TYPE_READBACK,
        D3D12_RESOURCE_STATE_COPY_DEST,
    )
    .expect("readback");
    let rtv_heap = create_descriptor_heap(
        host,
        dev,
        D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
        1,
        D3D12_DESCRIPTOR_HEAP_FLAG_NONE,
    )
    .expect("rtv heap");
    let rtv = heap_cpu_start(rtv_heap);
    create_rtv(host, dev, rt, rtv);
    let srv_heap = create_descriptor_heap(
        host,
        dev,
        D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
        1,
        D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
    )
    .expect("srv heap");
    let allocator = create_allocator(host, dev).expect("allocator");
    let list = create_console_list(host, dev, allocator).expect("console list");
    let queue = shared_console_queue(host, dev);
    let fence = create_fence(host, dev).expect("fence");
    let pc_list = unsafe { crate::console_list::resolve_pc_list(list) };

    let want = [51u8, 102, 153, 255];
    let floats = [
        f32::from(want[0]) / 255.0,
        f32::from(want[1]) / 255.0,
        f32::from(want[2]) / 255.0,
        f32::from(want[3]) / 255.0,
    ];
    let words = [
        floats[0].to_bits(),
        floats[1].to_bits(),
        floats[2].to_bits(),
        floats[3].to_bits(),
    ];
    unsafe {
        list_set_rs(list, title_rs);
        list_set_topology(list, 4);
        list_set_rtv(list, rtv);
        list_clear_rtv(list, rtv);
        list_set_descriptor_heaps(list, &[srv_heap]);
        // Control: fixed-color PS on the same synthesized plan root signature.
        list_set_pso(list, mesh_fixed);
        list_set_viewport(list, 0.0, 0.0, 1.0, RT_HEIGHT as f32);
        list_set_scissor(list, 0, 0, 1, RT_HEIGHT as i32);
        list_dispatch_mesh(list, 1, 1, 1);
        // Candidate: PS reads root constants set in title parameter space.
        list_set_pso(list, mesh_pso);
        assert_eq!(
            atole_mh::track::tracked_root_signature(pc_list as usize, true),
            plan_root_ptr as usize,
            "tracked root signature must be the mesh PSO's host plan signature"
        );
        // An unmapped non-zero title root SRV must track the valid zeroed host
        // buffer VA (never VA 0, which makes shader reads fault on the GPU).
        list_set_gfx_root_srv(list, 3, 0xdead_0000_0000);
        let zero_srv = crate::d3d12_host::fallback_root_va(1).expect("zero srv VA");
        assert_ne!(zero_srv, 0);
        let state = atole_mh::track::describe_root_state(pc_list as usize, true);
        assert!(
            state.contains(&format!("1:srv(0x{zero_srv:x})")),
            "unmapped root SRV must track the zero-buffer fallback (state={state})"
        );
        // Title constant offset 1..5 maps onto host plan user-data dwords 0..4.
        list_set_gfx_consts(list, 0, &words, 1);
        list_set_viewport(list, 1.0, 0.0, 1.0, RT_HEIGHT as f32);
        list_set_scissor(list, 1, 0, 2, RT_HEIGHT as i32);
        list_dispatch_mesh(list, 1, 1, 1);
        // Barrier through the console list so it flushes Barrier-Fusion
        // pending dispatches before the copy.
        list_barrier_transition(list, rt, STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_COPY_SOURCE);
        list_copy_rt_to_readback(pc_list, rt, readback);
    }
    let close_hr = unsafe { list_close(list) };
    assert_eq!(close_hr, 0, "Close hr=0x{:08x}", close_hr as u32);
    unsafe {
        queue_execute_lists(queue, &[list]);
        let hr = queue_signal(queue, fence, 1);
        assert!(hr >= 0, "Signal hr=0x{:08x}", hr as u32);
        assert!(wait_fence(fence, 1, Duration::from_secs(15)), "fence timeout");
    }
    assert_eq!(unsafe { device_removed_reason(host, dev) }, 0);
    let px_fixed = unsafe { readback_pixel(readback, 0, 0) };
    let px = unsafe { readback_pixel(readback, 1, 0) };
    let stats = mh_bridge::stats();
    eprintln!("plan root binding stats={stats:?} px_fixed={px_fixed:?} px={px:?}");
    assert_eq!(
        px_fixed,
        [55u8, 77, 99, 255],
        "control fixed-color plan dispatch pixel"
    );
    assert_eq!(
        px, want,
        "plan root-binding constant translation pixel (got {px:?})"
    );
    assert_eq!(stats.emulated_false, baseline.emulated_false);
    assert_eq!(stats.scratch_alloc_failed, baseline.scratch_alloc_failed);
    assert_eq!(stats.driver_pso_failure, baseline.driver_pso_failure);
    assert!(
        stats.dispatch_emulated > baseline.dispatch_emulated
            || stats.fallback_count > baseline.fallback_count
            || stats.fast_count > baseline.fast_count,
        "mesh dispatch must emulate (stats={stats:?})"
    );
    assert_eq!(stats.codegen_rev, "v11_cg14");
    assert_eq!(atole_mh::debug_scratch_clamped(), 0);
    assert_debug_clean(dev, "mesh plan root binding test");

    unsafe { crate::mh_bridge::on_cl_destroyed(pc_list) };
    release(list);
    release(allocator);
    release(fence);
    release(srv_heap);
    release(rtv_heap);
    release(readback);
    release(rt);
    release(mesh_fixed);
    release(mesh_pso);
    release(title_rs);
    reset_overrides();
}
