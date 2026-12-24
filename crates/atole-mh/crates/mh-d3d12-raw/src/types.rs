//! Core `#[repr(C)]` ABI types and constants for Direct3D 12.
//!
//! No static imports are declared here; these mirror Windows SDK `10.0.26100.0`
//! definitions verbatim for use in COM vtable signatures.

use core::ffi::{c_char, c_void};
use windows_sys::core::HRESULT;

pub const S_OK: HRESULT = 0;
pub const E_NOTIMPL: HRESULT = 0x8000_4001u32 as i32;
pub const E_FAIL: HRESULT = 0x8000_4005u32 as i32;
pub const E_INVALIDARG: HRESULT = 0x8007_0057u32 as i32;
pub const E_NOINTERFACE: HRESULT = 0x8000_4002u32 as i32;
pub const E_OUTOFMEMORY: HRESULT = 0x8007_000Eu32 as i32;
pub const HRESULT_FILE_NOT_FOUND: HRESULT = 0x8007_0002u32 as i32;

pub type D3DFeatureLevel = u32;
pub const D3D_FEATURE_LEVEL_12_0: D3DFeatureLevel = 0xc000;
pub const D3D_FEATURE_LEVEL_12_1: D3DFeatureLevel = 0xc100;
pub const D3D_FEATURE_LEVEL_12_2: D3DFeatureLevel = 0xc200;

pub type D3DShaderModel = u32;
pub const D3D_SHADER_MODEL_6_5: D3DShaderModel = 0x65;

pub type D3DRootSignatureVersion = u32;
pub const D3D_ROOT_SIGNATURE_VERSION_1_0: D3DRootSignatureVersion = 1;
pub const D3D_ROOT_SIGNATURE_VERSION_1_1: D3DRootSignatureVersion = 2;

pub type D3D12Feature = u32;
pub const D3D12_FEATURE_FEATURE_LEVELS: D3D12Feature = 2;
pub const D3D12_FEATURE_SHADER_MODEL: D3D12Feature = 7;
pub const D3D12_FEATURE_D3D12_OPTIONS4: D3D12Feature = 18;
pub const D3D12_FEATURE_D3D12_OPTIONS7: D3D12Feature = 32;
/// Historical sentinel supported by `refs/mesh-hybrid-cpp/src/proxy/proxy.cpp`.
pub const D3D12_FEATURE_MESH_SHADER_TIER_SENTINEL: D3D12Feature = 0x4D53_4854;

pub type D3D12MeshShaderTier = u32;
pub const D3D12_MESH_SHADER_TIER_NOT_SUPPORTED: D3D12MeshShaderTier = 0;
pub const D3D12_MESH_SHADER_TIER_1: D3D12MeshShaderTier = 10;

// Debug layer / info queue (`d3d12sdklayers.h`)
pub type D3D12MessageCategory = u32;
pub type D3D12MessageSeverity = u32;
pub type D3D12MessageId = u32;
pub const D3D12_MESSAGE_SEVERITY_CORRUPTION: D3D12MessageSeverity = 0;
pub const D3D12_MESSAGE_SEVERITY_ERROR: D3D12MessageSeverity = 1;
pub const D3D12_MESSAGE_SEVERITY_WARNING: D3D12MessageSeverity = 2;
pub const D3D12_MESSAGE_SEVERITY_INFO: D3D12MessageSeverity = 3;
pub const D3D12_MESSAGE_SEVERITY_MESSAGE: D3D12MessageSeverity = 4;

/// `D3D12_MESSAGE` from `d3d12sdklayers.h` (MSVC x64: size 32).
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct D3D12Message {
    pub category: D3D12MessageCategory,
    pub severity: D3D12MessageSeverity,
    pub id: D3D12MessageId,
    pub p_description: *const c_char,
    pub description_byte_length: usize,
}

pub type D3D12CommandListType = u32;
pub const D3D12_COMMAND_LIST_TYPE_DIRECT: D3D12CommandListType = 0;
pub const D3D12_COMMAND_LIST_TYPE_BUNDLE: D3D12CommandListType = 1;
pub const D3D12_COMMAND_LIST_TYPE_COMPUTE: D3D12CommandListType = 2;
pub const D3D12_COMMAND_LIST_TYPE_COPY: D3D12CommandListType = 3;

pub type D3D12PipelineStateSubobjectType = u32;
pub const D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_ROOT_SIGNATURE: D3D12PipelineStateSubobjectType = 0;
pub const D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_VS: D3D12PipelineStateSubobjectType = 1;
pub const D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PS: D3D12PipelineStateSubobjectType = 2;
pub const D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DS: D3D12PipelineStateSubobjectType = 3;
pub const D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_HS: D3D12PipelineStateSubobjectType = 4;
pub const D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_GS: D3D12PipelineStateSubobjectType = 5;
pub const D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_CS: D3D12PipelineStateSubobjectType = 6;
pub const D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_STREAM_OUTPUT: D3D12PipelineStateSubobjectType = 7;
pub const D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_BLEND: D3D12PipelineStateSubobjectType = 8;
pub const D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_MASK: D3D12PipelineStateSubobjectType = 9;
pub const D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RASTERIZER: D3D12PipelineStateSubobjectType = 10;
pub const D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL: D3D12PipelineStateSubobjectType = 11;
pub const D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_INPUT_LAYOUT: D3D12PipelineStateSubobjectType = 12;
pub const D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_IB_STRIP_CUT_VALUE: D3D12PipelineStateSubobjectType =
    13;
pub const D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PRIMITIVE_TOPOLOGY: D3D12PipelineStateSubobjectType =
    14;
pub const D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RENDER_TARGET_FORMATS:
    D3D12PipelineStateSubobjectType = 15;
pub const D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL_FORMAT:
    D3D12PipelineStateSubobjectType = 16;
pub const D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_DESC: D3D12PipelineStateSubobjectType = 17;
pub const D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_NODE_MASK: D3D12PipelineStateSubobjectType = 18;
pub const D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_CACHED_PSO: D3D12PipelineStateSubobjectType = 19;
pub const D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_FLAGS: D3D12PipelineStateSubobjectType = 20;
pub const D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL1: D3D12PipelineStateSubobjectType = 21;
pub const D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_VIEW_INSTANCING: D3D12PipelineStateSubobjectType = 22;
pub const D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_AS: D3D12PipelineStateSubobjectType = 24;
pub const D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_MS: D3D12PipelineStateSubobjectType = 25;
pub const D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL2: D3D12PipelineStateSubobjectType = 26;
pub const D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RASTERIZER1: D3D12PipelineStateSubobjectType = 27;
pub const D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RASTERIZER2: D3D12PipelineStateSubobjectType = 28;

pub type D3D12RootParameterType = u32;
pub const D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE: D3D12RootParameterType = 0;
pub const D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS: D3D12RootParameterType = 1;
pub const D3D12_ROOT_PARAMETER_TYPE_CBV: D3D12RootParameterType = 2;
pub const D3D12_ROOT_PARAMETER_TYPE_SRV: D3D12RootParameterType = 3;
pub const D3D12_ROOT_PARAMETER_TYPE_UAV: D3D12RootParameterType = 4;

pub type D3D12RootDescriptorFlags = u32;
pub const D3D12_ROOT_DESCRIPTOR_FLAG_NONE: D3D12RootDescriptorFlags = 0;
pub const D3D12_ROOT_DESCRIPTOR_FLAG_DATA_VOLATILE: D3D12RootDescriptorFlags = 0x2;

