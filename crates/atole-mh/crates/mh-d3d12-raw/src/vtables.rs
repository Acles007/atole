//! Exact `#[repr(C)]` COM vtable definitions for D3D12 interfaces (MSVC x64 ABI).
//!
//! Slot indices are verified against:
//! - Windows SDK `10.0.26100.0` (`d3d12.h`, `d3dcommon.h`)
//! - `refs/mesh-hybrid-cpp/src/proxy/proxy.cpp` (`DevSlot`, `ClSlot`, `PlSlot`)
//!
//! Note on MSVC x64 C++ ABI: overloaded methods returning structs by value
//! (`GetResourceAllocationInfo`, `GetCustomHeapProperties`, `GetAdapterLuid`)
//! occupy ONE vtable slot each (not two).

use core::ffi::c_void;
use windows_sys::core::{GUID, HRESULT};

use crate::com::ComInterface;
use crate::types::{
    D3D12BackgroundProcessingMode, D3D12BarrierGroup, D3D12CommandListFlags, D3D12CommandListType,
    D3D12CommandQueueDesc, D3D12CommandSignatureDesc, D3D12CpuDescriptorHandle,
    D3D12DescriptorHeapDesc, D3D12DescriptorHeapType, D3D12Feature, D3D12FenceFlags,
    D3D12GpuDescriptorHandle, D3D12GpuVirtualAddress, D3D12HeapDesc, D3D12HeapFlags,
    D3D12HeapProperties, D3D12IndexBufferView, D3D12MeasurementsAction, D3D12Message,
    D3D12PipelineStateStreamDesc, D3D12PrimitiveTopology, D3D12QueryHeapDesc, D3D12QueryType,
    D3D12Range, D3D12Rect, D3D12ResourceDesc, D3D12ResourceDesc1, D3D12ResourceStates,
    D3D12VertexBufferView, D3D12VersionedRootSignatureDesc, D3DFeatureLevel,
    D3DRootSignatureVersion, DxgiAdapterDesc, DxgiSwapChainDesc1, DxgiSwapChainFullscreenDesc,
    Luid,
};

// ---------------------------------------------------------------------------
// Opaque COM object wrappers (each starts with a pointer to its vtable)
// ---------------------------------------------------------------------------
macro_rules! com_iface {
    ($name:ident, $vtbl:ident) => {
        #[repr(C)]
        pub struct $name {
            pub vtbl: *const $vtbl,
        }
        // SAFETY: `$name` is `#[repr(C)]` with a leading pointer to `$vtbl`, which starts with `IUnknownVtbl`.
        unsafe impl ComInterface for $name {}
    };
}

com_iface!(IUnknown, IUnknownVtbl);
com_iface!(ID3DBlob, ID3DBlobVtbl);
com_iface!(ID3D12Debug, ID3D12DebugVtbl);
com_iface!(ID3D12InfoQueue, ID3D12InfoQueueVtbl);
com_iface!(ID3D12Object, ID3D12ObjectVtbl);
com_iface!(ID3D12DeviceChild, ID3D12DeviceChildVtbl);
com_iface!(ID3D12Pageable, ID3D12PageableVtbl);
com_iface!(ID3D12RootSignature, ID3D12RootSignatureVtbl);
com_iface!(ID3D12PipelineState, ID3D12PipelineStateVtbl);
com_iface!(ID3D12Resource, ID3D12ResourceVtbl);
com_iface!(ID3D12Heap, ID3D12HeapVtbl);
com_iface!(ID3D12DescriptorHeap, ID3D12DescriptorHeapVtbl);
com_iface!(ID3D12CommandSignature, ID3D12CommandSignatureVtbl);
com_iface!(ID3D12CommandAllocator, ID3D12CommandAllocatorVtbl);
com_iface!(ID3D12Fence, ID3D12FenceVtbl);
com_iface!(ID3D12QueryHeap, ID3D12PageableVtbl);
com_iface!(
    ID3D12VersionedRootSignatureDeserializer,
    ID3D12VersionedRootSignatureDeserializerVtbl
);
com_iface!(ID3D12Device, ID3D12DeviceVtbl);
com_iface!(ID3D12Device1, ID3D12Device1Vtbl);
com_iface!(ID3D12Device2, ID3D12Device2Vtbl);
com_iface!(ID3D12Device3, ID3D12Device3Vtbl);
com_iface!(ID3D12Device4, ID3D12Device4Vtbl);
com_iface!(ID3D12Device5, ID3D12Device5Vtbl);
com_iface!(ID3D12Device6, ID3D12Device6Vtbl);
com_iface!(ID3D12Device7, ID3D12Device7Vtbl);
com_iface!(ID3D12Device8, ID3D12Device8Vtbl);
com_iface!(ID3D12Device9, ID3D12Device9Vtbl);
com_iface!(ID3D12CommandList, ID3D12CommandListVtbl);
com_iface!(ID3D12GraphicsCommandList, ID3D12GraphicsCommandListVtbl);
com_iface!(ID3D12GraphicsCommandList1, ID3D12GraphicsCommandList1Vtbl);
com_iface!(ID3D12GraphicsCommandList2, ID3D12GraphicsCommandList2Vtbl);
com_iface!(ID3D12GraphicsCommandList3, ID3D12GraphicsCommandList3Vtbl);
com_iface!(ID3D12GraphicsCommandList4, ID3D12GraphicsCommandList4Vtbl);
com_iface!(ID3D12GraphicsCommandList5, ID3D12GraphicsCommandList5Vtbl);
com_iface!(ID3D12GraphicsCommandList6, ID3D12GraphicsCommandList6Vtbl);
com_iface!(ID3D12GraphicsCommandList7, ID3D12GraphicsCommandList7Vtbl);
com_iface!(ID3D12CommandQueue, ID3D12CommandQueueVtbl);
com_iface!(ID3D12PipelineLibrary, ID3D12PipelineLibraryVtbl);
com_iface!(ID3D12PipelineLibrary1, ID3D12PipelineLibrary1Vtbl);
com_iface!(ID3D12DeviceFactory, ID3D12DeviceFactoryVtbl);
com_iface!(ID3D12SDKConfiguration, ID3D12SDKConfigurationVtbl);
com_iface!(ID3D12SDKConfiguration1, ID3D12SDKConfiguration1Vtbl);
com_iface!(IDXGIObject, IDXGIObjectVtbl);
com_iface!(IDXGIAdapter, IDXGIAdapterVtbl);
com_iface!(IDXGIAdapter1, IDXGIAdapter1Vtbl);
com_iface!(IDXGIFactory, IDXGIFactoryVtbl);
com_iface!(IDXGIFactory1, IDXGIFactory1Vtbl);
com_iface!(IDXGIFactory2, IDXGIFactory2Vtbl);
com_iface!(IDXGIFactory3, IDXGIFactory3Vtbl);
com_iface!(IDXGIFactory4, IDXGIFactory4Vtbl);

// Generic opaque vtable slot placeholder for methods not yet typed directly.
pub type OpaqueSlot = unsafe extern "system" fn(*mut c_void);

// ---------------------------------------------------------------------------
// IUnknown (3 slots) & ID3DBlob (5 slots)
// ---------------------------------------------------------------------------
#[repr(C)]
pub struct IUnknownVtbl {
    pub query_interface:
        unsafe extern "system" fn(this: *mut IUnknown, riid: *const GUID, ppv: *mut *mut c_void) -> HRESULT,
    pub add_ref: unsafe extern "system" fn(this: *mut IUnknown) -> u32,
    pub release: unsafe extern "system" fn(this: *mut IUnknown) -> u32,
}

#[repr(C)]
pub struct ID3DBlobVtbl {
    pub base: IUnknownVtbl,
    pub get_buffer_pointer: unsafe extern "system" fn(this: *mut ID3DBlob) -> *mut c_void,
    pub get_buffer_size: unsafe extern "system" fn(this: *mut ID3DBlob) -> usize,
}

// ---------------------------------------------------------------------------
// ID3D12Debug (4) & ID3D12InfoQueue (38) (`d3d12sdklayers.h`)
// ---------------------------------------------------------------------------
#[repr(C)]
pub struct ID3D12DebugVtbl {
    pub base: IUnknownVtbl, // 0..2
    pub enable_debug_layer: unsafe extern "system" fn(this: *mut ID3D12Debug), // 3
}

#[repr(C)]
pub struct ID3D12InfoQueueVtbl {
    pub base: IUnknownVtbl, // 0..2
    pub set_message_count_limit: OpaqueSlot, // 3
    pub clear_stored_messages: unsafe extern "system" fn(this: *mut ID3D12InfoQueue), // 4
    pub get_message: unsafe extern "system" fn(
        this: *mut ID3D12InfoQueue,
        message_index: u64,
        p_message: *mut D3D12Message,
        p_message_byte_length: *mut usize,
    ) -> HRESULT, // 5
    pub get_num_messages_allowed_by_storage_filter:
        unsafe extern "system" fn(this: *mut ID3D12InfoQueue) -> u64, // 6
    pub get_num_messages_denied_by_storage_filter:
        unsafe extern "system" fn(this: *mut ID3D12InfoQueue) -> u64, // 7
    pub get_num_stored_messages: unsafe extern "system" fn(this: *mut ID3D12InfoQueue) -> u64, // 8
    pub get_num_stored_messages_allowed_by_retrieval_filter:
        unsafe extern "system" fn(this: *mut ID3D12InfoQueue) -> u64, // 9
    pub get_num_messages_discarded_by_message_count_limit:
        unsafe extern "system" fn(this: *mut ID3D12InfoQueue) -> u64, // 10
    pub get_message_count_limit: unsafe extern "system" fn(this: *mut ID3D12InfoQueue) -> u64, // 11
    pub add_storage_filter_entries: OpaqueSlot, // 12
    pub get_storage_filter: OpaqueSlot, // 13
    pub clear_storage_filter: OpaqueSlot, // 14
    pub push_empty_storage_filter: OpaqueSlot, // 15
    pub push_copy_of_storage_filter: OpaqueSlot, // 16
    pub push_storage_filter: OpaqueSlot, // 17
    pub pop_storage_filter: OpaqueSlot, // 18
    pub get_storage_filter_stack_size: OpaqueSlot, // 19
    pub add_retrieval_filter_entries: OpaqueSlot, // 20
    pub get_retrieval_filter: OpaqueSlot, // 21
    pub clear_retrieval_filter: OpaqueSlot, // 22
    pub push_empty_retrieval_filter: OpaqueSlot, // 23
    pub push_copy_of_retrieval_filter: OpaqueSlot, // 24
    pub push_retrieval_filter: OpaqueSlot, // 25
    pub pop_retrieval_filter: OpaqueSlot, // 26
    pub get_retrieval_filter_stack_size: OpaqueSlot, // 27
    pub add_message: OpaqueSlot, // 28
    pub add_application_message: OpaqueSlot, // 29
    pub set_break_on_category: OpaqueSlot, // 30
    pub set_break_on_severity: OpaqueSlot, // 31
    pub set_break_on_id: OpaqueSlot, // 32
    pub get_break_on_category: OpaqueSlot, // 33
    pub get_break_on_severity: OpaqueSlot, // 34
    pub get_break_on_id: OpaqueSlot, // 35
    pub set_mute_debug_output: OpaqueSlot, // 36
    pub get_mute_debug_output: OpaqueSlot, // 37
}