pub type D3D12ShaderVisibility = u32;
pub const D3D12_SHADER_VISIBILITY_ALL: D3D12ShaderVisibility = 0;
pub const D3D12_SHADER_VISIBILITY_VERTEX: D3D12ShaderVisibility = 1;
pub const D3D12_SHADER_VISIBILITY_HULL: D3D12ShaderVisibility = 2;
pub const D3D12_SHADER_VISIBILITY_DOMAIN: D3D12ShaderVisibility = 3;
pub const D3D12_SHADER_VISIBILITY_GEOMETRY: D3D12ShaderVisibility = 4;
pub const D3D12_SHADER_VISIBILITY_PIXEL: D3D12ShaderVisibility = 5;
pub const D3D12_SHADER_VISIBILITY_AMPLIFICATION: D3D12ShaderVisibility = 6;
pub const D3D12_SHADER_VISIBILITY_MESH: D3D12ShaderVisibility = 7;

pub type D3D12RootSignatureFlags = u32;
pub const D3D12_ROOT_SIGNATURE_FLAG_NONE: D3D12RootSignatureFlags = 0;
pub const D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT:
    D3D12RootSignatureFlags = 0x1;
pub const D3D12_ROOT_SIGNATURE_FLAG_DENY_VERTEX_SHADER_ROOT_ACCESS: D3D12RootSignatureFlags = 0x2;
pub const D3D12_ROOT_SIGNATURE_FLAG_DENY_HULL_SHADER_ROOT_ACCESS: D3D12RootSignatureFlags = 0x4;
pub const D3D12_ROOT_SIGNATURE_FLAG_DENY_DOMAIN_SHADER_ROOT_ACCESS: D3D12RootSignatureFlags = 0x8;
pub const D3D12_ROOT_SIGNATURE_FLAG_DENY_GEOMETRY_SHADER_ROOT_ACCESS: D3D12RootSignatureFlags = 0x10;
pub const D3D12_ROOT_SIGNATURE_FLAG_DENY_PIXEL_SHADER_ROOT_ACCESS: D3D12RootSignatureFlags = 0x20;
pub const D3D12_ROOT_SIGNATURE_FLAG_ALLOW_STREAM_OUTPUT: D3D12RootSignatureFlags = 0x40;
pub const D3D12_ROOT_SIGNATURE_FLAG_LOCAL_ROOT_SIGNATURE: D3D12RootSignatureFlags = 0x80;
pub const D3D12_ROOT_SIGNATURE_FLAG_DENY_AMPLIFICATION_SHADER_ROOT_ACCESS:
    D3D12RootSignatureFlags = 0x100;
pub const D3D12_ROOT_SIGNATURE_FLAG_DENY_MESH_SHADER_ROOT_ACCESS: D3D12RootSignatureFlags = 0x200;
pub const D3D12_ROOT_SIGNATURE_FLAG_CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED: D3D12RootSignatureFlags =
    0x400;
pub const D3D12_ROOT_SIGNATURE_FLAG_SAMPLER_HEAP_DIRECTLY_INDEXED: D3D12RootSignatureFlags = 0x800;

pub type D3D12PrimitiveTopologyType = u32;
pub const D3D12_PRIMITIVE_TOPOLOGY_TYPE_UNDEFINED: D3D12PrimitiveTopologyType = 0;
pub const D3D12_PRIMITIVE_TOPOLOGY_TYPE_POINT: D3D12PrimitiveTopologyType = 1;
pub const D3D12_PRIMITIVE_TOPOLOGY_TYPE_LINE: D3D12PrimitiveTopologyType = 2;
pub const D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE: D3D12PrimitiveTopologyType = 3;

pub type D3D12FillMode = u32;
pub const D3D12_FILL_MODE_WIREFRAME: D3D12FillMode = 2;
pub const D3D12_FILL_MODE_SOLID: D3D12FillMode = 3;

pub type D3D12CullMode = u32;
pub const D3D12_CULL_MODE_NONE: D3D12CullMode = 1;
pub const D3D12_CULL_MODE_FRONT: D3D12CullMode = 2;
pub const D3D12_CULL_MODE_BACK: D3D12CullMode = 3;

pub type D3D12ConservativeRasterizationMode = u32;
pub const D3D12_CONSERVATIVE_RASTERIZATION_MODE_OFF: D3D12ConservativeRasterizationMode = 0;

pub type D3D12Blend = u32;
pub const D3D12_BLEND_ZERO: D3D12Blend = 1;
pub const D3D12_BLEND_ONE: D3D12Blend = 2;

pub type D3D12BlendOp = u32;
pub const D3D12_BLEND_OP_ADD: D3D12BlendOp = 1;

pub type D3D12LogicOp = u32;
pub const D3D12_LOGIC_OP_NOOP: D3D12LogicOp = 4;

pub const D3D12_COLOR_WRITE_ENABLE_ALL: u8 = 0xF;

pub type D3D12DepthWriteMask = u32;
pub const D3D12_DEPTH_WRITE_MASK_ZERO: D3D12DepthWriteMask = 0;
pub const D3D12_DEPTH_WRITE_MASK_ALL: D3D12DepthWriteMask = 1;

pub type D3D12ComparisonFunc = u32;
pub const D3D12_COMPARISON_FUNC_LESS_EQUAL: D3D12ComparisonFunc = 4;
pub const D3D12_COMPARISON_FUNC_ALWAYS: D3D12ComparisonFunc = 8;

pub type D3D12StencilOp = u32;
pub const D3D12_STENCIL_OP_KEEP: D3D12StencilOp = 1;

pub const D3D12_DEFAULT_STENCIL_READ_MASK: u8 = 0xFF;
pub const D3D12_DEFAULT_STENCIL_WRITE_MASK: u8 = 0xFF;

pub const DXGI_FORMAT_UNKNOWN: u32 = 0;
pub const DXGI_FORMAT_R8G8B8A8_UNORM: u32 = 28;
pub const DXGI_FORMAT_R32_UINT: u32 = 42;
pub const DXGI_FORMAT_R16_UINT: u32 = 57;

// DXGI swap chain (`dxgi1_2.h`, SDK 10.0.26100.0)
pub type DxgiUsage = u32;
pub const DXGI_USAGE_RENDER_TARGET_OUTPUT: DxgiUsage = 0x20;
pub type DxgiScaling = u32;
pub const DXGI_SCALING_STRETCH: DxgiScaling = 0;
pub type DxgiSwapEffect = u32;
pub const DXGI_SWAP_EFFECT_FLIP_DISCARD: DxgiSwapEffect = 4;
pub type DxgiAlphaMode = u32;
pub const DXGI_ALPHA_MODE_UNSPECIFIED: DxgiAlphaMode = 0;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DxgiRational {
    pub numerator: u32,
    pub denominator: u32,
}

/// `DXGI_SWAP_CHAIN_DESC1` (MSVC x64: size 48).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DxgiSwapChainDesc1 {
    pub width: u32,
    pub height: u32,
    pub format: DxgiFormat,
    pub stereo: i32,
    pub sample_desc: DxgiSampleDesc,
    pub buffer_usage: DxgiUsage,
    pub buffer_count: u32,
    pub scaling: DxgiScaling,
    pub swap_effect: DxgiSwapEffect,
    pub alpha_mode: DxgiAlphaMode,
    pub flags: u32,
}

/// Alias matching the Windows SDK C name.
#[allow(non_camel_case_types)]
pub type DXGI_SWAP_CHAIN_DESC1 = DxgiSwapChainDesc1;

/// `DXGI_SWAP_CHAIN_FULLSCREEN_DESC` (MSVC x64: size 20).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DxgiSwapChainFullscreenDesc {
    pub refresh_rate: DxgiRational,
    pub scanline_ordering: u32,
    pub scaling: u32,
    pub windowed: i32,
}

/// Alias matching the Windows SDK C name.
#[allow(non_camel_case_types)]
pub type DXGI_SWAP_CHAIN_FULLSCREEN_DESC = DxgiSwapChainFullscreenDesc;

pub type D3D12PipelineStateFlags = u32;
pub const D3D12_PIPELINE_STATE_FLAG_NONE: D3D12PipelineStateFlags = 0;

pub type D3D12BackgroundProcessingMode = u32;
pub const D3D12_BACKGROUND_PROCESSING_MODE_ALLOWED: D3D12BackgroundProcessingMode = 0;

pub type D3D12MeasurementsAction = u32;
pub const D3D12_MEASUREMENTS_ACTION_KEEP_ALL: D3D12MeasurementsAction = 0;
pub const D3D12_MEASUREMENTS_ACTION_COMMIT_RESULTS: D3D12MeasurementsAction = 1;

pub type D3D12IndirectArgumentType = u32;
pub const D3D12_INDIRECT_ARGUMENT_TYPE_DRAW: D3D12IndirectArgumentType = 0;
pub const D3D12_INDIRECT_ARGUMENT_TYPE_DRAW_INDEXED: D3D12IndirectArgumentType = 1;
pub const D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH: D3D12IndirectArgumentType = 2;
pub const D3D12_INDIRECT_ARGUMENT_TYPE_VERTEX_BUFFER_VIEW: D3D12IndirectArgumentType = 3;
pub const D3D12_INDIRECT_ARGUMENT_TYPE_INDEX_BUFFER_VIEW: D3D12IndirectArgumentType = 4;
pub const D3D12_INDIRECT_ARGUMENT_TYPE_CONSTANT: D3D12IndirectArgumentType = 5;
pub const D3D12_INDIRECT_ARGUMENT_TYPE_CONSTANT_BUFFER_VIEW: D3D12IndirectArgumentType = 6;
pub const D3D12_INDIRECT_ARGUMENT_TYPE_SHADER_RESOURCE_VIEW: D3D12IndirectArgumentType = 7;
pub const D3D12_INDIRECT_ARGUMENT_TYPE_UNORDERED_ACCESS_VIEW: D3D12IndirectArgumentType = 8;
pub const D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH_RAYS: D3D12IndirectArgumentType = 9;
pub const D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH_MESH: D3D12IndirectArgumentType = 10;
pub const D3D12_INDIRECT_ARGUMENT_TYPE_INCREMENTING_CONSTANT: D3D12IndirectArgumentType = 11;

pub const D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES: u32 = 0xFFFF_FFFF;

pub type D3D12GpuVirtualAddress = u64;
pub type D3D12PrimitiveTopology = u32;
pub const D3D_PRIMITIVE_TOPOLOGY_UNDEFINED: D3D12PrimitiveTopology = 0;
pub const D3D_PRIMITIVE_TOPOLOGY_LINELIST: D3D12PrimitiveTopology = 2;
pub const D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST: D3D12PrimitiveTopology = 4;

pub type D3D12ResourceStates = u32;
pub const D3D12_RESOURCE_STATE_COMMON: D3D12ResourceStates = 0;
pub const D3D12_RESOURCE_STATE_VERTEX_AND_CONSTANT_BUFFER: D3D12ResourceStates = 0x1;
pub const D3D12_RESOURCE_STATE_INDEX_BUFFER: D3D12ResourceStates = 0x2;
pub const D3D12_RESOURCE_STATE_UNORDERED_ACCESS: D3D12ResourceStates = 0x8;
pub const D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE: D3D12ResourceStates = 0x40;
pub const D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE: D3D12ResourceStates = 0x80;
pub const D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT: D3D12ResourceStates = 0x200;
pub const D3D12_RESOURCE_STATE_COPY_DEST: D3D12ResourceStates = 0x400;
pub const D3D12_RESOURCE_STATE_COPY_SOURCE: D3D12ResourceStates = 0x800;
pub const D3D12_RESOURCE_STATE_GENERIC_READ: D3D12ResourceStates = 0xAC3;

pub type D3D12HeapFlags = u32;
pub const D3D12_HEAP_FLAG_NONE: D3D12HeapFlags = 0;

pub type D3D12HeapType = u32;
pub const D3D12_HEAP_TYPE_DEFAULT: D3D12HeapType = 1;
pub const D3D12_HEAP_TYPE_UPLOAD: D3D12HeapType = 2;
pub const D3D12_HEAP_TYPE_READBACK: D3D12HeapType = 3;
pub const D3D12_HEAP_TYPE_CUSTOM: D3D12HeapType = 4;

pub type D3D12CpuPageProperty = u32;
pub const D3D12_CPU_PAGE_PROPERTY_UNKNOWN: D3D12CpuPageProperty = 0;

pub type D3D12MemoryPool = u32;
pub const D3D12_MEMORY_POOL_UNKNOWN: D3D12MemoryPool = 0;

pub type D3D12ResourceDimension = u32;
pub const D3D12_RESOURCE_DIMENSION_BUFFER: D3D12ResourceDimension = 1;

pub type D3D12TextureLayout = u32;
pub const D3D12_TEXTURE_LAYOUT_ROW_MAJOR: D3D12TextureLayout = 1;

pub type D3D12ResourceFlags = u32;
pub const D3D12_RESOURCE_FLAG_NONE: D3D12ResourceFlags = 0;
pub const D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS: D3D12ResourceFlags = 0x4;

pub type D3D12ResourceBarrierType = u32;
pub const D3D12_RESOURCE_BARRIER_TYPE_TRANSITION: D3D12ResourceBarrierType = 0;
pub const D3D12_RESOURCE_BARRIER_TYPE_ALIASING: D3D12ResourceBarrierType = 1;
pub const D3D12_RESOURCE_BARRIER_TYPE_UAV: D3D12ResourceBarrierType = 2;

pub type D3D12ResourceBarrierFlags = u32;
pub const D3D12_RESOURCE_BARRIER_FLAG_NONE: D3D12ResourceBarrierFlags = 0;

pub type D3D12DescriptorHeapType = u32;
pub const D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV: D3D12DescriptorHeapType = 0;
pub const D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER: D3D12DescriptorHeapType = 1;
pub const D3D12_DESCRIPTOR_HEAP_TYPE_RTV: D3D12DescriptorHeapType = 2;
pub const D3D12_DESCRIPTOR_HEAP_TYPE_DSV: D3D12DescriptorHeapType = 3;

pub type D3D12DescriptorHeapFlags = u32;
pub const D3D12_DESCRIPTOR_HEAP_FLAG_NONE: D3D12DescriptorHeapFlags = 0;
pub const D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE: D3D12DescriptorHeapFlags = 0x1;

pub type D3D12CommandListFlags = u32;
pub const D3D12_COMMAND_LIST_FLAG_NONE: D3D12CommandListFlags = 0;

pub type D3D12FenceFlags = u32;
pub const D3D12_FENCE_FLAG_NONE: D3D12FenceFlags = 0;

pub type D3D12QueryHeapType = u32;
pub const D3D12_QUERY_HEAP_TYPE_OCCLUSION: D3D12QueryHeapType = 0;
pub const D3D12_QUERY_HEAP_TYPE_TIMESTAMP: D3D12QueryHeapType = 1;

pub type D3D12QueryType = u32;
pub const D3D12_QUERY_TYPE_OCCLUSION: D3D12QueryType = 0;
pub const D3D12_QUERY_TYPE_BINARY_OCCLUSION: D3D12QueryType = 1;
pub const D3D12_QUERY_TYPE_TIMESTAMP: D3D12QueryType = 2;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct D3D12QueryHeapDesc {
    pub typ: D3D12QueryHeapType,
    pub count: u32,
    pub node_mask: u32,
}

pub type D3D12DescriptorRangeType = u32;
pub const D3D12_DESCRIPTOR_RANGE_TYPE_SRV: D3D12DescriptorRangeType = 0;
pub const D3D12_DESCRIPTOR_RANGE_TYPE_UAV: D3D12DescriptorRangeType = 1;
pub const D3D12_DESCRIPTOR_RANGE_TYPE_CBV: D3D12DescriptorRangeType = 2;
pub const D3D12_DESCRIPTOR_RANGE_TYPE_SAMPLER: D3D12DescriptorRangeType = 3;