// ---------------------------------------------------------------------------
// ID3D12Object (7), ID3D12DeviceChild (8), ID3D12Pageable (8)
// ---------------------------------------------------------------------------
#[repr(C)]
pub struct ID3D12ObjectVtbl {
    pub base: IUnknownVtbl,
    pub get_private_data: unsafe extern "system" fn(
        this: *mut c_void,
        guid: *const GUID,
        p_data_size: *mut u32,
        p_data: *mut c_void,
    ) -> HRESULT,
    pub set_private_data: unsafe extern "system" fn(
        this: *mut c_void,
        guid: *const GUID,
        data_size: u32,
        p_data: *const c_void,
    ) -> HRESULT,
    pub set_private_data_interface: unsafe extern "system" fn(
        this: *mut c_void,
        guid: *const GUID,
        p_data: *const IUnknown,
    ) -> HRESULT,
    pub set_name: unsafe extern "system" fn(this: *mut c_void, name: *const u16) -> HRESULT,
}

#[repr(C)]
pub struct ID3D12DeviceChildVtbl {
    pub base: ID3D12ObjectVtbl,
    pub get_device: unsafe extern "system" fn(
        this: *mut c_void,
        riid: *const GUID,
        ppv_device: *mut *mut c_void,
    ) -> HRESULT,
}

#[repr(C)]
pub struct ID3D12PageableVtbl {
    pub base: ID3D12DeviceChildVtbl,
}

#[repr(C)]
pub struct ID3D12RootSignatureVtbl {
    pub base: ID3D12DeviceChildVtbl, // 0..7
}

#[repr(C)]
pub struct ID3D12PipelineStateVtbl {
    pub base: ID3D12PageableVtbl, // 0..7
    pub get_cached_blob: unsafe extern "system" fn(
        this: *mut ID3D12PipelineState,
        pp_blob: *mut *mut ID3DBlob,
    ) -> HRESULT, // 8
}

// ---------------------------------------------------------------------------
// ID3D12Resource (15), ID3D12Heap (9), ID3D12DescriptorHeap (11),
// ID3D12CommandSignature (8), ID3D12Fence (11),
// ID3D12VersionedRootSignatureDeserializer (5)
// ---------------------------------------------------------------------------
#[repr(C)]
pub struct ID3D12ResourceVtbl {
    pub base: ID3D12PageableVtbl, // 0..7
    pub map: unsafe extern "system" fn(
        this: *mut ID3D12Resource,
        subresource: u32,
        p_read_range: *const D3D12Range,
        pp_data: *mut *mut c_void,
    ) -> HRESULT, // 8
    pub unmap: unsafe extern "system" fn(
        this: *mut ID3D12Resource,
        subresource: u32,
        p_written_range: *const D3D12Range,
    ), // 9
    /// MSVC x64 returns `D3D12_RESOURCE_DESC` via hidden out-pointer (1 vtable slot).
    pub get_desc: unsafe extern "system" fn(
        this: *mut ID3D12Resource,
        out_desc: *mut D3D12ResourceDesc,
    ) -> *mut D3D12ResourceDesc, // 10
    pub get_gpu_virtual_address:
        unsafe extern "system" fn(this: *mut ID3D12Resource) -> D3D12GpuVirtualAddress, // 11
    pub write_to_subresource: OpaqueSlot, // 12
    pub read_from_subresource: OpaqueSlot, // 13
    pub get_heap_properties: unsafe extern "system" fn(
        this: *mut ID3D12Resource,
        p_heap_properties: *mut D3D12HeapProperties,
        p_heap_flags: *mut D3D12HeapFlags,
    ) -> HRESULT, // 14
}

#[repr(C)]
pub struct ID3D12HeapVtbl {
    pub base: ID3D12PageableVtbl, // 0..7
    /// MSVC x64 returns `D3D12_HEAP_DESC` via hidden out-pointer (1 vtable slot).
    pub get_desc: unsafe extern "system" fn(
        this: *mut ID3D12Heap,
        out_desc: *mut D3D12HeapDesc,
    ) -> *mut D3D12HeapDesc, // 8
}

#[repr(C)]
pub struct ID3D12DescriptorHeapVtbl {
    pub base: ID3D12PageableVtbl, // 0..7
    /// MSVC x64 returns `D3D12_DESCRIPTOR_HEAP_DESC` via hidden out-pointer (1 vtable slot).
    pub get_desc: unsafe extern "system" fn(
        this: *mut ID3D12DescriptorHeap,
        out_desc: *mut D3D12DescriptorHeapDesc,
    ) -> *mut D3D12DescriptorHeapDesc, // 8
    /// MSVC x64 returns `D3D12_CPU_DESCRIPTOR_HANDLE` via hidden out-pointer (1 vtable slot).
    pub get_cpu_descriptor_handle_for_heap_start: unsafe extern "system" fn(
        this: *mut ID3D12DescriptorHeap,
        out_handle: *mut D3D12CpuDescriptorHandle,
    ) -> *mut D3D12CpuDescriptorHandle, // 9
    /// MSVC x64 returns `D3D12_GPU_DESCRIPTOR_HANDLE` via hidden out-pointer (1 vtable slot).
    pub get_gpu_descriptor_handle_for_heap_start: unsafe extern "system" fn(
        this: *mut ID3D12DescriptorHeap,
        out_handle: *mut D3D12GpuDescriptorHandle,
    ) -> *mut D3D12GpuDescriptorHandle, // 10
}

#[repr(C)]
pub struct ID3D12CommandSignatureVtbl {
    pub base: ID3D12PageableVtbl, // 0..7
}

#[repr(C)]
pub struct ID3D12CommandAllocatorVtbl {
    pub base: ID3D12PageableVtbl, // 0..7
    pub reset: unsafe extern "system" fn(this: *mut ID3D12CommandAllocator) -> HRESULT, // 8
}

#[repr(C)]
pub struct ID3D12FenceVtbl {
    pub base: ID3D12PageableVtbl, // 0..7
    pub get_completed_value: unsafe extern "system" fn(this: *mut ID3D12Fence) -> u64, // 8
    pub set_event_on_completion: unsafe extern "system" fn(
        this: *mut ID3D12Fence,
        value: u64,
        h_event: *mut c_void,
    ) -> HRESULT, // 9
    pub signal: unsafe extern "system" fn(this: *mut ID3D12Fence, value: u64) -> HRESULT, // 10
}

#[repr(C)]
pub struct ID3D12VersionedRootSignatureDeserializerVtbl {
    pub base: IUnknownVtbl, // 0..2
    pub get_root_signature_desc_at_version: unsafe extern "system" fn(
        this: *mut ID3D12VersionedRootSignatureDeserializer,
        convert_to_version: D3DRootSignatureVersion,
        pp_desc: *mut *const D3D12VersionedRootSignatureDesc,
    ) -> HRESULT, // 3
    pub get_unconverted_root_signature_desc: unsafe extern "system" fn(
        this: *mut ID3D12VersionedRootSignatureDeserializer,
    ) -> *const D3D12VersionedRootSignatureDesc, // 4
}

// ---------------------------------------------------------------------------
// ID3D12Device (44), ID3D12Device1 (47), ID3D12Device2 (48)
// ---------------------------------------------------------------------------
#[repr(C)]
pub struct ID3D12DeviceVtbl {
    pub base: ID3D12ObjectVtbl, // slots 0..6
    pub get_node_count: unsafe extern "system" fn(this: *mut ID3D12Device) -> u32, // 7
    pub create_command_queue: unsafe extern "system" fn(
        this: *mut ID3D12Device,
        p_desc: *const D3D12CommandQueueDesc,
        riid: *const GUID,
        pp_command_queue: *mut *mut c_void,
    ) -> HRESULT, // 8
    pub create_command_allocator: unsafe extern "system" fn(
        this: *mut ID3D12Device,
        typ: D3D12CommandListType,
        riid: *const GUID,
        pp_command_allocator: *mut *mut c_void,
    ) -> HRESULT, // 9
    pub create_graphics_pipeline_state: unsafe extern "system" fn(
        this: *mut ID3D12Device,
        p_desc: *const c_void,
        riid: *const GUID,
        pp_pipeline_state: *mut *mut c_void,
    ) -> HRESULT, // 10
    pub create_compute_pipeline_state: unsafe extern "system" fn(
        this: *mut ID3D12Device,
        p_desc: *const c_void,
        riid: *const GUID,
        pp_pipeline_state: *mut *mut c_void,
    ) -> HRESULT, // 11
    pub create_command_list: unsafe extern "system" fn(
        this: *mut ID3D12Device,
        node_mask: u32,
        typ: D3D12CommandListType,
        p_command_allocator: *mut c_void,
        p_initial_state: *mut c_void,
        riid: *const GUID,
        pp_command_list: *mut *mut c_void,
    ) -> HRESULT, // 12
    pub check_feature_support: unsafe extern "system" fn(
        this: *mut ID3D12Device,
        feature: D3D12Feature,
        p_feature_support_data: *mut c_void,
        feature_support_data_size: u32,
    ) -> HRESULT, // 13
    pub create_descriptor_heap: unsafe extern "system" fn(
        this: *mut ID3D12Device,
        p_descriptor_heap_desc: *const D3D12DescriptorHeapDesc,
        riid: *const GUID,
        ppv_heap: *mut *mut c_void,
    ) -> HRESULT, // 14
    pub get_descriptor_handle_increment_size: unsafe extern "system" fn(
        this: *mut ID3D12Device,
        descriptor_heap_type: D3D12DescriptorHeapType,
    ) -> u32, // 15
    pub create_root_signature: unsafe extern "system" fn(
        this: *mut ID3D12Device,
        node_mask: u32,
        p_blob_with_root_signature: *const c_void,
        blob_length_in_bytes: usize,
        riid: *const GUID,
        ppv_root_signature: *mut *mut c_void,
    ) -> HRESULT, // 16
    pub create_constant_buffer_view: OpaqueSlot, // 17
    pub create_shader_resource_view: OpaqueSlot, // 18
    pub create_unordered_access_view: OpaqueSlot, // 19
    pub create_render_target_view: OpaqueSlot, // 20
    pub create_depth_stencil_view: OpaqueSlot, // 21
    pub create_sampler: OpaqueSlot, // 22
    pub copy_descriptors: OpaqueSlot, // 23
    pub copy_descriptors_simple: OpaqueSlot, // 24
    pub get_resource_allocation_info: OpaqueSlot, // 25
    pub get_custom_heap_properties: OpaqueSlot, // 26
    pub create_committed_resource: unsafe extern "system" fn(
        this: *mut ID3D12Device,
        p_heap_properties: *const D3D12HeapProperties,
        heap_flags: D3D12HeapFlags,
        p_desc: *const D3D12ResourceDesc,
        initial_resource_state: D3D12ResourceStates,
        p_optimized_clear_value: *const c_void,
        riid_resource: *const GUID,
        ppv_resource: *mut *mut c_void,
    ) -> HRESULT, // 27
    pub create_heap: OpaqueSlot, // 28
    pub create_placed_resource: OpaqueSlot, // 29
    pub create_reserved_resource: OpaqueSlot, // 30
    pub create_shared_handle: OpaqueSlot, // 31
    pub open_shared_handle: OpaqueSlot, // 32
    pub open_shared_handle_by_name: OpaqueSlot, // 33
    pub make_resident: OpaqueSlot, // 34
    pub evict: OpaqueSlot, // 35
    pub create_fence: unsafe extern "system" fn(
        this: *mut ID3D12Device,
        initial_value: u64,
        flags: D3D12FenceFlags,
        riid: *const GUID,
        pp_fence: *mut *mut c_void,
    ) -> HRESULT, // 36
    /// `HRESULT GetDeviceRemovedReason()` (caller-allocated prototype):
    /// `unsafe extern "system" fn(*mut ID3D12Device) -> HRESULT`. Stored as
    /// `OpaqueSlot` (slot 37), binary-compatible to transmute at call site.
    pub get_device_removed_reason: OpaqueSlot, // 37
    pub get_copyable_footprints: OpaqueSlot, // 38
    pub create_query_heap: unsafe extern "system" fn(
        this: *mut ID3D12Device,
        p_desc: *const D3D12QueryHeapDesc,
        riid: *const GUID,
        ppv_heap: *mut *mut c_void,
    ) -> HRESULT, // 39
    pub set_stable_power_state: OpaqueSlot, // 40
    pub create_command_signature: unsafe extern "system" fn(
        this: *mut ID3D12Device,
        p_desc: *const D3D12CommandSignatureDesc,
        p_root_signature: *mut c_void,
        riid: *const GUID,
        ppv_command_signature: *mut *mut c_void,
    ) -> HRESULT, // 41
    pub get_resource_tiling: OpaqueSlot, // 42
    /// MSVC x64 returns `LUID` (8 bytes) via hidden out-pointer for non-trivial/C++ member fn.
    pub get_adapter_luid:
        unsafe extern "system" fn(this: *mut ID3D12Device, out_luid: *mut Luid) -> *mut Luid, // 43
}