pub type D3D12DescriptorRangeFlags = u32;
pub const D3D12_DESCRIPTOR_RANGE_FLAG_NONE: D3D12DescriptorRangeFlags = 0;

pub type DxgiFormat = u32;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Luid {
    pub low_part: u32,
    pub high_part: i32,
}

impl Luid {
    #[inline]
    pub const fn pack_u64(self) -> u64 {
        (self.low_part as u64) | ((self.high_part as u32 as u64) << 32)
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct D3D12CpuDescriptorHandle {
    pub ptr: usize,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct D3D12GpuDescriptorHandle {
    pub ptr: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct D3D12ShaderBytecode {
    pub p_shader_bytecode: *const c_void,
    pub bytecode_length: usize,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct D3D12CachedPipelineState {
    pub p_cached_blob: *const c_void,
    pub cached_blob_size_in_bytes: usize,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct D3D12PipelineStateStreamDesc {
    pub size_in_bytes: usize,
    pub p_pipeline_state_subobject_stream: *mut c_void,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct D3D12CommandQueueDesc {
    pub typ: D3D12CommandListType,
    pub priority: i32,
    pub flags: u32,
    pub node_mask: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct D3D12IndexBufferView {
    pub buffer_location: D3D12GpuVirtualAddress,
    pub size_in_bytes: u32,
    pub format: DxgiFormat,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct D3D12VertexBufferView {
    pub buffer_location: D3D12GpuVirtualAddress,
    pub size_in_bytes: u32,
    pub stride_in_bytes: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct D3D12Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct D3D12FeatureDataShaderModel {
    pub highest_shader_model: D3DShaderModel,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct D3D12FeatureDataD3D12Options4 {
    pub msaa_64kb_aligned_texture_supported: i32,
    pub shared_resource_compatibility_tier: u32,
    pub native_16bit_shader_ops_supported: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct D3D12FeatureDataFeatureLevels {
    pub num_feature_levels: u32,
    pub p_feature_levels_requested: *const D3DFeatureLevel,
    pub max_supported_feature_level: D3DFeatureLevel,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct D3D12FeatureDataD3D12Options7 {
    pub mesh_shader_tier: D3D12MeshShaderTier,
    pub sampler_feedback_tier: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct D3D12HeapProperties {
    pub typ: D3D12HeapType,
    pub cpu_page_property: D3D12CpuPageProperty,
    pub memory_pool_preference: D3D12MemoryPool,
    pub creation_node_mask: u32,
    pub visible_node_mask: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct D3D12HeapDesc {
    pub size_in_bytes: u64,
    pub properties: D3D12HeapProperties,
    pub alignment: u64,
    pub flags: D3D12HeapFlags,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct D3D12MipRegion {
    pub width: u32,
    pub height: u32,
    pub depth: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct D3D12ResourceDesc {
    pub dimension: D3D12ResourceDimension,
    pub alignment: u64,
    pub width: u64,
    pub height: u32,
    pub depth_or_array_size: u16,
    pub mip_levels: u16,
    pub format: DxgiFormat,
    pub sample_desc: DxgiSampleDesc,
    pub layout: D3D12TextureLayout,
    pub flags: D3D12ResourceFlags,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct D3D12ResourceDesc1 {
    pub dimension: D3D12ResourceDimension,
    pub alignment: u64,
    pub width: u64,
    pub height: u32,
    pub depth_or_array_size: u16,
    pub mip_levels: u16,
    pub format: DxgiFormat,
    pub sample_desc: DxgiSampleDesc,
    pub layout: D3D12TextureLayout,
    pub flags: D3D12ResourceFlags,
    pub sampler_feedback_mip_region: D3D12MipRegion,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct D3D12ResourceTransitionBarrier {
    pub p_resource: *mut c_void,
    pub subresource: u32,
    pub state_before: D3D12ResourceStates,
    pub state_after: D3D12ResourceStates,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct D3D12ResourceAliasingBarrier {
    pub p_resource_before: *mut c_void,
    pub p_resource_after: *mut c_void,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct D3D12ResourceUavBarrier {
    pub p_resource: *mut c_void,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub union D3D12ResourceBarrierUnion {
    pub transition: D3D12ResourceTransitionBarrier,
    pub aliasing: D3D12ResourceAliasingBarrier,
    pub uav: D3D12ResourceUavBarrier,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct D3D12ResourceBarrier {
    pub typ: D3D12ResourceBarrierType,
    pub flags: D3D12ResourceBarrierFlags,
    pub data: D3D12ResourceBarrierUnion,
}

// ---------------------------------------------------------------------------
// Enhanced Barriers (ID3D12GraphicsCommandList7::Barrier)
// Verified against Windows SDK 10.0.26100.0 `d3d12.h`.
// ---------------------------------------------------------------------------
pub type D3D12BarrierLayout = u32;
pub const D3D12_BARRIER_LAYOUT_UNDEFINED: D3D12BarrierLayout = 0xffff_ffff;
pub const D3D12_BARRIER_LAYOUT_COMMON: D3D12BarrierLayout = 0;
pub const D3D12_BARRIER_LAYOUT_PRESENT: D3D12BarrierLayout = 0;
pub const D3D12_BARRIER_LAYOUT_GENERIC_READ: D3D12BarrierLayout = 1;
pub const D3D12_BARRIER_LAYOUT_RENDER_TARGET: D3D12BarrierLayout = 2;
pub const D3D12_BARRIER_LAYOUT_UNORDERED_ACCESS: D3D12BarrierLayout = 3;
pub const D3D12_BARRIER_LAYOUT_DEPTH_STENCIL_WRITE: D3D12BarrierLayout = 4;
pub const D3D12_BARRIER_LAYOUT_DEPTH_STENCIL_READ: D3D12BarrierLayout = 5;
pub const D3D12_BARRIER_LAYOUT_SHADER_RESOURCE: D3D12BarrierLayout = 6;
pub const D3D12_BARRIER_LAYOUT_COPY_SOURCE: D3D12BarrierLayout = 7;
pub const D3D12_BARRIER_LAYOUT_COPY_DEST: D3D12BarrierLayout = 8;
pub const D3D12_BARRIER_LAYOUT_RESOLVE_SOURCE: D3D12BarrierLayout = 9;
pub const D3D12_BARRIER_LAYOUT_RESOLVE_DEST: D3D12BarrierLayout = 10;
pub const D3D12_BARRIER_LAYOUT_SHADING_RATE_SOURCE: D3D12BarrierLayout = 11;
pub const D3D12_BARRIER_LAYOUT_VIDEO_DECODE_READ: D3D12BarrierLayout = 12;
pub const D3D12_BARRIER_LAYOUT_VIDEO_DECODE_WRITE: D3D12BarrierLayout = 13;
pub const D3D12_BARRIER_LAYOUT_VIDEO_PROCESS_READ: D3D12BarrierLayout = 14;
pub const D3D12_BARRIER_LAYOUT_VIDEO_PROCESS_WRITE: D3D12BarrierLayout = 15;
pub const D3D12_BARRIER_LAYOUT_VIDEO_ENCODE_READ: D3D12BarrierLayout = 16;
pub const D3D12_BARRIER_LAYOUT_VIDEO_ENCODE_WRITE: D3D12BarrierLayout = 17;
pub const D3D12_BARRIER_LAYOUT_DIRECT_QUEUE_COMMON: D3D12BarrierLayout = 18;
pub const D3D12_BARRIER_LAYOUT_DIRECT_QUEUE_GENERIC_READ: D3D12BarrierLayout = 19;
pub const D3D12_BARRIER_LAYOUT_DIRECT_QUEUE_UNORDERED_ACCESS: D3D12BarrierLayout = 20;
pub const D3D12_BARRIER_LAYOUT_DIRECT_QUEUE_SHADER_RESOURCE: D3D12BarrierLayout = 21;
pub const D3D12_BARRIER_LAYOUT_DIRECT_QUEUE_COPY_SOURCE: D3D12BarrierLayout = 22;
pub const D3D12_BARRIER_LAYOUT_DIRECT_QUEUE_COPY_DEST: D3D12BarrierLayout = 23;
pub const D3D12_BARRIER_LAYOUT_COMPUTE_QUEUE_COMMON: D3D12BarrierLayout = 24;
pub const D3D12_BARRIER_LAYOUT_COMPUTE_QUEUE_GENERIC_READ: D3D12BarrierLayout = 25;
pub const D3D12_BARRIER_LAYOUT_COMPUTE_QUEUE_UNORDERED_ACCESS: D3D12BarrierLayout = 26;
pub const D3D12_BARRIER_LAYOUT_COMPUTE_QUEUE_SHADER_RESOURCE: D3D12BarrierLayout = 27;
pub const D3D12_BARRIER_LAYOUT_COMPUTE_QUEUE_COPY_SOURCE: D3D12BarrierLayout = 28;
pub const D3D12_BARRIER_LAYOUT_COMPUTE_QUEUE_COPY_DEST: D3D12BarrierLayout = 29;
pub const D3D12_BARRIER_LAYOUT_VIDEO_QUEUE_COMMON: D3D12BarrierLayout = 30;

pub type D3D12BarrierSync = u32;
pub const D3D12_BARRIER_SYNC_NONE: D3D12BarrierSync = 0;
pub const D3D12_BARRIER_SYNC_ALL: D3D12BarrierSync = 0x1;
pub const D3D12_BARRIER_SYNC_DRAW: D3D12BarrierSync = 0x2;
pub const D3D12_BARRIER_SYNC_INDEX_INPUT: D3D12BarrierSync = 0x4;
pub const D3D12_BARRIER_SYNC_VERTEX_SHADING: D3D12BarrierSync = 0x8;
pub const D3D12_BARRIER_SYNC_PIXEL_SHADING: D3D12BarrierSync = 0x10;
pub const D3D12_BARRIER_SYNC_DEPTH_STENCIL: D3D12BarrierSync = 0x20;
pub const D3D12_BARRIER_SYNC_RENDER_TARGET: D3D12BarrierSync = 0x40;
pub const D3D12_BARRIER_SYNC_COMPUTE_SHADING: D3D12BarrierSync = 0x80;
pub const D3D12_BARRIER_SYNC_RAYTRACING: D3D12BarrierSync = 0x100;
pub const D3D12_BARRIER_SYNC_COPY: D3D12BarrierSync = 0x200;
pub const D3D12_BARRIER_SYNC_RESOLVE: D3D12BarrierSync = 0x400;
pub const D3D12_BARRIER_SYNC_EXECUTE_INDIRECT: D3D12BarrierSync = 0x800;
pub const D3D12_BARRIER_SYNC_PREDICATION: D3D12BarrierSync = 0x800;
pub const D3D12_BARRIER_SYNC_ALL_SHADING: D3D12BarrierSync = 0x1000;
pub const D3D12_BARRIER_SYNC_NON_PIXEL_SHADING: D3D12BarrierSync = 0x2000;
pub const D3D12_BARRIER_SYNC_EMIT_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO:
    D3D12BarrierSync = 0x4000;
pub const D3D12_BARRIER_SYNC_CLEAR_UNORDERED_ACCESS_VIEW: D3D12BarrierSync = 0x8000;
pub const D3D12_BARRIER_SYNC_VIDEO_DECODE: D3D12BarrierSync = 0x10_0000;
pub const D3D12_BARRIER_SYNC_VIDEO_PROCESS: D3D12BarrierSync = 0x20_0000;
pub const D3D12_BARRIER_SYNC_VIDEO_ENCODE: D3D12BarrierSync = 0x40_0000;
pub const D3D12_BARRIER_SYNC_BUILD_RAYTRACING_ACCELERATION_STRUCTURE:
    D3D12BarrierSync = 0x80_0000;
pub const D3D12_BARRIER_SYNC_COPY_RAYTRACING_ACCELERATION_STRUCTURE:
    D3D12BarrierSync = 0x100_0000;
pub const D3D12_BARRIER_SYNC_SPLIT: D3D12BarrierSync = 0x8000_0000;

pub type D3D12BarrierAccess = u32;
pub const D3D12_BARRIER_ACCESS_COMMON: D3D12BarrierAccess = 0;
pub const D3D12_BARRIER_ACCESS_VERTEX_BUFFER: D3D12BarrierAccess = 0x1;
pub const D3D12_BARRIER_ACCESS_CONSTANT_BUFFER: D3D12BarrierAccess = 0x2;
pub const D3D12_BARRIER_ACCESS_INDEX_BUFFER: D3D12BarrierAccess = 0x4;
pub const D3D12_BARRIER_ACCESS_RENDER_TARGET: D3D12BarrierAccess = 0x8;
pub const D3D12_BARRIER_ACCESS_UNORDERED_ACCESS: D3D12BarrierAccess = 0x10;
pub const D3D12_BARRIER_ACCESS_DEPTH_STENCIL_WRITE: D3D12BarrierAccess = 0x20;
pub const D3D12_BARRIER_ACCESS_DEPTH_STENCIL_READ: D3D12BarrierAccess = 0x40;
pub const D3D12_BARRIER_ACCESS_SHADER_RESOURCE: D3D12BarrierAccess = 0x80;
pub const D3D12_BARRIER_ACCESS_STREAM_OUTPUT: D3D12BarrierAccess = 0x100;
pub const D3D12_BARRIER_ACCESS_INDIRECT_ARGUMENT: D3D12BarrierAccess = 0x200;
pub const D3D12_BARRIER_ACCESS_PREDICATION: D3D12BarrierAccess = 0x200;
pub const D3D12_BARRIER_ACCESS_COPY_DEST: D3D12BarrierAccess = 0x400;
pub const D3D12_BARRIER_ACCESS_COPY_SOURCE: D3D12BarrierAccess = 0x800;
pub const D3D12_BARRIER_ACCESS_RESOLVE_DEST: D3D12BarrierAccess = 0x1000;
pub const D3D12_BARRIER_ACCESS_RESOLVE_SOURCE: D3D12BarrierAccess = 0x2000;
pub const D3D12_BARRIER_ACCESS_RAYTRACING_ACCELERATION_STRUCTURE_READ:
    D3D12BarrierAccess = 0x4000;
pub const D3D12_BARRIER_ACCESS_RAYTRACING_ACCELERATION_STRUCTURE_WRITE:
    D3D12BarrierAccess = 0x8000;
pub const D3D12_BARRIER_ACCESS_SHADING_RATE_SOURCE: D3D12BarrierAccess = 0x1_0000;
pub const D3D12_BARRIER_ACCESS_VIDEO_DECODE_READ: D3D12BarrierAccess = 0x2_0000;
pub const D3D12_BARRIER_ACCESS_VIDEO_DECODE_WRITE: D3D12BarrierAccess = 0x4_0000;
pub const D3D12_BARRIER_ACCESS_VIDEO_PROCESS_READ: D3D12BarrierAccess = 0x8_0000;
pub const D3D12_BARRIER_ACCESS_VIDEO_PROCESS_WRITE: D3D12BarrierAccess = 0x10_0000;
pub const D3D12_BARRIER_ACCESS_VIDEO_ENCODE_READ: D3D12BarrierAccess = 0x20_0000;
pub const D3D12_BARRIER_ACCESS_VIDEO_ENCODE_WRITE: D3D12BarrierAccess = 0x40_0000;
pub const D3D12_BARRIER_ACCESS_NO_ACCESS: D3D12BarrierAccess = 0x8000_0000;

pub type D3D12BarrierType = u32;
pub const D3D12_BARRIER_TYPE_GLOBAL: D3D12BarrierType = 0;
pub const D3D12_BARRIER_TYPE_TEXTURE: D3D12BarrierType = 1;
pub const D3D12_BARRIER_TYPE_BUFFER: D3D12BarrierType = 2;

pub type D3D12TextureBarrierFlags = u32;
pub const D3D12_TEXTURE_BARRIER_FLAG_NONE: D3D12TextureBarrierFlags = 0;
pub const D3D12_TEXTURE_BARRIER_FLAG_DISCARD: D3D12TextureBarrierFlags = 0x1;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct D3D12BarrierSubresourceRange {
    pub index_or_first_mip_level: u32,
    pub num_mip_levels: u32,
    pub first_array_slice: u32,
    pub num_array_slices: u32,
    pub first_plane: u32,
    pub num_planes: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct D3D12GlobalBarrier {
    pub sync_before: D3D12BarrierSync,
    pub sync_after: D3D12BarrierSync,
    pub access_before: D3D12BarrierAccess,
    pub access_after: D3D12BarrierAccess,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct D3D12TextureBarrier {
    pub sync_before: D3D12BarrierSync,
    pub sync_after: D3D12BarrierSync,
    pub access_before: D3D12BarrierAccess,
    pub access_after: D3D12BarrierAccess,
    pub layout_before: D3D12BarrierLayout,
    pub layout_after: D3D12BarrierLayout,
    pub p_resource: *mut c_void,
    pub subresources: D3D12BarrierSubresourceRange,
    pub flags: D3D12TextureBarrierFlags,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct D3D12BufferBarrier {
    pub sync_before: D3D12BarrierSync,
    pub sync_after: D3D12BarrierSync,
    pub access_before: D3D12BarrierAccess,
    pub access_after: D3D12BarrierAccess,
    pub p_resource: *mut c_void,
    pub offset: u64,
    pub size: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub union D3D12BarrierGroupUnion {
    pub p_global_barriers: *const D3D12GlobalBarrier,
    pub p_texture_barriers: *const D3D12TextureBarrier,
    pub p_buffer_barriers: *const D3D12BufferBarrier,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct D3D12BarrierGroup {
    pub typ: D3D12BarrierType,
    pub num_barriers: u32,
    pub barriers: D3D12BarrierGroupUnion,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct D3D12DescriptorHeapDesc {
    pub typ: D3D12DescriptorHeapType,
    pub num_descriptors: u32,
    pub flags: D3D12DescriptorHeapFlags,
    pub node_mask: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct D3D12IndirectArgVertexBuffer {
    pub slot: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct D3D12IndirectArgConstant {
    pub root_parameter_index: u32,
    pub dest_offset_in_32bit_values: u32,
    pub num_32bit_values_to_set: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct D3D12IndirectArgRootDescriptor {
    pub root_parameter_index: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct D3D12IndirectArgIncrementingConstant {
    pub root_parameter_index: u32,
    pub dest_offset_in_32bit_values: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub union D3D12IndirectArgumentDescUnion {
    pub vertex_buffer: D3D12IndirectArgVertexBuffer,
    pub constant: D3D12IndirectArgConstant,
    pub constant_buffer_view: D3D12IndirectArgRootDescriptor,
    pub shader_resource_view: D3D12IndirectArgRootDescriptor,
    pub unordered_access_view: D3D12IndirectArgRootDescriptor,
    pub incrementing_constant: D3D12IndirectArgIncrementingConstant,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct D3D12IndirectArgumentDesc {
    pub typ: D3D12IndirectArgumentType,
    pub data: D3D12IndirectArgumentDescUnion,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct D3D12CommandSignatureDesc {
    pub byte_stride: u32,
    pub num_argument_descs: u32,
    pub p_argument_descs: *const D3D12IndirectArgumentDesc,
    pub node_mask: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct D3D12Range {
    pub begin: usize,
    pub end: usize,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct D3D12DescriptorRange {
    pub range_type: D3D12DescriptorRangeType,
    pub num_descriptors: u32,
    pub base_shader_register: u32,
    pub register_space: u32,
    pub offset_in_descriptors_from_table_start: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct D3D12DescriptorRange1 {
    pub range_type: D3D12DescriptorRangeType,
    pub num_descriptors: u32,
    pub base_shader_register: u32,
    pub register_space: u32,
    pub flags: D3D12DescriptorRangeFlags,
    pub offset_in_descriptors_from_table_start: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct D3D12RootDescriptorTable {
    pub num_descriptor_ranges: u32,
    pub p_descriptor_ranges: *const D3D12DescriptorRange,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct D3D12RootDescriptor {
    pub shader_register: u32,
    pub register_space: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub union D3D12RootParameterUnion {
    pub descriptor_table: D3D12RootDescriptorTable,
    pub constants: D3D12RootConstants,
    pub descriptor: D3D12RootDescriptor,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct D3D12RootParameter {
    pub parameter_type: D3D12RootParameterType,
    pub data: D3D12RootParameterUnion,
    pub shader_visibility: D3D12ShaderVisibility,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct D3D12RootSignatureDesc {
    pub num_parameters: u32,
    pub p_parameters: *const D3D12RootParameter,
    pub num_static_samplers: u32,
    pub p_static_samplers: *const c_void,
    pub flags: D3D12RootSignatureFlags,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct D3D12RootDescriptor1 {
    pub shader_register: u32,
    pub register_space: u32,
    pub flags: D3D12RootDescriptorFlags,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct D3D12RootConstants {
    pub shader_register: u32,
    pub register_space: u32,
    pub num_32bit_values: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct D3D12RootDescriptorTable1 {
    pub num_descriptor_ranges: u32,
    pub p_descriptor_ranges: *const c_void,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub union D3D12RootParameter1Union {
    pub descriptor_table: D3D12RootDescriptorTable1,
    pub constants: D3D12RootConstants,
    pub descriptor: D3D12RootDescriptor1,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct D3D12RootParameter1 {
    pub parameter_type: D3D12RootParameterType,
    pub data: D3D12RootParameter1Union,
    pub shader_visibility: D3D12ShaderVisibility,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct D3D12StaticSamplerDesc {
    pub filter: u32,
    pub address_u: u32,
    pub address_v: u32,
    pub address_w: u32,
    pub mip_lod_bias: f32,
    pub max_anisotropy: u32,
    pub comparison_func: D3D12ComparisonFunc,
    pub border_color: u32,
    pub min_lod: f32,
    pub max_lod: f32,
    pub shader_register: u32,
    pub register_space: u32,
    pub shader_visibility: D3D12ShaderVisibility,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct D3D12RootSignatureDesc1 {
    pub num_parameters: u32,
    pub p_parameters: *const D3D12RootParameter1,
    pub num_static_samplers: u32,
    pub p_static_samplers: *const D3D12StaticSamplerDesc,
    pub flags: D3D12RootSignatureFlags,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub union D3D12VersionedRootSignatureDescUnion {
    pub desc_1_0: D3D12RootSignatureDesc,
    pub desc_1_1: D3D12RootSignatureDesc1,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct D3D12VersionedRootSignatureDesc {
    pub version: D3DRootSignatureVersion,
    pub desc: D3D12VersionedRootSignatureDescUnion,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct D3D12ComputePipelineStateDesc {
    pub p_root_signature: *mut c_void,
    pub cs: D3D12ShaderBytecode,
    pub node_mask: u32,
    pub cached_pso: D3D12CachedPipelineState,
    pub flags: D3D12PipelineStateFlags,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct D3D12RasterizerDesc {
    pub fill_mode: D3D12FillMode,
    pub cull_mode: D3D12CullMode,
    pub front_counter_clockwise: i32,
    pub depth_bias: i32,
    pub depth_bias_clamp: f32,
    pub slope_scaled_depth_bias: f32,
    pub depth_clip_enable: i32,
    pub multisample_enable: i32,
    pub antialiased_line_enable: i32,
    pub forced_sample_count: u32,
    pub conservative_raster: D3D12ConservativeRasterizationMode,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct D3D12RenderTargetBlendDesc {
    pub blend_enable: i32,
    pub logic_op_enable: i32,
    pub src_blend: D3D12Blend,
    pub dest_blend: D3D12Blend,
    pub blend_op: D3D12BlendOp,
    pub src_blend_alpha: D3D12Blend,
    pub dest_blend_alpha: D3D12Blend,
    pub blend_op_alpha: D3D12BlendOp,
    pub logic_op: D3D12LogicOp,
    pub render_target_write_mask: u8,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct D3D12BlendDesc {
    pub alpha_to_coverage_enable: i32,
    pub independent_blend_enable: i32,
    pub render_target: [D3D12RenderTargetBlendDesc; 8],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct D3D12DepthStencilOpDesc {
    pub stencil_fail_op: D3D12StencilOp,
    pub stencil_depth_fail_op: D3D12StencilOp,
    pub stencil_pass_op: D3D12StencilOp,
    pub stencil_func: D3D12ComparisonFunc,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct D3D12DepthStencilDesc {
    pub depth_enable: i32,
    pub depth_write_mask: D3D12DepthWriteMask,
    pub depth_func: D3D12ComparisonFunc,
    pub stencil_enable: i32,
    pub stencil_read_mask: u8,
    pub stencil_write_mask: u8,
    pub front_face: D3D12DepthStencilOpDesc,
    pub back_face: D3D12DepthStencilOpDesc,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct D3D12RtFormatArray {
    pub rt_formats: [DxgiFormat; 8],
    pub num_render_targets: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DxgiSampleDesc {
    pub count: u32,
    pub quality: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct DxgiAdapterDesc {
    pub description: [u16; 128],
    pub vendor_id: u32,
    pub device_id: u32,
    pub sub_sys_id: u32,
    pub revision: u32,
    pub dedicated_video_memory: usize,
    pub dedicated_system_memory: usize,
    pub shared_system_memory: usize,
    pub adapter_luid: Luid,
}

impl Default for DxgiAdapterDesc {
    fn default() -> Self {
        Self {
            description: [0u16; 128],
            vendor_id: 0,
            device_id: 0,
            sub_sys_id: 0,
            revision: 0,
            dedicated_video_memory: 0,
            dedicated_system_memory: 0,
            shared_system_memory: 0,
            adapter_luid: Luid::default(),
        }
    }
}

impl DxgiAdapterDesc {
    /// Decodes the NUL-terminated UTF-16 `Description` field to UTF-8.
    pub fn description_string(&self) -> String {
        let len = self
            .description
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(self.description.len());
        String::from_utf16_lossy(&self.description[..len])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::mem::{offset_of, size_of};

    #[test]
    fn abi_struct_sizes() {
        assert_eq!(size_of::<Luid>(), 8);
        assert_eq!(size_of::<D3D12GpuDescriptorHandle>(), 8);
        assert_eq!(
            size_of::<D3D12PipelineStateStreamDesc>(),
            size_of::<usize>() * 2
        );
        assert_eq!(size_of::<D3D12CommandQueueDesc>(), 16);
        assert_eq!(size_of::<D3D12IndexBufferView>(), 16);
        assert_eq!(size_of::<D3D12VertexBufferView>(), 16);
        assert_eq!(size_of::<D3D12Rect>(), 16);
        assert_eq!(size_of::<D3D12FeatureDataD3D12Options4>(), 12);
        assert_eq!(size_of::<D3D12FeatureDataFeatureLevels>(), 24);
        assert_eq!(offset_of!(D3D12FeatureDataFeatureLevels, p_feature_levels_requested), 8);
        assert_eq!(offset_of!(D3D12FeatureDataFeatureLevels, max_supported_feature_level), 16);
        assert_eq!(size_of::<D3D12FeatureDataD3D12Options7>(), 8);
        assert_eq!(size_of::<D3D12HeapProperties>(), 20);
        assert_eq!(size_of::<D3D12HeapDesc>(), 48);
        assert_eq!(offset_of!(D3D12HeapDesc, properties), 8);
        assert_eq!(offset_of!(D3D12HeapDesc, alignment), 32);
        assert_eq!(offset_of!(D3D12HeapDesc, flags), 40);
        assert_eq!(size_of::<D3D12MipRegion>(), 12);
        assert_eq!(size_of::<D3D12ResourceDesc>(), 56);
        assert_eq!(offset_of!(D3D12ResourceDesc, width), 16);
        assert_eq!(offset_of!(D3D12ResourceDesc, format), 32);
        assert_eq!(offset_of!(D3D12ResourceDesc, sample_desc), 36);
        assert_eq!(offset_of!(D3D12ResourceDesc, layout), 44);
        assert_eq!(offset_of!(D3D12ResourceDesc, flags), 48);
        assert_eq!(size_of::<D3D12ResourceDesc1>(), 64);
        assert_eq!(offset_of!(D3D12ResourceDesc1, sampler_feedback_mip_region), 52);
        assert_eq!(size_of::<D3D12ResourceTransitionBarrier>(), 24);
        assert_eq!(size_of::<D3D12ResourceAliasingBarrier>(), 16);
        assert_eq!(size_of::<D3D12ResourceUavBarrier>(), 8);
        assert_eq!(size_of::<D3D12ResourceBarrier>(), 32);
        assert_eq!(offset_of!(D3D12ResourceBarrier, data), 8);
        assert_eq!(size_of::<D3D12BarrierSubresourceRange>(), 24);
        assert_eq!(size_of::<D3D12GlobalBarrier>(), 16);
        assert_eq!(offset_of!(D3D12GlobalBarrier, access_after), 12);
        assert_eq!(size_of::<D3D12TextureBarrier>(), 64);
        assert_eq!(offset_of!(D3D12TextureBarrier, p_resource), 24);
        assert_eq!(offset_of!(D3D12TextureBarrier, subresources), 32);
        assert_eq!(offset_of!(D3D12TextureBarrier, flags), 56);
        assert_eq!(size_of::<D3D12BufferBarrier>(), 40);
        assert_eq!(offset_of!(D3D12BufferBarrier, p_resource), 16);
        assert_eq!(offset_of!(D3D12BufferBarrier, offset), 24);
        assert_eq!(offset_of!(D3D12BufferBarrier, size), 32);
        assert_eq!(size_of::<D3D12BarrierGroupUnion>(), 8);
        assert_eq!(size_of::<D3D12BarrierGroup>(), 16);
        assert_eq!(offset_of!(D3D12BarrierGroup, barriers), 8);
        assert_eq!(D3D12_BARRIER_TYPE_GLOBAL, 0);
        assert_eq!(D3D12_BARRIER_TYPE_TEXTURE, 1);
        assert_eq!(D3D12_BARRIER_TYPE_BUFFER, 2);
        assert_eq!(D3D12_BARRIER_ACCESS_UNORDERED_ACCESS, 0x10);
        assert_eq!(D3D12_BARRIER_ACCESS_NO_ACCESS, 0x8000_0000);
        assert_eq!(D3D12_BARRIER_SYNC_ALL, 0x1);
        assert_eq!(D3D12_BARRIER_LAYOUT_UNDEFINED, 0xffff_ffff);
        assert_eq!(size_of::<D3D12DescriptorHeapDesc>(), 16);
        assert_eq!(size_of::<D3D12IndirectArgumentDesc>(), 16);
        assert_eq!(offset_of!(D3D12IndirectArgumentDesc, data), 4);
        assert_eq!(size_of::<D3D12CommandSignatureDesc>(), 24);
        assert_eq!(offset_of!(D3D12CommandSignatureDesc, p_argument_descs), 8);
        assert_eq!(offset_of!(D3D12CommandSignatureDesc, node_mask), 16);
        assert_eq!(size_of::<D3D12Range>(), 16);
        assert_eq!(size_of::<D3D12DescriptorRange>(), 20);
        assert_eq!(size_of::<D3D12DescriptorRange1>(), 24);
        assert_eq!(size_of::<D3D12RootDescriptorTable>(), 16);
        assert_eq!(size_of::<D3D12RootDescriptor>(), 8);
        assert_eq!(size_of::<D3D12RootParameter>(), 32);
        assert_eq!(offset_of!(D3D12RootParameter, data), 8);
        assert_eq!(offset_of!(D3D12RootParameter, shader_visibility), 24);
        assert_eq!(size_of::<D3D12RootSignatureDesc>(), 40);
        assert_eq!(size_of::<D3D12RootDescriptor1>(), 12);
        assert_eq!(size_of::<D3D12RootConstants>(), 12);
        assert_eq!(size_of::<D3D12RootDescriptorTable1>(), 16);
        assert_eq!(size_of::<D3D12RootParameter1>(), 32);
        assert_eq!(size_of::<D3D12StaticSamplerDesc>(), 52);
        assert_eq!(offset_of!(D3D12StaticSamplerDesc, shader_visibility), 48);
        assert_eq!(D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH_RAYS, 9);
        assert_eq!(D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH_MESH, 10);
        assert_eq!(D3D12_INDIRECT_ARGUMENT_TYPE_INCREMENTING_CONSTANT, 11);
        assert_eq!(D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT, 0x1);
        assert_eq!(D3D12_ROOT_SIGNATURE_FLAG_DENY_DOMAIN_SHADER_ROOT_ACCESS, 0x8);
        assert_eq!(D3D12_ROOT_SIGNATURE_FLAG_DENY_GEOMETRY_SHADER_ROOT_ACCESS, 0x10);
        assert_eq!(D3D12_ROOT_SIGNATURE_FLAG_DENY_PIXEL_SHADER_ROOT_ACCESS, 0x20);
        assert_eq!(D3D12_ROOT_SIGNATURE_FLAG_ALLOW_STREAM_OUTPUT, 0x40);
        assert_eq!(D3D12_ROOT_SIGNATURE_FLAG_DENY_AMPLIFICATION_SHADER_ROOT_ACCESS, 0x100);
        assert_eq!(D3D12_ROOT_SIGNATURE_FLAG_DENY_MESH_SHADER_ROOT_ACCESS, 0x200);
        assert_eq!(offset_of!(D3D12RootParameter1, data), 8);
        assert_eq!(offset_of!(D3D12RootParameter1, shader_visibility), 24);
        assert_eq!(size_of::<D3D12RootSignatureDesc1>(), 40);
        assert_eq!(size_of::<D3D12VersionedRootSignatureDesc>(), 48);
        assert_eq!(offset_of!(D3D12VersionedRootSignatureDesc, desc), 8);
        assert_eq!(size_of::<D3D12ComputePipelineStateDesc>(), 56);
        assert_eq!(offset_of!(D3D12ComputePipelineStateDesc, cs), 8);
        assert_eq!(offset_of!(D3D12ComputePipelineStateDesc, node_mask), 24);
        assert_eq!(offset_of!(D3D12ComputePipelineStateDesc, cached_pso), 32);
        assert_eq!(offset_of!(D3D12ComputePipelineStateDesc, flags), 48);
        assert_eq!(size_of::<D3D12RasterizerDesc>(), 44);
        assert_eq!(size_of::<D3D12RenderTargetBlendDesc>(), 40);
        assert_eq!(size_of::<D3D12BlendDesc>(), 328);
        assert_eq!(size_of::<D3D12DepthStencilOpDesc>(), 16);
        assert_eq!(size_of::<D3D12DepthStencilDesc>(), 52);
        assert_eq!(offset_of!(D3D12DepthStencilDesc, front_face), 20);
        assert_eq!(offset_of!(D3D12DepthStencilDesc, back_face), 36);
        assert_eq!(size_of::<D3D12RtFormatArray>(), 36);
        assert_eq!(size_of::<DxgiSampleDesc>(), 8);
        assert_eq!(size_of::<D3D12Message>(), 32);
        assert_eq!(offset_of!(D3D12Message, category), 0);
        assert_eq!(offset_of!(D3D12Message, severity), 4);
        assert_eq!(offset_of!(D3D12Message, id), 8);
        assert_eq!(offset_of!(D3D12Message, p_description), 16);
        assert_eq!(offset_of!(D3D12Message, description_byte_length), 24);
        assert_eq!(D3D12_MESSAGE_SEVERITY_CORRUPTION, 0);
        assert_eq!(D3D12_MESSAGE_SEVERITY_ERROR, 1);
        assert_eq!(D3D12_MESSAGE_SEVERITY_WARNING, 2);
        assert_eq!(D3D12_MESSAGE_SEVERITY_INFO, 3);
        assert_eq!(D3D12_MESSAGE_SEVERITY_MESSAGE, 4);
        assert_eq!(size_of::<DxgiRational>(), 8);
        assert_eq!(size_of::<DXGI_SWAP_CHAIN_DESC1>(), 48);
        assert_eq!(offset_of!(DXGI_SWAP_CHAIN_DESC1, width), 0);
        assert_eq!(offset_of!(DXGI_SWAP_CHAIN_DESC1, height), 4);
        assert_eq!(offset_of!(DXGI_SWAP_CHAIN_DESC1, format), 8);
        assert_eq!(offset_of!(DXGI_SWAP_CHAIN_DESC1, stereo), 12);
        assert_eq!(offset_of!(DXGI_SWAP_CHAIN_DESC1, sample_desc), 16);
        assert_eq!(offset_of!(DXGI_SWAP_CHAIN_DESC1, buffer_usage), 24);
        assert_eq!(offset_of!(DXGI_SWAP_CHAIN_DESC1, buffer_count), 28);
        assert_eq!(offset_of!(DXGI_SWAP_CHAIN_DESC1, scaling), 32);
        assert_eq!(offset_of!(DXGI_SWAP_CHAIN_DESC1, swap_effect), 36);
        assert_eq!(offset_of!(DXGI_SWAP_CHAIN_DESC1, alpha_mode), 40);
        assert_eq!(offset_of!(DXGI_SWAP_CHAIN_DESC1, flags), 44);
        assert_eq!(size_of::<DXGI_SWAP_CHAIN_FULLSCREEN_DESC>(), 20);
        assert_eq!(offset_of!(DXGI_SWAP_CHAIN_FULLSCREEN_DESC, refresh_rate), 0);
        assert_eq!(
            offset_of!(DXGI_SWAP_CHAIN_FULLSCREEN_DESC, scanline_ordering),
            8
        );
        assert_eq!(offset_of!(DXGI_SWAP_CHAIN_FULLSCREEN_DESC, scaling), 12);
        assert_eq!(offset_of!(DXGI_SWAP_CHAIN_FULLSCREEN_DESC, windowed), 16);
        assert_eq!(DXGI_USAGE_RENDER_TARGET_OUTPUT, 0x20);
        assert_eq!(DXGI_SWAP_EFFECT_FLIP_DISCARD, 4);
        assert_eq!(DXGI_SCALING_STRETCH, 0);
        assert_eq!(DXGI_ALPHA_MODE_UNSPECIFIED, 0);
        assert_eq!(size_of::<DxgiAdapterDesc>(), 304);
        assert_eq!(offset_of!(DxgiAdapterDesc, vendor_id), 256);
        assert_eq!(offset_of!(DxgiAdapterDesc, dedicated_video_memory), 272);
        assert_eq!(offset_of!(DxgiAdapterDesc, adapter_luid), 296);
        assert_eq!(
            Luid {
                low_part: 0x5566_7788,
                high_part: 0x1122_3344
            }
            .pack_u64(),
            0x1122_3344_5566_7788
        );
    }
}