#[repr(C)]
pub struct ID3D12Device1Vtbl {
    pub base: ID3D12DeviceVtbl, // slots 0..43
    pub create_pipeline_library: unsafe extern "system" fn(
        this: *mut ID3D12Device1,
        p_library_blob: *const c_void,
        blob_length: usize,
        riid: *const GUID,
        pp_pipeline_library: *mut *mut c_void,
    ) -> HRESULT, // 44
    pub set_event_on_multiple_fence_completion: OpaqueSlot, // 45
    pub set_residency_priority: OpaqueSlot, // 46
}

#[repr(C)]
pub struct ID3D12Device2Vtbl {
    pub base: ID3D12Device1Vtbl, // slots 0..46
    pub create_pipeline_state: unsafe extern "system" fn(
        this: *mut ID3D12Device2,
        p_desc: *const D3D12PipelineStateStreamDesc,
        riid: *const GUID,
        pp_pipeline_state: *mut *mut c_void,
    ) -> HRESULT, // 47
}

#[repr(C)]
pub struct ID3D12Device3Vtbl {
    pub base: ID3D12Device2Vtbl, // slots 0..47
    pub open_existing_heap_from_address: OpaqueSlot, // 48
    pub open_existing_heap_from_file_mapping: OpaqueSlot, // 49
    pub enqueue_make_resident: OpaqueSlot, // 50
}

#[repr(C)]
pub struct ID3D12Device4Vtbl {
    pub base: ID3D12Device3Vtbl, // slots 0..50
    pub create_command_list1: unsafe extern "system" fn(
        this: *mut ID3D12Device4,
        node_mask: u32,
        typ: D3D12CommandListType,
        flags: D3D12CommandListFlags,
        riid: *const GUID,
        pp_command_list: *mut *mut c_void,
    ) -> HRESULT, // 51
    pub create_protected_resource_session: OpaqueSlot, // 52
    pub create_committed_resource1: unsafe extern "system" fn(
        this: *mut ID3D12Device4,
        p_heap_properties: *const D3D12HeapProperties,
        heap_flags: D3D12HeapFlags,
        p_desc: *const D3D12ResourceDesc,
        initial_resource_state: D3D12ResourceStates,
        p_optimized_clear_value: *const c_void,
        p_protected_session: *mut c_void,
        riid_resource: *const GUID,
        ppv_resource: *mut *mut c_void,
    ) -> HRESULT, // 53
    pub create_heap1: OpaqueSlot, // 54
    pub create_reserved_resource1: OpaqueSlot, // 55
    /// Single vtable slot on Win32 MSVC x64 (returns struct via hidden out-pointer).
    pub get_resource_allocation_info1: OpaqueSlot, // 56
}

#[repr(C)]
pub struct ID3D12Device5Vtbl {
    pub base: ID3D12Device4Vtbl, // slots 0..56
    pub create_lifetime_tracker: OpaqueSlot, // 57
    pub remove_device: OpaqueSlot, // 58
    pub enumerate_meta_commands: OpaqueSlot, // 59
    pub enumerate_meta_command_parameters: OpaqueSlot, // 60
    pub create_meta_command: OpaqueSlot, // 61
    pub create_state_object: OpaqueSlot, // 62
    pub get_raytracing_acceleration_structure_prebuild_info: OpaqueSlot, // 63
    pub check_driver_matching_identifier: OpaqueSlot, // 64
}

#[repr(C)]
pub struct ID3D12Device6Vtbl {
    pub base: ID3D12Device5Vtbl, // slots 0..64
    pub set_background_processing_mode: unsafe extern "system" fn(
        this: *mut ID3D12Device6,
        mode: D3D12BackgroundProcessingMode,
        measurements_action: D3D12MeasurementsAction,
        h_event_to_signal_upon_completion: *mut c_void,
        pb_further_measurements_desired: *mut i32,
    ) -> HRESULT, // 65
}

#[repr(C)]
pub struct ID3D12Device7Vtbl {
    pub base: ID3D12Device6Vtbl, // slots 0..65
    pub add_to_state_object: OpaqueSlot, // 66
    pub create_protected_resource_session1: OpaqueSlot, // 67
}

#[repr(C)]
pub struct ID3D12Device8Vtbl {
    pub base: ID3D12Device7Vtbl, // slots 0..67
    /// Single vtable slot on Win32 MSVC x64 (returns struct via hidden out-pointer).
    pub get_resource_allocation_info2: OpaqueSlot, // 68
    pub create_committed_resource2: unsafe extern "system" fn(
        this: *mut ID3D12Device8,
        p_heap_properties: *const D3D12HeapProperties,
        heap_flags: D3D12HeapFlags,
        p_desc: *const D3D12ResourceDesc1,
        initial_resource_state: D3D12ResourceStates,
        p_optimized_clear_value: *const c_void,
        p_protected_session: *mut c_void,
        riid_resource: *const GUID,
        ppv_resource: *mut *mut c_void,
    ) -> HRESULT, // 69
    pub create_placed_resource1: unsafe extern "system" fn(
        this: *mut ID3D12Device8,
        p_heap: *mut ID3D12Heap,
        heap_offset: u64,
        p_desc: *const D3D12ResourceDesc1,
        initial_state: D3D12ResourceStates,
        p_optimized_clear_value: *const c_void,
        riid: *const GUID,
        ppv_resource: *mut *mut c_void,
    ) -> HRESULT, // 70
    pub create_sampler_feedback_unordered_access_view: OpaqueSlot, // 71
    pub get_copyable_footprints1: OpaqueSlot, // 72
}

#[repr(C)]
pub struct ID3D12Device9Vtbl {
    pub base: ID3D12Device8Vtbl, // slots 0..72
    pub create_shader_cache_session: OpaqueSlot, // 73
    pub shader_cache_control: OpaqueSlot, // 74
    pub create_command_queue1: unsafe extern "system" fn(
        this: *mut ID3D12Device9,
        p_desc: *const D3D12CommandQueueDesc,
        creator_id: *const GUID,
        riid: *const GUID,
        pp_command_queue: *mut *mut c_void,
    ) -> HRESULT, // 75
}

// ---------------------------------------------------------------------------
// ID3D12CommandList (9) .. ID3D12GraphicsCommandList6 (80)
// ---------------------------------------------------------------------------
#[repr(C)]
pub struct ID3D12CommandListVtbl {
    pub base: ID3D12DeviceChildVtbl, // 0..7
    pub get_type: unsafe extern "system" fn(this: *mut c_void) -> D3D12CommandListType, // 8
}

#[repr(C)]
pub struct ID3D12GraphicsCommandListVtbl {
    pub base: ID3D12CommandListVtbl, // 0..8
    pub close: unsafe extern "system" fn(this: *mut ID3D12GraphicsCommandList) -> HRESULT, // 9
    pub reset: unsafe extern "system" fn(
        this: *mut ID3D12GraphicsCommandList,
        p_allocator: *mut c_void,
        p_initial_state: *mut c_void,
    ) -> HRESULT, // 10
    pub clear_state: unsafe extern "system" fn(
        this: *mut ID3D12GraphicsCommandList,
        p_pipeline_state: *mut c_void,
    ), // 11
    pub draw_instanced: unsafe extern "system" fn(
        this: *mut ID3D12GraphicsCommandList,
        vertex_count_per_instance: u32,
        instance_count: u32,
        start_vertex_location: u32,
        start_instance_location: u32,
    ), // 12
    pub draw_indexed_instanced: unsafe extern "system" fn(
        this: *mut ID3D12GraphicsCommandList,
        index_count_per_instance: u32,
        instance_count: u32,
        start_index_location: u32,
        base_vertex_location: i32,
        start_instance_location: u32,
    ), // 13
    pub dispatch: unsafe extern "system" fn(
        this: *mut ID3D12GraphicsCommandList,
        thread_group_count_x: u32,
        thread_group_count_y: u32,
        thread_group_count_z: u32,
    ), // 14
    pub copy_buffer_region: unsafe extern "system" fn(
        this: *mut ID3D12GraphicsCommandList,
        p_dst_buffer: *mut c_void,
        dst_offset: u64,
        p_src_buffer: *mut c_void,
        src_offset: u64,
        num_bytes: u64,
    ), // 15
    pub copy_texture_region: OpaqueSlot, // 16
    pub copy_resource: OpaqueSlot, // 17
    pub copy_tiles: OpaqueSlot, // 18
    pub resolve_subresource: OpaqueSlot, // 19
    pub ia_set_primitive_topology: unsafe extern "system" fn(
        this: *mut ID3D12GraphicsCommandList,
        primitive_topology: D3D12PrimitiveTopology,
    ), // 20
    pub rs_set_viewports: OpaqueSlot, // 21
    pub rs_set_scissor_rects: OpaqueSlot, // 22
    pub om_set_blend_factor: OpaqueSlot, // 23
    pub om_set_stencil_ref: OpaqueSlot, // 24
    pub set_pipeline_state: unsafe extern "system" fn(
        this: *mut ID3D12GraphicsCommandList,
        p_pipeline_state: *mut c_void,
    ), // 25
    pub resource_barrier: unsafe extern "system" fn(
        this: *mut ID3D12GraphicsCommandList,
        num_barriers: u32,
        p_barriers: *const c_void,
    ), // 26
    pub execute_bundle: OpaqueSlot, // 27
    pub set_descriptor_heaps: OpaqueSlot, // 28
    pub set_compute_root_signature: unsafe extern "system" fn(
        this: *mut ID3D12GraphicsCommandList,
        p_root_signature: *mut c_void,
    ), // 29
    pub set_graphics_root_signature: unsafe extern "system" fn(
        this: *mut ID3D12GraphicsCommandList,
        p_root_signature: *mut c_void,
    ), // 30
    pub set_compute_root_descriptor_table: unsafe extern "system" fn(
        this: *mut ID3D12GraphicsCommandList,
        root_parameter_index: u32,
        base_descriptor: D3D12GpuDescriptorHandle,
    ), // 31
    pub set_graphics_root_descriptor_table: unsafe extern "system" fn(
        this: *mut ID3D12GraphicsCommandList,
        root_parameter_index: u32,
        base_descriptor: D3D12GpuDescriptorHandle,
    ), // 32
    pub set_compute_root_32bit_constant: unsafe extern "system" fn(
        this: *mut ID3D12GraphicsCommandList,
        root_parameter_index: u32,
        src_data: u32,
        dest_offset_in_32bit_values: u32,
    ), // 33
    pub set_graphics_root_32bit_constant: unsafe extern "system" fn(
        this: *mut ID3D12GraphicsCommandList,
        root_parameter_index: u32,
        src_data: u32,
        dest_offset_in_32bit_values: u32,
    ), // 34
    pub set_compute_root_32bit_constants: unsafe extern "system" fn(
        this: *mut ID3D12GraphicsCommandList,
        root_parameter_index: u32,
        num_32bit_values_to_set: u32,
        p_src_data: *const c_void,
        dest_offset_in_32bit_values: u32,
    ), // 35
    pub set_graphics_root_32bit_constants: unsafe extern "system" fn(
        this: *mut ID3D12GraphicsCommandList,
        root_parameter_index: u32,
        num_32bit_values_to_set: u32,
        p_src_data: *const c_void,
        dest_offset_in_32bit_values: u32,
    ), // 36
    pub set_compute_root_constant_buffer_view: unsafe extern "system" fn(
        this: *mut ID3D12GraphicsCommandList,
        root_parameter_index: u32,
        buffer_location: D3D12GpuVirtualAddress,
    ), // 37
    pub set_graphics_root_constant_buffer_view: unsafe extern "system" fn(
        this: *mut ID3D12GraphicsCommandList,
        root_parameter_index: u32,
        buffer_location: D3D12GpuVirtualAddress,
    ), // 38
    pub set_compute_root_shader_resource_view: unsafe extern "system" fn(
        this: *mut ID3D12GraphicsCommandList,
        root_parameter_index: u32,
        buffer_location: D3D12GpuVirtualAddress,
    ), // 39
    pub set_graphics_root_shader_resource_view: unsafe extern "system" fn(
        this: *mut ID3D12GraphicsCommandList,
        root_parameter_index: u32,
        buffer_location: D3D12GpuVirtualAddress,
    ), // 40
    pub set_compute_root_unordered_access_view: unsafe extern "system" fn(
        this: *mut ID3D12GraphicsCommandList,
        root_parameter_index: u32,
        buffer_location: D3D12GpuVirtualAddress,
    ), // 41
    pub set_graphics_root_unordered_access_view: unsafe extern "system" fn(
        this: *mut ID3D12GraphicsCommandList,
        root_parameter_index: u32,
        buffer_location: D3D12GpuVirtualAddress,
    ), // 42
    pub ia_set_index_buffer: unsafe extern "system" fn(
        this: *mut ID3D12GraphicsCommandList,
        p_view: *const D3D12IndexBufferView,
    ), // 43
    pub ia_set_vertex_buffers: unsafe extern "system" fn(
        this: *mut ID3D12GraphicsCommandList,
        start_slot: u32,
        num_views: u32,
        p_views: *const D3D12VertexBufferView,
    ), // 44
    pub so_set_targets: OpaqueSlot, // 45
    pub om_set_render_targets: OpaqueSlot, // 46
    pub clear_depth_stencil_view: OpaqueSlot, // 47
    pub clear_render_target_view: OpaqueSlot, // 48
    pub clear_unordered_access_view_uint: unsafe extern "system" fn(
        this: *mut ID3D12GraphicsCommandList,
        view_gpu_handle: D3D12GpuDescriptorHandle,
        view_cpu_handle: D3D12CpuDescriptorHandle,
        p_resource: *mut c_void,
        values: *const [u32; 4],
        num_rects: u32,
        p_rects: *const D3D12Rect,
    ), // 49
    pub clear_unordered_access_view_float: unsafe extern "system" fn(
        this: *mut ID3D12GraphicsCommandList,
        view_gpu_handle: D3D12GpuDescriptorHandle,
        view_cpu_handle: D3D12CpuDescriptorHandle,
        p_resource: *mut c_void,
        values: *const [f32; 4],
        num_rects: u32,
        p_rects: *const D3D12Rect,
    ), // 50
    pub discard_resource: OpaqueSlot, // 51
    pub begin_query: OpaqueSlot, // 52
    pub end_query: unsafe extern "system" fn(
        this: *mut ID3D12GraphicsCommandList,
        p_query_heap: *mut ID3D12QueryHeap,
        typ: D3D12QueryType,
        index: u32,
    ), // 53
    pub resolve_query_data: unsafe extern "system" fn(
        this: *mut ID3D12GraphicsCommandList,
        p_query_heap: *mut ID3D12QueryHeap,
        typ: D3D12QueryType,
        start_index: u32,
        num_queries: u32,
        p_destination_buffer: *mut ID3D12Resource,
        aligned_destination_buffer_offset: u64,
    ), // 54
    pub set_predication: OpaqueSlot, // 55
    pub set_marker: OpaqueSlot, // 56
    pub begin_event: OpaqueSlot, // 57
    pub end_event: OpaqueSlot, // 58
    pub execute_indirect: unsafe extern "system" fn(
        this: *mut ID3D12GraphicsCommandList,
        p_command_signature: *mut c_void,
        max_command_count: u32,
        p_argument_buffer: *mut c_void,
        argument_buffer_offset: u64,
        p_count_buffer: *mut c_void,
        count_buffer_offset: u64,
    ), // 59
}

#[repr(C)]
pub struct ID3D12GraphicsCommandList1Vtbl {
    pub base: ID3D12GraphicsCommandListVtbl, // 0..59
    pub atomic_copy_buffer_uint: OpaqueSlot, // 60
    pub atomic_copy_buffer_uint64: OpaqueSlot, // 61
    pub om_set_depth_bounds: OpaqueSlot, // 62
    pub set_sample_positions: OpaqueSlot, // 63
    pub resolve_subresource_region: OpaqueSlot, // 64
    pub set_view_instance_mask: OpaqueSlot, // 65
}

#[repr(C)]
pub struct ID3D12GraphicsCommandList2Vtbl {
    pub base: ID3D12GraphicsCommandList1Vtbl, // 0..65
    pub write_buffer_immediate: OpaqueSlot, // 66
}

#[repr(C)]
pub struct ID3D12GraphicsCommandList3Vtbl {
    pub base: ID3D12GraphicsCommandList2Vtbl, // 0..66
    pub set_protected_resource_session: OpaqueSlot, // 67
}

#[repr(C)]
pub struct ID3D12GraphicsCommandList4Vtbl {
    pub base: ID3D12GraphicsCommandList3Vtbl, // 0..67
    pub begin_render_pass: OpaqueSlot, // 68
    pub end_render_pass: OpaqueSlot, // 69
    pub initialize_meta_command: OpaqueSlot, // 70
    pub execute_meta_command: OpaqueSlot, // 71
    pub build_raytracing_acceleration_structure: OpaqueSlot, // 72
    pub emit_raytracing_acceleration_structure_postbuild_info: OpaqueSlot, // 73
    pub copy_raytracing_acceleration_structure: OpaqueSlot, // 74
    pub set_pipeline_state1: OpaqueSlot, // 75
    pub dispatch_rays: OpaqueSlot, // 76
}

#[repr(C)]
pub struct ID3D12GraphicsCommandList5Vtbl {
    pub base: ID3D12GraphicsCommandList4Vtbl, // 0..76
    pub rs_set_shading_rate: OpaqueSlot, // 77
    pub rs_set_shading_rate_image: OpaqueSlot, // 78
}

#[repr(C)]
pub struct ID3D12GraphicsCommandList6Vtbl {
    pub base: ID3D12GraphicsCommandList5Vtbl, // 0..78
    pub dispatch_mesh: unsafe extern "system" fn(
        this: *mut ID3D12GraphicsCommandList6,
        thread_group_count_x: u32,
        thread_group_count_y: u32,
        thread_group_count_z: u32,
    ), // 79
}

/// `ID3D12GraphicsCommandList7` adds Enhanced Barriers (`Barrier`) at slot 80.
#[repr(C)]
pub struct ID3D12GraphicsCommandList7Vtbl {
    pub base: ID3D12GraphicsCommandList6Vtbl, // 0..79
    pub barrier: unsafe extern "system" fn(
        this: *mut ID3D12GraphicsCommandList7,
        num_barrier_groups: u32,
        p_barrier_groups: *const D3D12BarrierGroup,
    ), // 80
}

// ---------------------------------------------------------------------------
// ID3D12CommandQueue (19)
// ---------------------------------------------------------------------------
#[repr(C)]
pub struct ID3D12CommandQueueVtbl {
    pub base: ID3D12PageableVtbl, // 0..7
    pub update_tile_mappings: OpaqueSlot, // 8
    pub copy_tile_mappings: OpaqueSlot, // 9
    pub execute_command_lists: unsafe extern "system" fn(
        this: *mut ID3D12CommandQueue,
        num_command_lists: u32,
        pp_command_lists: *const *mut ID3D12CommandList,
    ), // 10
    pub set_marker: OpaqueSlot, // 11
    pub begin_event: OpaqueSlot, // 12
    pub end_event: OpaqueSlot, // 13
    pub signal: unsafe extern "system" fn(
        this: *mut ID3D12CommandQueue,
        p_fence: *mut c_void,
        value: u64,
    ) -> HRESULT, // 14
    pub wait: unsafe extern "system" fn(
        this: *mut ID3D12CommandQueue,
        p_fence: *mut c_void,
        value: u64,
    ) -> HRESULT, // 15
    pub get_timestamp_frequency: unsafe extern "system" fn(
        this: *mut ID3D12CommandQueue,
        p_frequency: *mut u64,
    ) -> HRESULT, // 16
    pub get_clock_calibration: OpaqueSlot, // 17
    pub get_desc: OpaqueSlot, // 18
}

// ---------------------------------------------------------------------------
// ID3D12PipelineLibrary (13) & ID3D12PipelineLibrary1 (14)
// ---------------------------------------------------------------------------
#[repr(C)]
pub struct ID3D12PipelineLibraryVtbl {
    pub base: ID3D12DeviceChildVtbl, // 0..7
    pub store_pipeline: unsafe extern "system" fn(
        this: *mut ID3D12PipelineLibrary,
        p_name: *const u16,
        p_pipeline: *mut c_void,
    ) -> HRESULT, // 8
    pub load_graphics_pipeline: unsafe extern "system" fn(
        this: *mut ID3D12PipelineLibrary,
        p_name: *const u16,
        p_desc: *const c_void,
        riid: *const GUID,
        pp_pipeline_state: *mut *mut c_void,
    ) -> HRESULT, // 9
    pub load_compute_pipeline: unsafe extern "system" fn(
        this: *mut ID3D12PipelineLibrary,
        p_name: *const u16,
        p_desc: *const c_void,
        riid: *const GUID,
        pp_pipeline_state: *mut *mut c_void,
    ) -> HRESULT, // 10
    pub get_serialized_size: unsafe extern "system" fn(this: *mut ID3D12PipelineLibrary) -> usize, // 11
    pub serialize: unsafe extern "system" fn(
        this: *mut ID3D12PipelineLibrary,
        p_data: *mut c_void,
        data_size_in_bytes: usize,
    ) -> HRESULT, // 12
}

#[repr(C)]
pub struct ID3D12PipelineLibrary1Vtbl {
    pub base: ID3D12PipelineLibraryVtbl, // 0..12
    pub load_pipeline: unsafe extern "system" fn(
        this: *mut ID3D12PipelineLibrary1,
        p_name: *const u16,
        p_desc: *const D3D12PipelineStateStreamDesc,
        riid: *const GUID,
        pp_pipeline_state: *mut *mut c_void,
    ) -> HRESULT, // 13
}

// ---------------------------------------------------------------------------
// ID3D12DeviceFactory (10) & ID3D12SDKConfiguration1 (6)
// ---------------------------------------------------------------------------
#[repr(C)]
pub struct ID3D12DeviceFactoryVtbl {
    pub base: IUnknownVtbl, // 0..2
    pub initialize_from_global_state: OpaqueSlot, // 3
    pub apply_to_global_state: OpaqueSlot, // 4
    pub set_flags: OpaqueSlot, // 5
    pub get_flags: OpaqueSlot, // 6
    pub get_configuration_interface: OpaqueSlot, // 7
    pub enable_experimental_features: OpaqueSlot, // 8
    pub create_device: unsafe extern "system" fn(
        this: *mut ID3D12DeviceFactory,
        adapter: *mut IUnknown,
        feature_level: D3DFeatureLevel,
        riid: *const GUID,
        ppv_device: *mut *mut c_void,
    ) -> HRESULT, // 9
}

#[repr(C)]
pub struct ID3D12SDKConfigurationVtbl {
    pub base: IUnknownVtbl, // 0..2
    pub set_sdk_version: unsafe extern "system" fn(
        this: *mut ID3D12SDKConfiguration,
        sdk_version: u32,
        sdk_path: *const u8,
    ) -> HRESULT, // 3
}

#[repr(C)]
pub struct ID3D12SDKConfiguration1Vtbl {
    pub base: ID3D12SDKConfigurationVtbl, // 0..3
    pub create_device_factory: unsafe extern "system" fn(
        this: *mut ID3D12SDKConfiguration1,
        sdk_version: u32,
        sdk_path: *const u8,
        riid: *const GUID,
        ppv_factory: *mut *mut c_void,
    ) -> HRESULT, // 4
    pub free_unused_sdks: OpaqueSlot, // 5
}

// ---------------------------------------------------------------------------
// DXGI (IDXGIObject -> IDXGIAdapter1, IDXGIFactory -> IDXGIFactory4)
// ---------------------------------------------------------------------------
#[repr(C)]
pub struct IDXGIObjectVtbl {
    pub base: IUnknownVtbl, // 0..2
    pub set_private_data: OpaqueSlot, // 3
    pub set_private_data_interface: OpaqueSlot, // 4
    pub get_private_data: OpaqueSlot, // 5
    pub get_parent: OpaqueSlot, // 6
}

#[repr(C)]
pub struct IDXGIAdapterVtbl {
    pub base: IDXGIObjectVtbl, // 0..6
    pub enum_outputs: OpaqueSlot, // 7
    pub get_desc: unsafe extern "system" fn(
        this: *mut IDXGIAdapter,
        p_desc: *mut DxgiAdapterDesc,
    ) -> HRESULT, // 8
    pub check_interface_support: unsafe extern "system" fn(
        this: *mut IDXGIAdapter,
        interface_name: *const GUID,
        p_umd_version: *mut i64,
    ) -> HRESULT, // 9
}

#[repr(C)]
pub struct IDXGIAdapter1Vtbl {
    pub base: IDXGIAdapterVtbl, // 0..9
    pub get_desc1: OpaqueSlot, // 10
}

#[repr(C)]
pub struct IDXGIFactoryVtbl {
    pub base: IDXGIObjectVtbl, // 0..6
    pub enum_adapters: OpaqueSlot, // 7
    pub make_window_association: OpaqueSlot, // 8
    pub get_window_association: OpaqueSlot, // 9
    pub create_swap_chain: OpaqueSlot, // 10
    pub create_software_adapter: OpaqueSlot, // 11
}

#[repr(C)]
pub struct IDXGIFactory1Vtbl {
    pub base: IDXGIFactoryVtbl, // 0..11
    pub enum_adapters1: OpaqueSlot, // 12
    pub is_current: OpaqueSlot, // 13
}

#[repr(C)]
pub struct IDXGIFactory2Vtbl {
    pub base: IDXGIFactory1Vtbl, // 0..13
    pub is_windowed_stereo_enabled: OpaqueSlot, // 14
    pub create_swap_chain_for_hwnd: unsafe extern "system" fn(
        this: *mut IDXGIFactory2,
        p_device: *mut c_void,
        h_wnd: *mut c_void,
        p_desc: *const DxgiSwapChainDesc1,
        p_fullscreen_desc: *const DxgiSwapChainFullscreenDesc,
        p_restrict_to_output: *mut c_void,
        pp_swap_chain: *mut *mut c_void,
    ) -> HRESULT, // 15
    pub create_swap_chain_for_core_window: OpaqueSlot, // 16
    pub get_shared_resource_adapter_luid: OpaqueSlot, // 17
    pub register_stereo_status_window: OpaqueSlot, // 18
    pub register_stereo_status_event: OpaqueSlot, // 19
    pub unregister_stereo_status: OpaqueSlot, // 20
    pub register_occlusion_status_window: OpaqueSlot, // 21
    pub register_occlusion_status_event: OpaqueSlot, // 22
    pub unregister_occlusion_status: OpaqueSlot, // 23
    pub create_swap_chain_for_composition: OpaqueSlot, // 24
}

#[repr(C)]
pub struct IDXGIFactory3Vtbl {
    pub base: IDXGIFactory2Vtbl, // 0..24
    pub get_creation_flags: OpaqueSlot, // 25
}

#[repr(C)]
pub struct IDXGIFactory4Vtbl {
    pub base: IDXGIFactory3Vtbl, // 0..25
    pub enum_adapter_by_luid: unsafe extern "system" fn(
        this: *mut IDXGIFactory4,
        adapter_luid: Luid,
        riid: *const GUID,
        ppv_adapter: *mut *mut c_void,
    ) -> HRESULT, // 26
    pub enum_warp_adapter: unsafe extern "system" fn(
        this: *mut IDXGIFactory4,
        riid: *const GUID,
        ppv_adapter: *mut *mut c_void,
    ) -> HRESULT, // 27
}

// ---------------------------------------------------------------------------
// Slot index constants (parity with proxy.cpp DevSlot / ClSlot / PlSlot)
// ---------------------------------------------------------------------------
pub mod slots {
    // IUnknown slots (shared by every COM interface)
    pub const UNKNOWN_QUERY_INTERFACE: usize = 0;
    pub const UNKNOWN_ADD_REF: usize = 1;
    pub const UNKNOWN_RELEASE: usize = 2;

    // Device slots (ID3D12Device .. ID3D12Device9)
    pub const DEV_CREATE_COMMAND_QUEUE: usize = 8;
    pub const DEV_CREATE_COMMAND_ALLOCATOR: usize = 9;
    pub const DEV_CREATE_GRAPHICS_PIPELINE_STATE: usize = 10;
    pub const DEV_CREATE_COMPUTE_PIPELINE_STATE: usize = 11;
    pub const DEV_CREATE_COMMAND_LIST: usize = 12;
    pub const DEV_CHECK_FEATURE_SUPPORT: usize = 13;
    pub const DEV_CREATE_DESCRIPTOR_HEAP: usize = 14;
    pub const DEV_CREATE_ROOT_SIGNATURE: usize = 16;
    pub const DEV_CREATE_CONSTANT_BUFFER_VIEW: usize = 17;
    pub const DEV_CREATE_SHADER_RESOURCE_VIEW: usize = 18;
    pub const DEV_CREATE_UNORDERED_ACCESS_VIEW: usize = 19;
    pub const DEV_CREATE_COMMITTED_RESOURCE: usize = 27;
    pub const DEV_CREATE_PLACED_RESOURCE: usize = 29;
    pub const DEV_CREATE_RESERVED_RESOURCE: usize = 30;
    pub const DEV_CREATE_COMMAND_SIGNATURE: usize = 41;
    pub const DEV_GET_ADAPTER_LUID: usize = 43;
    pub const DEV_CREATE_PIPELINE_LIBRARY: usize = 44; // ID3D12Device1
    pub const DEV_CREATE_PIPELINE_STATE: usize = 47; // ID3D12Device2
    pub const DEV_CREATE_COMMAND_LIST1: usize = 51; // ID3D12Device4
    pub const DEV_CREATE_COMMITTED_RESOURCE1: usize = 53; // ID3D12Device4
    pub const DEV_SET_BACKGROUND_PROCESSING_MODE: usize = 65; // ID3D12Device6
    pub const DEV_CREATE_COMMITTED_RESOURCE2: usize = 69; // ID3D12Device8
    pub const DEV_CREATE_PLACED_RESOURCE1: usize = 70; // ID3D12Device8
    pub const DEV_CREATE_COMMAND_QUEUE1: usize = 75; // ID3D12Device9
    pub const DEV_CREATE_FENCE: usize = 36;
    pub const DEV_GET_DEVICE_REMOVED_REASON: usize = 37;

    // ID3D12CommandAllocator
    pub const COMMAND_ALLOCATOR_RESET: usize = 8;

    // Debug layer / InfoQueue
    pub const DEBUG_ENABLE_DEBUG_LAYER: usize = 3;
    pub const INFO_QUEUE_SET_MESSAGE_COUNT_LIMIT: usize = 3;
    pub const INFO_QUEUE_CLEAR_STORED_MESSAGES: usize = 4;
    pub const INFO_QUEUE_GET_MESSAGE: usize = 5;
    pub const INFO_QUEUE_GET_NUM_STORED_MESSAGES: usize = 8;

    // PipelineState slots
    pub const PSO_GET_CACHED_BLOB: usize = 8;

    // DXGI slots
    pub const DXGI_ADAPTER_GET_DESC: usize = 8;
    pub const DXGI_ADAPTER_CHECK_INTERFACE_SUPPORT: usize = 9;
    pub const DXGI_FACTORY2_CREATE_SWAP_CHAIN_FOR_HWND: usize = 15;
    pub const DXGI_FACTORY4_ENUM_ADAPTER_BY_LUID: usize = 26;

    // Command list slots (ID3D12GraphicsCommandList .. 6)
    pub const CL_CLOSE: usize = 9;
    pub const CL_RESET: usize = 10;
    pub const CL_CLEAR_STATE: usize = 11;
    pub const CL_DRAW_INSTANCED: usize = 12;
    pub const CL_DRAW_INDEXED_INSTANCED: usize = 13;
    pub const CL_DISPATCH: usize = 14;
    pub const CL_COPY_BUFFER_REGION: usize = 15;
    pub const CL_COPY_TEXTURE_REGION: usize = 16;
    pub const CL_COPY_RESOURCE: usize = 17;
    pub const CL_RESOLVE_SUBRESOURCE: usize = 19;
    pub const CL_IA_SET_PRIMITIVE_TOPOLOGY: usize = 20;
    pub const CL_RS_SET_VIEWPORTS: usize = 21;
    pub const CL_RS_SET_SCISSOR_RECTS: usize = 22;
    pub const CL_OM_SET_BLEND_FACTOR: usize = 23;
    pub const CL_OM_SET_STENCIL_REF: usize = 24;
    pub const CL_SET_PIPELINE_STATE: usize = 25;
    pub const CL_RESOURCE_BARRIER: usize = 26;
    pub const CL_EXECUTE_BUNDLE: usize = 27;
    pub const CL_SET_DESCRIPTOR_HEAPS: usize = 28;
    pub const CL_SET_COMPUTE_ROOT_SIGNATURE: usize = 29;
    pub const CL_SET_GRAPHICS_ROOT_SIGNATURE: usize = 30;
    pub const CL_SET_COMPUTE_ROOT_DESCRIPTOR_TABLE: usize = 31;
    pub const CL_SET_GRAPHICS_ROOT_DESCRIPTOR_TABLE: usize = 32;
    pub const CL_SET_COMPUTE_ROOT_32BIT_CONSTANT: usize = 33;
    pub const CL_SET_GRAPHICS_ROOT_32BIT_CONSTANT: usize = 34;
    pub const CL_SET_COMPUTE_ROOT_32BIT_CONSTANTS: usize = 35;
    pub const CL_SET_GRAPHICS_ROOT_32BIT_CONSTANTS: usize = 36;
    pub const CL_SET_COMPUTE_ROOT_CBV: usize = 37;
    pub const CL_SET_GRAPHICS_ROOT_CBV: usize = 38;
    pub const CL_SET_COMPUTE_ROOT_SRV: usize = 39;
    pub const CL_SET_GRAPHICS_ROOT_SRV: usize = 40;
    pub const CL_SET_COMPUTE_ROOT_UAV: usize = 41;
    pub const CL_SET_GRAPHICS_ROOT_UAV: usize = 42;
    pub const CL_IA_SET_INDEX_BUFFER: usize = 43;
    pub const CL_IA_SET_VERTEX_BUFFERS: usize = 44;
    pub const CL_OM_SET_RENDER_TARGETS: usize = 46;
    pub const CL_CLEAR_DEPTH_STENCIL_VIEW: usize = 47;
    pub const CL_CLEAR_RENDER_TARGET_VIEW: usize = 48;
    pub const CL_CLEAR_UAV_UINT: usize = 49;
    pub const CL_CLEAR_UAV_FLOAT: usize = 50;
    pub const CL_DISCARD_RESOURCE: usize = 51;
    pub const CL_BEGIN_QUERY: usize = 52;
    pub const CL_END_QUERY: usize = 53;
    pub const CL_RESOLVE_QUERY_DATA: usize = 54;
    pub const CL_SET_PREDICATION: usize = 55;
    pub const CL_EXECUTE_INDIRECT: usize = 59;
    pub const CL_BEGIN_RENDER_PASS: usize = 68; // ID3D12GraphicsCommandList4
    pub const CL_END_RENDER_PASS: usize = 69; // ID3D12GraphicsCommandList4
    pub const CL_DISPATCH_MESH: usize = 79; // ID3D12GraphicsCommandList6
    pub const CL_BARRIER: usize = 80; // ID3D12GraphicsCommandList7

    // Command queue slots
    pub const QUEUE_EXECUTE_COMMAND_LISTS: usize = 10;
    pub const QUEUE_SIGNAL: usize = 14;
    pub const QUEUE_WAIT: usize = 15;

    // PipelineLibrary / PipelineLibrary1 slots
    pub const PL_STORE_PIPELINE: usize = 8;
    pub const PL_LOAD_GRAPHICS_PIPELINE: usize = 9;
    pub const PL_LOAD_COMPUTE_PIPELINE: usize = 10;
    pub const PL_GET_SERIALIZED_SIZE: usize = 11;
    pub const PL_SERIALIZE: usize = 12;
    pub const PL_LOAD_PIPELINE: usize = 13; // ID3D12PipelineLibrary1

    // Factory / SDKConfig1 slots
    pub const FACTORY_CREATE_DEVICE: usize = 9;
    pub const SDK_CREATE_DEVICE_FACTORY: usize = 4;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{
        D3D12BarrierSubresourceRange, D3D12BufferBarrier, D3D12GlobalBarrier, D3D12TextureBarrier,
    };
    use core::mem::{offset_of, size_of};

    const PTR: usize = size_of::<usize>();

    #[test]
    fn vtable_total_slot_counts() {
        assert_eq!(size_of::<IUnknownVtbl>(), 3 * PTR);
        assert_eq!(size_of::<ID3DBlobVtbl>(), 5 * PTR);
        assert_eq!(size_of::<ID3D12DebugVtbl>(), 4 * PTR);
        assert_eq!(size_of::<ID3D12InfoQueueVtbl>(), 38 * PTR);
        assert_eq!(size_of::<ID3D12ObjectVtbl>(), 7 * PTR);
        assert_eq!(size_of::<ID3D12DeviceChildVtbl>(), 8 * PTR);
        assert_eq!(size_of::<ID3D12PageableVtbl>(), 8 * PTR);
        assert_eq!(size_of::<ID3D12RootSignatureVtbl>(), 8 * PTR);
        assert_eq!(size_of::<ID3D12PipelineStateVtbl>(), 9 * PTR);
        assert_eq!(size_of::<ID3D12ResourceVtbl>(), 15 * PTR);
        assert_eq!(size_of::<ID3D12HeapVtbl>(), 9 * PTR);
        assert_eq!(size_of::<ID3D12DescriptorHeapVtbl>(), 11 * PTR);
        assert_eq!(size_of::<ID3D12CommandSignatureVtbl>(), 8 * PTR);
        assert_eq!(size_of::<ID3D12CommandAllocatorVtbl>(), 9 * PTR);
        assert_eq!(size_of::<ID3D12FenceVtbl>(), 11 * PTR);
        assert_eq!(size_of::<ID3D12VersionedRootSignatureDeserializerVtbl>(), 5 * PTR);
        assert_eq!(size_of::<ID3D12DeviceVtbl>(), 44 * PTR);
        assert_eq!(size_of::<ID3D12Device1Vtbl>(), 47 * PTR);
        assert_eq!(size_of::<ID3D12Device2Vtbl>(), 48 * PTR);
        assert_eq!(size_of::<ID3D12Device3Vtbl>(), 51 * PTR);
        assert_eq!(size_of::<ID3D12Device4Vtbl>(), 57 * PTR);
        assert_eq!(size_of::<ID3D12Device5Vtbl>(), 65 * PTR);
        assert_eq!(size_of::<ID3D12Device6Vtbl>(), 66 * PTR);
        assert_eq!(size_of::<ID3D12Device7Vtbl>(), 68 * PTR);
        assert_eq!(size_of::<ID3D12Device8Vtbl>(), 73 * PTR);
        assert_eq!(size_of::<ID3D12Device9Vtbl>(), 76 * PTR);
        assert_eq!(size_of::<ID3D12CommandListVtbl>(), 9 * PTR);
        assert_eq!(size_of::<ID3D12GraphicsCommandListVtbl>(), 60 * PTR);
        assert_eq!(size_of::<ID3D12GraphicsCommandList1Vtbl>(), 66 * PTR);
        assert_eq!(size_of::<ID3D12GraphicsCommandList2Vtbl>(), 67 * PTR);
        assert_eq!(size_of::<ID3D12GraphicsCommandList3Vtbl>(), 68 * PTR);
        assert_eq!(size_of::<ID3D12GraphicsCommandList4Vtbl>(), 77 * PTR);
        assert_eq!(size_of::<ID3D12GraphicsCommandList5Vtbl>(), 79 * PTR);
        assert_eq!(size_of::<ID3D12GraphicsCommandList6Vtbl>(), 80 * PTR);
        assert_eq!(size_of::<ID3D12GraphicsCommandList7Vtbl>(), 81 * PTR);
        assert_eq!(size_of::<ID3D12CommandQueueVtbl>(), 19 * PTR);
        assert_eq!(size_of::<ID3D12PipelineLibraryVtbl>(), 13 * PTR);
        assert_eq!(size_of::<ID3D12PipelineLibrary1Vtbl>(), 14 * PTR);
        assert_eq!(size_of::<ID3D12DeviceFactoryVtbl>(), 10 * PTR);
        assert_eq!(size_of::<ID3D12SDKConfigurationVtbl>(), 4 * PTR);
        assert_eq!(size_of::<ID3D12SDKConfiguration1Vtbl>(), 6 * PTR);
        assert_eq!(size_of::<IDXGIObjectVtbl>(), 7 * PTR);
        assert_eq!(size_of::<IDXGIAdapterVtbl>(), 10 * PTR);
        assert_eq!(size_of::<IDXGIAdapter1Vtbl>(), 11 * PTR);
        assert_eq!(size_of::<IDXGIFactoryVtbl>(), 12 * PTR);
        assert_eq!(size_of::<IDXGIFactory1Vtbl>(), 14 * PTR);
        assert_eq!(size_of::<IDXGIFactory2Vtbl>(), 25 * PTR);
        assert_eq!(size_of::<IDXGIFactory3Vtbl>(), 26 * PTR);
        assert_eq!(size_of::<IDXGIFactory4Vtbl>(), 28 * PTR);
    }

    #[test]
    fn iunknown_release_slot_matches_proxy_cpp() {
        assert_eq!(
            offset_of!(IUnknownVtbl, release) / PTR,
            slots::UNKNOWN_RELEASE
        );
        assert_eq!(
            offset_of!(ID3D12DebugVtbl, enable_debug_layer) / PTR,
            slots::DEBUG_ENABLE_DEBUG_LAYER
        );
        assert_eq!(
            offset_of!(ID3D12InfoQueueVtbl, set_message_count_limit) / PTR,
            slots::INFO_QUEUE_SET_MESSAGE_COUNT_LIMIT
        );
        assert_eq!(
            offset_of!(ID3D12InfoQueueVtbl, clear_stored_messages) / PTR,
            slots::INFO_QUEUE_CLEAR_STORED_MESSAGES
        );
        assert_eq!(
            offset_of!(ID3D12InfoQueueVtbl, get_message) / PTR,
            slots::INFO_QUEUE_GET_MESSAGE
        );
        assert_eq!(
            offset_of!(ID3D12InfoQueueVtbl, get_num_stored_messages) / PTR,
            slots::INFO_QUEUE_GET_NUM_STORED_MESSAGES
        );
        assert_eq!(
            offset_of!(ID3D12InfoQueueVtbl, get_mute_debug_output) / PTR,
            37
        );
        assert_eq!(
            offset_of!(ID3D12CommandAllocatorVtbl, reset) / PTR,
            slots::COMMAND_ALLOCATOR_RESET
        );
    }

    #[test]
    fn device_slot_offsets_match_proxy_cpp() {
        assert_eq!(
            offset_of!(ID3D12DeviceVtbl, create_command_queue) / PTR,
            slots::DEV_CREATE_COMMAND_QUEUE
        );
        assert_eq!(
            offset_of!(ID3D12DeviceVtbl, create_graphics_pipeline_state) / PTR,
            slots::DEV_CREATE_GRAPHICS_PIPELINE_STATE
        );
        assert_eq!(
            offset_of!(ID3D12DeviceVtbl, create_compute_pipeline_state) / PTR,
            slots::DEV_CREATE_COMPUTE_PIPELINE_STATE
        );
        assert_eq!(
            offset_of!(ID3D12DeviceVtbl, create_command_list) / PTR,
            slots::DEV_CREATE_COMMAND_LIST
        );
        assert_eq!(
            offset_of!(ID3D12DeviceVtbl, check_feature_support) / PTR,
            slots::DEV_CHECK_FEATURE_SUPPORT
        );
        assert_eq!(
            offset_of!(ID3D12DeviceVtbl, create_descriptor_heap) / PTR,
            slots::DEV_CREATE_DESCRIPTOR_HEAP
        );
        assert_eq!(
            offset_of!(ID3D12DeviceVtbl, create_root_signature) / PTR,
            slots::DEV_CREATE_ROOT_SIGNATURE
        );
        assert_eq!(
            offset_of!(ID3D12DeviceVtbl, create_constant_buffer_view) / PTR,
            slots::DEV_CREATE_CONSTANT_BUFFER_VIEW
        );
        assert_eq!(
            offset_of!(ID3D12DeviceVtbl, create_shader_resource_view) / PTR,
            slots::DEV_CREATE_SHADER_RESOURCE_VIEW
        );
        assert_eq!(
            offset_of!(ID3D12DeviceVtbl, create_unordered_access_view) / PTR,
            slots::DEV_CREATE_UNORDERED_ACCESS_VIEW
        );
        assert_eq!(
            offset_of!(ID3D12DeviceVtbl, create_committed_resource) / PTR,
            slots::DEV_CREATE_COMMITTED_RESOURCE
        );
        assert_eq!(
            offset_of!(ID3D12DeviceVtbl, create_placed_resource) / PTR,
            slots::DEV_CREATE_PLACED_RESOURCE
        );
        assert_eq!(
            offset_of!(ID3D12DeviceVtbl, create_reserved_resource) / PTR,
            slots::DEV_CREATE_RESERVED_RESOURCE
        );
        assert_eq!(
            offset_of!(ID3D12DeviceVtbl, create_command_signature) / PTR,
            slots::DEV_CREATE_COMMAND_SIGNATURE
        );
        assert_eq!(
            offset_of!(ID3D12DeviceVtbl, get_adapter_luid) / PTR,
            slots::DEV_GET_ADAPTER_LUID
        );
        assert_eq!(
            offset_of!(ID3D12Device1Vtbl, create_pipeline_library) / PTR,
            slots::DEV_CREATE_PIPELINE_LIBRARY
        );
        assert_eq!(
            offset_of!(ID3D12Device2Vtbl, create_pipeline_state) / PTR,
            slots::DEV_CREATE_PIPELINE_STATE
        );
        assert_eq!(
            offset_of!(ID3D12Device6Vtbl, set_background_processing_mode) / PTR,
            slots::DEV_SET_BACKGROUND_PROCESSING_MODE
        );
        assert_eq!(
            offset_of!(ID3D12Device4Vtbl, create_command_list1) / PTR,
            slots::DEV_CREATE_COMMAND_LIST1
        );
        assert_eq!(
            offset_of!(ID3D12Device4Vtbl, create_committed_resource1) / PTR,
            slots::DEV_CREATE_COMMITTED_RESOURCE1
        );
        assert_eq!(
            offset_of!(ID3D12Device8Vtbl, create_committed_resource2) / PTR,
            slots::DEV_CREATE_COMMITTED_RESOURCE2
        );
        assert_eq!(
            offset_of!(ID3D12Device8Vtbl, create_placed_resource1) / PTR,
            slots::DEV_CREATE_PLACED_RESOURCE1
        );
        assert_eq!(
            offset_of!(ID3D12Device9Vtbl, create_command_queue1) / PTR,
            slots::DEV_CREATE_COMMAND_QUEUE1
        );
        assert_eq!(offset_of!(ID3D12ResourceVtbl, map) / PTR, 8);
        assert_eq!(offset_of!(ID3D12ResourceVtbl, unmap) / PTR, 9);
        assert_eq!(offset_of!(ID3D12ResourceVtbl, get_desc) / PTR, 10);
        assert_eq!(offset_of!(ID3D12ResourceVtbl, get_gpu_virtual_address) / PTR, 11);
        assert_eq!(offset_of!(ID3D12ResourceVtbl, get_heap_properties) / PTR, 14);
        assert_eq!(offset_of!(ID3D12HeapVtbl, get_desc) / PTR, 8);
        assert_eq!(offset_of!(ID3D12DescriptorHeapVtbl, get_desc) / PTR, 8);
        assert_eq!(
            offset_of!(
                ID3D12DescriptorHeapVtbl,
                get_cpu_descriptor_handle_for_heap_start
            ) / PTR,
            9
        );
        assert_eq!(
            offset_of!(
                ID3D12DescriptorHeapVtbl,
                get_gpu_descriptor_handle_for_heap_start
            ) / PTR,
            10
        );
        assert_eq!(offset_of!(ID3D12FenceVtbl, get_completed_value) / PTR, 8);
        assert_eq!(offset_of!(ID3D12FenceVtbl, set_event_on_completion) / PTR, 9);
        assert_eq!(offset_of!(ID3D12FenceVtbl, signal) / PTR, 10);
        assert_eq!(
            offset_of!(
                ID3D12VersionedRootSignatureDeserializerVtbl,
                get_root_signature_desc_at_version
            ) / PTR,
            3
        );
        assert_eq!(
            offset_of!(
                ID3D12VersionedRootSignatureDeserializerVtbl,
                get_unconverted_root_signature_desc
            ) / PTR,
            4
        );
        assert_eq!(
            offset_of!(ID3D12PipelineStateVtbl, get_cached_blob) / PTR,
            slots::PSO_GET_CACHED_BLOB
        );
        assert_eq!(
            offset_of!(IDXGIAdapterVtbl, get_desc) / PTR,
            slots::DXGI_ADAPTER_GET_DESC
        );
        assert_eq!(
            offset_of!(IDXGIAdapterVtbl, check_interface_support) / PTR,
            slots::DXGI_ADAPTER_CHECK_INTERFACE_SUPPORT
        );
        assert_eq!(
            offset_of!(IDXGIFactory4Vtbl, enum_adapter_by_luid) / PTR,
            slots::DXGI_FACTORY4_ENUM_ADAPTER_BY_LUID
        );
        assert_eq!(
            offset_of!(IDXGIFactory2Vtbl, create_swap_chain_for_hwnd) / PTR,
            slots::DXGI_FACTORY2_CREATE_SWAP_CHAIN_FOR_HWND
        );
        assert_eq!(
            offset_of!(ID3D12DeviceVtbl, create_command_allocator) / PTR,
            slots::DEV_CREATE_COMMAND_ALLOCATOR
        );
        assert_eq!(
            offset_of!(ID3D12DeviceVtbl, create_fence) / PTR,
            slots::DEV_CREATE_FENCE
        );
        assert_eq!(
            offset_of!(ID3D12DeviceVtbl, get_device_removed_reason) / PTR,
            slots::DEV_GET_DEVICE_REMOVED_REASON
        );
    }

    #[test]
    fn id3d12_device4_create_command_list1_contract() {
        // Windows SDK 10.0.26100.0 `d3d12.h`: `ID3D12Device4Vtbl` inherits the
        // 51 slots (0..=50) of `ID3D12Device3` and `CreateCommandList1` is slot 51.
        assert_eq!(slots::DEV_CREATE_COMMAND_LIST1, 51);
        assert_eq!(size_of::<ID3D12Device3Vtbl>(), 51 * PTR);
        assert_eq!(
            offset_of!(ID3D12Device3Vtbl, enqueue_make_resident) / PTR,
            50
        );
        assert_eq!(
            offset_of!(ID3D12Device4Vtbl, create_command_list1) / PTR,
            51
        );
        assert_eq!(
            offset_of!(ID3D12Device4Vtbl, create_protected_resource_session) / PTR,
            52
        );
        assert_eq!(
            offset_of!(ID3D12Device4Vtbl, create_committed_resource1) / PTR,
            53
        );

        // Compile-time ABI check: slot 51 must be
        // HRESULT (STDMETHODCALLTYPE *)(ID3D12Device4*, UINT, D3D12_COMMAND_LIST_TYPE,
        //                               D3D12_COMMAND_LIST_FLAGS, REFIID, void**).
        #[allow(dead_code)]
        fn signature_matches(vtbl: &ID3D12Device4Vtbl) {
            let _: unsafe extern "system" fn(
                *mut ID3D12Device4,
                u32,
                D3D12CommandListType,
                D3D12CommandListFlags,
                *const GUID,
                *mut *mut c_void,
            ) -> HRESULT = vtbl.create_command_list1;
        }
    }

    #[test]
    fn command_list_slot_offsets_match_proxy_cpp() {
        assert_eq!(offset_of!(ID3D12GraphicsCommandListVtbl, close) / PTR, slots::CL_CLOSE);
        assert_eq!(offset_of!(ID3D12GraphicsCommandListVtbl, reset) / PTR, slots::CL_RESET);
        assert_eq!(
            offset_of!(ID3D12GraphicsCommandListVtbl, clear_state) / PTR,
            slots::CL_CLEAR_STATE
        );
        assert_eq!(
            offset_of!(ID3D12GraphicsCommandListVtbl, draw_instanced) / PTR,
            slots::CL_DRAW_INSTANCED
        );
        assert_eq!(
            offset_of!(ID3D12GraphicsCommandListVtbl, draw_indexed_instanced) / PTR,
            slots::CL_DRAW_INDEXED_INSTANCED
        );
        assert_eq!(
            offset_of!(ID3D12GraphicsCommandListVtbl, dispatch) / PTR,
            slots::CL_DISPATCH
        );
        assert_eq!(
            offset_of!(ID3D12GraphicsCommandListVtbl, copy_buffer_region) / PTR,
            slots::CL_COPY_BUFFER_REGION
        );
        assert_eq!(
            offset_of!(ID3D12GraphicsCommandListVtbl, copy_texture_region) / PTR,
            slots::CL_COPY_TEXTURE_REGION
        );
        assert_eq!(
            offset_of!(ID3D12GraphicsCommandListVtbl, copy_resource) / PTR,
            slots::CL_COPY_RESOURCE
        );
        assert_eq!(
            offset_of!(ID3D12GraphicsCommandListVtbl, ia_set_primitive_topology) / PTR,
            slots::CL_IA_SET_PRIMITIVE_TOPOLOGY
        );
        assert_eq!(
            offset_of!(ID3D12GraphicsCommandListVtbl, set_pipeline_state) / PTR,
            slots::CL_SET_PIPELINE_STATE
        );
        assert_eq!(
            offset_of!(ID3D12GraphicsCommandListVtbl, resource_barrier) / PTR,
            slots::CL_RESOURCE_BARRIER
        );
        assert_eq!(
            offset_of!(ID3D12GraphicsCommandListVtbl, set_compute_root_signature) / PTR,
            slots::CL_SET_COMPUTE_ROOT_SIGNATURE
        );
        assert_eq!(
            offset_of!(ID3D12GraphicsCommandListVtbl, set_graphics_root_signature) / PTR,
            slots::CL_SET_GRAPHICS_ROOT_SIGNATURE
        );
        assert_eq!(
            offset_of!(ID3D12GraphicsCommandListVtbl, set_compute_root_descriptor_table) / PTR,
            slots::CL_SET_COMPUTE_ROOT_DESCRIPTOR_TABLE
        );
        assert_eq!(
            offset_of!(ID3D12GraphicsCommandListVtbl, set_graphics_root_descriptor_table) / PTR,
            slots::CL_SET_GRAPHICS_ROOT_DESCRIPTOR_TABLE
        );
        assert_eq!(
            offset_of!(ID3D12GraphicsCommandListVtbl, set_compute_root_32bit_constant) / PTR,
            slots::CL_SET_COMPUTE_ROOT_32BIT_CONSTANT
        );
        assert_eq!(
            offset_of!(ID3D12GraphicsCommandListVtbl, set_graphics_root_32bit_constant) / PTR,
            slots::CL_SET_GRAPHICS_ROOT_32BIT_CONSTANT
        );
        assert_eq!(
            offset_of!(ID3D12GraphicsCommandListVtbl, set_compute_root_32bit_constants) / PTR,
            slots::CL_SET_COMPUTE_ROOT_32BIT_CONSTANTS
        );
        assert_eq!(
            offset_of!(ID3D12GraphicsCommandListVtbl, set_graphics_root_32bit_constants) / PTR,
            slots::CL_SET_GRAPHICS_ROOT_32BIT_CONSTANTS
        );
        assert_eq!(
            offset_of!(ID3D12GraphicsCommandListVtbl, set_compute_root_constant_buffer_view) / PTR,
            slots::CL_SET_COMPUTE_ROOT_CBV
        );
        assert_eq!(
            offset_of!(ID3D12GraphicsCommandListVtbl, set_graphics_root_constant_buffer_view) / PTR,
            slots::CL_SET_GRAPHICS_ROOT_CBV
        );
        assert_eq!(
            offset_of!(ID3D12GraphicsCommandListVtbl, set_compute_root_shader_resource_view) / PTR,
            slots::CL_SET_COMPUTE_ROOT_SRV
        );
        assert_eq!(
            offset_of!(ID3D12GraphicsCommandListVtbl, set_graphics_root_shader_resource_view) / PTR,
            slots::CL_SET_GRAPHICS_ROOT_SRV
        );
        assert_eq!(
            offset_of!(ID3D12GraphicsCommandListVtbl, set_compute_root_unordered_access_view) / PTR,
            slots::CL_SET_COMPUTE_ROOT_UAV
        );
        assert_eq!(
            offset_of!(ID3D12GraphicsCommandListVtbl, set_graphics_root_unordered_access_view) / PTR,
            slots::CL_SET_GRAPHICS_ROOT_UAV
        );
        assert_eq!(
            offset_of!(ID3D12GraphicsCommandListVtbl, ia_set_index_buffer) / PTR,
            slots::CL_IA_SET_INDEX_BUFFER
        );
        assert_eq!(
            offset_of!(ID3D12GraphicsCommandListVtbl, ia_set_vertex_buffers) / PTR,
            slots::CL_IA_SET_VERTEX_BUFFERS
        );
        assert_eq!(
            offset_of!(ID3D12GraphicsCommandListVtbl, clear_unordered_access_view_uint) / PTR,
            slots::CL_CLEAR_UAV_UINT
        );
        assert_eq!(
            offset_of!(ID3D12GraphicsCommandListVtbl, clear_unordered_access_view_float) / PTR,
            slots::CL_CLEAR_UAV_FLOAT
        );
        assert_eq!(
            offset_of!(ID3D12GraphicsCommandListVtbl, execute_indirect) / PTR,
            slots::CL_EXECUTE_INDIRECT
        );
        assert_eq!(
            offset_of!(ID3D12GraphicsCommandListVtbl, resolve_subresource) / PTR,
            slots::CL_RESOLVE_SUBRESOURCE
        );
        assert_eq!(
            offset_of!(ID3D12GraphicsCommandListVtbl, rs_set_viewports) / PTR,
            slots::CL_RS_SET_VIEWPORTS
        );
        assert_eq!(
            offset_of!(ID3D12GraphicsCommandListVtbl, rs_set_scissor_rects) / PTR,
            slots::CL_RS_SET_SCISSOR_RECTS
        );
        assert_eq!(
            offset_of!(ID3D12GraphicsCommandListVtbl, om_set_blend_factor) / PTR,
            slots::CL_OM_SET_BLEND_FACTOR
        );
        assert_eq!(
            offset_of!(ID3D12GraphicsCommandListVtbl, om_set_stencil_ref) / PTR,
            slots::CL_OM_SET_STENCIL_REF
        );
        assert_eq!(
            offset_of!(ID3D12GraphicsCommandListVtbl, execute_bundle) / PTR,
            slots::CL_EXECUTE_BUNDLE
        );
        assert_eq!(
            offset_of!(ID3D12GraphicsCommandListVtbl, set_descriptor_heaps) / PTR,
            slots::CL_SET_DESCRIPTOR_HEAPS
        );
        assert_eq!(
            offset_of!(ID3D12GraphicsCommandListVtbl, om_set_render_targets) / PTR,
            slots::CL_OM_SET_RENDER_TARGETS
        );
        assert_eq!(
            offset_of!(ID3D12GraphicsCommandListVtbl, clear_depth_stencil_view) / PTR,
            slots::CL_CLEAR_DEPTH_STENCIL_VIEW
        );
        assert_eq!(
            offset_of!(ID3D12GraphicsCommandListVtbl, clear_render_target_view) / PTR,
            slots::CL_CLEAR_RENDER_TARGET_VIEW
        );
        assert_eq!(
            offset_of!(ID3D12GraphicsCommandListVtbl, discard_resource) / PTR,
            slots::CL_DISCARD_RESOURCE
        );
        assert_eq!(
            offset_of!(ID3D12GraphicsCommandListVtbl, begin_query) / PTR,
            slots::CL_BEGIN_QUERY
        );
        assert_eq!(
            offset_of!(ID3D12GraphicsCommandListVtbl, end_query) / PTR,
            slots::CL_END_QUERY
        );
        assert_eq!(
            offset_of!(ID3D12GraphicsCommandListVtbl, resolve_query_data) / PTR,
            slots::CL_RESOLVE_QUERY_DATA
        );
        assert_eq!(
            offset_of!(ID3D12GraphicsCommandListVtbl, set_predication) / PTR,
            slots::CL_SET_PREDICATION
        );
        assert_eq!(
            offset_of!(ID3D12GraphicsCommandList4Vtbl, begin_render_pass) / PTR,
            slots::CL_BEGIN_RENDER_PASS
        );
        assert_eq!(
            offset_of!(ID3D12GraphicsCommandList4Vtbl, end_render_pass) / PTR,
            slots::CL_END_RENDER_PASS
        );
        assert_eq!(
            offset_of!(ID3D12GraphicsCommandList6Vtbl, dispatch_mesh) / PTR,
            slots::CL_DISPATCH_MESH
        );
        assert_eq!(
            offset_of!(ID3D12GraphicsCommandList7Vtbl, barrier) / PTR,
            slots::CL_BARRIER
        );
    }

    #[test]
    fn enhanced_barrier_slot_and_layouts_match_sdk() {
        // Windows SDK 10.0.26100.0 `d3d12.h`: `ID3D12GraphicsCommandList7` inherits
        // the 80 slots (0..=79) of `ID3D12GraphicsCommandList6`; `Barrier` is slot 80.
        assert_eq!(slots::CL_BARRIER, 80);
        assert_eq!(
            offset_of!(ID3D12GraphicsCommandList7Vtbl, barrier) / PTR,
            80
        );
        assert_eq!(size_of::<ID3D12GraphicsCommandList7Vtbl>(), 81 * PTR);

        // Compile-time ABI check: `void Barrier(UINT32, const D3D12_BARRIER_GROUP*)`.
        #[allow(dead_code)]
        fn signature_matches(vtbl: &ID3D12GraphicsCommandList7Vtbl) {
            let _: unsafe extern "system" fn(
                *mut ID3D12GraphicsCommandList7,
                u32,
                *const D3D12BarrierGroup,
            ) = vtbl.barrier;
        }

        // `D3D12_BARRIER_GROUP` = { Type, NumBarriers, union { pGlobal | pTexture | pBuffer } }.
        assert_eq!(size_of::<D3D12GlobalBarrier>(), 16);
        assert_eq!(size_of::<D3D12TextureBarrier>(), 64);
        assert_eq!(size_of::<D3D12BufferBarrier>(), 40);
        assert_eq!(size_of::<D3D12BarrierSubresourceRange>(), 24);
        assert_eq!(size_of::<D3D12BarrierGroup>(), 16);
        assert_eq!(offset_of!(D3D12BarrierGroup, num_barriers), 4);
        assert_eq!(offset_of!(D3D12BarrierGroup, barriers), 8);
    }

    #[test]
    fn queue_pipeline_lib_and_factory_slot_offsets() {
        assert_eq!(
            offset_of!(ID3D12CommandQueueVtbl, execute_command_lists) / PTR,
            slots::QUEUE_EXECUTE_COMMAND_LISTS
        );
        assert_eq!(
            offset_of!(ID3D12CommandQueueVtbl, signal) / PTR,
            slots::QUEUE_SIGNAL
        );
        assert_eq!(
            offset_of!(ID3D12CommandQueueVtbl, wait) / PTR,
            slots::QUEUE_WAIT
        );
        assert_eq!(
            offset_of!(ID3D12PipelineLibraryVtbl, store_pipeline) / PTR,
            slots::PL_STORE_PIPELINE
        );
        assert_eq!(
            offset_of!(ID3D12PipelineLibraryVtbl, load_graphics_pipeline) / PTR,
            slots::PL_LOAD_GRAPHICS_PIPELINE
        );
        assert_eq!(
            offset_of!(ID3D12PipelineLibraryVtbl, load_compute_pipeline) / PTR,
            slots::PL_LOAD_COMPUTE_PIPELINE
        );
        assert_eq!(
            offset_of!(ID3D12PipelineLibraryVtbl, get_serialized_size) / PTR,
            slots::PL_GET_SERIALIZED_SIZE
        );
        assert_eq!(
            offset_of!(ID3D12PipelineLibraryVtbl, serialize) / PTR,
            slots::PL_SERIALIZE
        );
        assert_eq!(
            offset_of!(ID3D12PipelineLibrary1Vtbl, load_pipeline) / PTR,
            slots::PL_LOAD_PIPELINE
        );
        assert_eq!(
            offset_of!(ID3D12DeviceFactoryVtbl, create_device) / PTR,
            slots::FACTORY_CREATE_DEVICE
        );
        assert_eq!(
            offset_of!(ID3D12SDKConfiguration1Vtbl, create_device_factory) / PTR,
            slots::SDK_CREATE_DEVICE_FACTORY
        );
    }
}
