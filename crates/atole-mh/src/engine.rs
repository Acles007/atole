//! Core Mesh/Amplification Shader emulation engine.
//!
//! Mirrors `refs/mesh-hybrid-cpp/src/proxy/emu.cpp`:
//! - `handle_create_mesh_pipeline_state` (stand-in PSO cache, `pipeline_lib.bin`
//!   -> `pso_cache.bin` v2 -> cold compile, lazy FALLBACK)
//! - `handle_dispatch_mesh` (`MS` `FAST_R16_DIRECT`/`FAST_R16_COMPACTED`/`FALLBACK`,
//!   `AS + MS`, `LINE` topology, dirty-tracking)
//! - `handle_execute_indirect_mesh` (up to 64 args, `pCountBuffer` GPU pre-pass,
//!   prefix args, multi-queue fail-safe)
//! - `flush_emu_state_if_active`, `on_cl_reset`, `handle_execute_command_lists`

use core::ffi::c_void;
use core::ptr;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI8, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows_sys::Win32::System::Threading::{CreateEventW, ResetEvent, WaitForSingleObject};

use mh_abi::hash::{
    compute_layout_hash, compute_stream_fast_hash, fast_hash64, fnv1a64, sha256_u64, LayoutKey,
    LAYOUT_POLICY_NEEDS_LOWER16,
};
use mh_abi::meta_index::{entry_flags as mi_flags, MetaIndexQuery, MetaIndexTable, NO_BLOB};
use mh_abi::pipeline_lib::make_pipeline_key;
use mh_abi::pso_cache::{compute_gfx_aux_hash, is_safe_pod_gfx_subobject, PsoStage};
use mh_abi::registry::{
    is_fallback_required, MregClassification, MregFlags, MregOutputTopology, ResolveReasonBits,
    CONVERT_ABI_CURRENT,
};
use mh_d3d12_raw::guids::{
    IID_ID3D12_COMMAND_SIGNATURE, IID_ID3D12_DEVICE, IID_ID3D12_FENCE,
    IID_ID3D12_PIPELINE_STATE, IID_ID3D12_QUERY_HEAP, IID_ID3D12_ROOT_SIGNATURE,
};
use mh_d3d12_raw::types::{
    D3D12CachedPipelineState, D3D12CommandSignatureDesc, D3D12ComputePipelineStateDesc,
    D3D12GpuDescriptorHandle, D3D12GpuVirtualAddress, D3D12HeapFlags, D3D12HeapProperties,
    D3D12HeapType, D3D12IndexBufferView, D3D12IndirectArgConstant,
    D3D12IndirectArgRootDescriptor, D3D12IndirectArgumentDesc, D3D12IndirectArgumentDescUnion,
    D3D12PipelineStateStreamDesc, D3D12PrimitiveTopology, D3D12QueryHeapDesc, D3D12QueryType,
    D3D12Range, D3D12ResourceBarrier,
    D3D12ResourceBarrierUnion, D3D12ResourceDesc, D3D12ResourceFlags, D3D12ResourceStates,
    D3D12ResourceTransitionBarrier, D3D12ResourceUavBarrier, D3D12RootConstants,
    D3D12RootDescriptor1, D3D12RootParameter1, D3D12RootParameter1Union,
    D3D12RootSignatureDesc1, D3D12ShaderBytecode, D3D12VersionedRootSignatureDesc,
    D3D12VersionedRootSignatureDescUnion, D3D12_FENCE_FLAG_NONE, D3D12_HEAP_TYPE_DEFAULT,
    D3D12_HEAP_TYPE_READBACK, D3D12_HEAP_TYPE_UPLOAD, D3D12_INDIRECT_ARGUMENT_TYPE_CONSTANT,
    D3D12_INDIRECT_ARGUMENT_TYPE_CONSTANT_BUFFER_VIEW, D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH,
    D3D12_INDIRECT_ARGUMENT_TYPE_DRAW_INDEXED,
    D3D12_INDIRECT_ARGUMENT_TYPE_SHADER_RESOURCE_VIEW,
    D3D12_INDIRECT_ARGUMENT_TYPE_UNORDERED_ACCESS_VIEW,
    D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_AS, D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_CACHED_PSO,
    D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_FLAGS,
    D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_INPUT_LAYOUT,
    D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_MS,
    D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PRIMITIVE_TOPOLOGY,
    D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PS, D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_ROOT_SIGNATURE,
    D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_VS, D3D12_PRIMITIVE_TOPOLOGY_TYPE_LINE,
    D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE, D3D12_QUERY_HEAP_TYPE_TIMESTAMP,
    D3D12_QUERY_TYPE_TIMESTAMP, D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
    D3D12_RESOURCE_BARRIER_FLAG_NONE, D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
    D3D12_RESOURCE_BARRIER_TYPE_UAV, D3D12_RESOURCE_DIMENSION_BUFFER,
    D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_FLAG_NONE,
    D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_DEST,
    D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_GENERIC_READ,
    D3D12_RESOURCE_STATE_INDEX_BUFFER, D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT,
    D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
    D3D12_ROOT_DESCRIPTOR_FLAG_DATA_VOLATILE, D3D12_ROOT_DESCRIPTOR_FLAG_NONE,
    D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS, D3D12_ROOT_PARAMETER_TYPE_SRV,
    D3D12_ROOT_PARAMETER_TYPE_UAV, D3D12_ROOT_SIGNATURE_FLAG_NONE, D3D12_SHADER_VISIBILITY_ALL,
    D3D_PRIMITIVE_TOPOLOGY_LINELIST, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST,
    D3D_ROOT_SIGNATURE_VERSION_1_1, DXGI_FORMAT_R16_UINT, DXGI_FORMAT_R32_UINT, E_FAIL,
    E_INVALIDARG,
};
use mh_d3d12_raw::vtables::{
    ID3D12CommandList, ID3D12CommandQueue, ID3D12CommandSignature, ID3D12Device, ID3D12Device2,
    ID3D12Fence, ID3D12GraphicsCommandList, ID3D12GraphicsCommandList6, ID3D12PipelineState,
    ID3D12QueryHeap, ID3D12Resource, ID3D12RootSignature, ID3DBlob,
};
use mh_d3d12_raw::{ComPtr, DxcSession, RealD3D12, GUID, HRESULT};
use mh_dxil::dxbc::{null_vs_bytecode, shader_needs_native16};
use mh_dxil::meta::{
    extract_ms_meta_from_dxbc, MsMeta, K_AS_DISPATCH_ARGS_OFFSET, K_AS_HEADER_OFFSET,
    K_DRAW_ARGS_OFFSET, K_EMU_VS_PARAMS_OFFSET, K_INDIRECT_COUNT_OFFSET, K_MAX_FAST_GROUPS,
    K_META_HEADER_SIZE, K_META_MAGIC, K_META_VERSION, K_SCRATCH_CAP, K_SCRATCH_TOTAL,
    VARIANT_FLAG_AVAILABLE, VARIANT_FLAG_COMPACTED, VARIANT_FLAG_INDEX_ONLY,
    VARIANT_FLAG_INDEX_R16, VARIANT_FLAG_NAN_FREE_FAST, VARIANT_FLAG_NAN_SANITIZED,
    VARIANT_FLAG_PACKED_ATTR,
};

use crate::cache::{
    auto_fast_enabled, bundle_parity_compatible, cached_bundle_exists, capture_enabled,
    capture_log, capture_pso, convert_or_load_bundle, get_paths, get_pipeline_library_ptr,
    get_pso_cache_state, global_registry, hr_symbolic_name, init_pso_cache_locked,
    is_device_removed_hr, is_pso_variant_failed, load_fallback_bundle_for_parity,
    log_driver_pso_failure, lookup_cached_pso, lower_ps_if_needed, mark_pso_variant_failed,
    packed_attr_enabled, pso_stage_name, query_adapter_dedicated_vram, queue_shader_sidecar,
    removed_reason_field, should_log_pso_failure_detail, trace_cl_rs_event, trace_roots_enabled,
    trace_roots_event, write_failure_json, write_gfx_state_sidecar_if_missing,
    ConvertBundleRequest, FallbackBundleExpectation,
};
use crate::logic::{
    analyze_command_signature, assign_upload_slot_execution, barrier_fusion_enabled_from_env,
    choose_variant_for_pso, compute_chunk_dims, compute_indirect_batch_range,
    count_prep_chunk_groups, effective_scratch_pool_mb, find_free_scratch_base,
    indirect_norm_range, is_cacheable_pso_failure_hr, min_inflight_upload_fence,
    pack_fast_udiv_magic, plan_cs_emission_order, plan_upload_growth,
    release_reserved_upload_slot, reserve_upload_ring_existing, scratch_batch_full,
    scratch_owner_active, scratch_owner_should_drain, scratch_owner_should_release_unsubmitted,
    scratch_owner_should_seal, scratch_pool_base_max, scratch_pool_candidates_mb,
    scratch_pool_fast_slot_count, scratch_pool_total_bytes, tier0_mode_from_env,
    upload_ring_has_reserved, valid_bytecode_length, validate_auto_fast_variant,
    validate_fallback_variant, validate_fast_variant,
    validate_prefix_args_against_root_params, CommandSignatureLayout, FallbackCheckInput,
    FastCheckInput, FastReject, IndirectArgDescInput, IndirectArgType, RootParamSigInfo,
    ScratchSlotAlloc, SCRATCH_FAST_SLOT_STRIDE, SCRATCH_FUSION_BATCH_CAP, Tier0Mode,
    UploadSlotRef, VariantChoice,
};
use crate::root_sig::{ensure_rs_variants, get_rs_info, RsParamLayout};
use crate::standin::{is_supported_pso_riid, EmuStandInPso};
use crate::stream::{inspect_stream_bytes, sanitize_gfx_pipeline_flags, AlignedStreamBuf, StreamView};
use crate::topo_cache::{
    build_topo_deps_key_into, current_inv_snapshot, is_upload_heap_va, note_topo_dynamic_skip,
    notify_pso_released, plan_topo_miss, resolve_topo_deps, sanitize_resolved_index_count,
    topo_cache_budget_bytes, topo_cache_enabled, try_promote_pending_rb, TopoCacheStore,
    TopoCompactor, TopoDeps, TopoDynamicSig, TopoGpuEntry, TopoMissPlan, TopoRbHandle,
    TopologyCacheKey, COMPACT_IB_HLSL, COMPACT_MAX_COUNT_SLOTS,
};
use crate::track::{
    any_emu_active, any_pending_dispatches, find_cl_state, get_cl_state, set_emu_active,
    set_has_pending_dispatches, BindState, BoundRootArg, ClState, PendingDispatch, RootArg,
    ShrinkCbCacheEntry, EMU_SCRATCH_READ, SCRATCH_NO_SLOT,
};

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------
const UPLOAD_SLOTS: u32 = 4096;
const UPLOAD_SLOT_BYTES: u64 = 256;
/// Maximum number of upload ring blocks (4096 slots each, 32 MiB total).
/// Growth is lazy when the in-flight window exceeds the current capacity;
/// once the cap is reached reservations degrade gracefully (partial accepted,
/// callers never duplicate/partially draw a chunk).
const UPLOAD_MAX_BLOCKS: usize = 32;
/// Bounded wait budget when all upload slots / scratch owners are held by
/// in-flight submitted GPU work whose fence has not completed yet.
const FENCE_WAIT_BUDGET_MS: u64 = 2000;
const FENCE_WAIT_POLL_US: u64 = 100;
/// Generous bounded wait when pacing blocks a new submission behind an
/// uncompleted in-flight cap slot (never hangs the game thread forever).
const PACING_WAIT_BUDGET_MS: u64 = 5_000;
const PACING_WAIT_SLICE_MS: u32 = 500;
/// Dims payload (`[nx, ny, nz, 0, magic_x, magic_y, 0, 0]`) lives at +128 B
/// inside each 256-byte upload slot; compact-mode off data lives at +0 B.
const UPLOAD_DIMS_OFFSET: u64 = 128;
const UPLOAD_DIMS_U32_OFFSET: usize = (UPLOAD_DIMS_OFFSET / 4) as usize;
const UPLOAD_SLOT_U32S: usize = (UPLOAD_SLOT_BYTES / 4) as usize;
const EMU_OFF_DWORDS: u32 = 6;
const TIER0_MAX_GROUPS: u32 = 65535;
/// Upper bound on TopologyCache chunks planned per dispatch (bounded
/// pre-allocation; larger grids fall back to the generic FAST path).
const MAX_TOPO_BATCH_CHUNKS: u64 = 4096;
const MAX_INDIRECT_COMMANDS: u32 = 4096;
const MAX_INDIRECT_RECORD_STRIDE: u32 = 512;
const INDIRECT_NORM_BYTES: u64 = (MAX_INDIRECT_COMMANDS as u64) * (MAX_INDIRECT_RECORD_STRIDE as u64);

/// Monotonic event counter for `topo_cache=hit|miss` logs (suffix `seq=<n>`)
/// so capture dedupe does not drop identical events.
static TOPO_CACHE_SEQ: AtomicU64 = AtomicU64::new(0);
static TOPO_EB_SKIP_LOGS: AtomicU64 = AtomicU64::new(0);
static TOPO_RESOLVED_CLAMP_LOGS: AtomicU64 = AtomicU64::new(0);
static UPLOAD_SKIP_CHUNK_LOGS: AtomicU64 = AtomicU64::new(0);
static SCRATCH_CLAMPED_COUNT: AtomicU64 = AtomicU64::new(0);

/// Records an infeasible scratch allocation (never silently truncates).
/// Increments [`debug_scratch_clamped`] and emits a CAPTURE=1 `warn` event.
fn note_scratch_clamped(reason: &str, used_idx_bytes: u64) {
    let n = SCRATCH_CLAMPED_COUNT.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
    if capture_enabled() && (n <= 16 || n.is_multiple_of(4096)) {
        capture_log(
            "warn",
            &format!(
                "scratch_clamped reason={reason} used_idx_bytes={used_idx_bytes} cap={} total_clamped={n}",
                K_SCRATCH_CAP
            ),
        );
    }
}

/// Total number of infeasible scratch allocations observed (`scratch_clamped`).
pub fn debug_scratch_clamped() -> u64 {
    SCRATCH_CLAMPED_COUNT.load(Ordering::Acquire)
}

/// Resets diagnostic scratch counters (clamped/allocation failures).
pub fn debug_reset_scratch_stats() {
    SCRATCH_CLAMPED_COUNT.store(0, Ordering::Release);
}

fn log_topo_skipped_enhanced_barriers() {
    let n = TOPO_EB_SKIP_LOGS.fetch_add(1, Ordering::Relaxed);
    if capture_enabled() && (n < 16 || n.is_multiple_of(4096)) {
        capture_log(
            "warn",
            "emu: TopologyCache omitido (enhanced_barriers); fallback a FAST dinamico",
        );
    }
}

fn log_topo_resolved_clamped(resolved: u32, max_indices: u32) {
    let n = TOPO_RESOLVED_CLAMP_LOGS.fetch_add(1, Ordering::Relaxed);
    if capture_enabled() && (n < 16 || n.is_multiple_of(4096)) {
        capture_log(
            "warn",
            &format!(
                "emu: TopologyCache resolved_index_count fuera de rango (resolved={resolved} max={max_indices}); se usa max_indices"
            ),
        );
    }
}

fn log_upload_slots_exhausted(skipped: u64, total: u64) {
    let n = UPLOAD_SKIP_CHUNK_LOGS.fetch_add(1, Ordering::Relaxed);
    if capture_enabled() && (n < 16 || n.is_multiple_of(4096)) {
        capture_log(
            "warn",
            &format!(
                "emu: upload ring sin slots suficientes (skipped_chunks={skipped} total_chunks={total}); dibujando solo chunks con slot"
            ),
        );
    }
}
const INDIRECT_DRAW_REC_BYTES: u64 = 1024;
const INDIRECT_COUNT_THREADS: u32 = 64;
const INDIRECT_COUNT_MAX_GROUPS: u32 = 65535;
const DRAW_INDEXED_ARG_BYTES: u64 = 20;
const SCRATCH_SLOT_STRIDE: u64 = SCRATCH_FAST_SLOT_STRIDE;

/// Test/diagnostic override for barrier fusion (`None` = env/auto). Lets GPU
/// integration tests exercise both modes in one process.
pub fn set_barrier_fusion_override(value: Option<bool>) {
    BARRIER_FUSION_OVERRIDE.store(
        match value {
            Some(true) => 1,
            Some(false) => 0,
            None => -1,
        },
        Ordering::Release,
    );
}

static BARRIER_FUSION_OVERRIDE: AtomicI8 = AtomicI8::new(-1);

fn barrier_fusion_enabled() -> bool {
    match BARRIER_FUSION_OVERRIDE.load(Ordering::Acquire) {
        1 => return true,
        0 => return false,
        _ => {}
    }
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        let val = std::env::var("MESH_HYBRID_BARRIER_FUSION").ok();
        barrier_fusion_enabled_from_env(val.as_deref())
    })
}

fn tier0_mode() -> Tier0Mode {
    static MODE: OnceLock<Tier0Mode> = OnceLock::new();
    *MODE.get_or_init(|| {
        let val = std::env::var("MESH_HYBRID_TIER0").ok();
        tier0_mode_from_env(val.as_deref())
    })
}

/// Policy gate for Tier-0 direct pull-VS emission.
/// `Off` -> never; `Force` -> always (when artifacts are ready);
/// `Auto` -> FAST preferred: Tier-0 stays opt-in until its per-vertex
/// pull cost beats the indexed FAST path on real workloads.
fn tier0_enabled() -> bool {
    match tier0_mode() {
        Tier0Mode::Off => false,
        Tier0Mode::Force => true,
        Tier0Mode::Auto => false,
    }
}

#[inline]
fn profile_gpu_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var("MESH_HYBRID_PROFILE_GPU")
            .ok()
            .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("on"))
    })
}

const PROF_SLOTS: u32 = 256;
const PROF_TIMESTAMPS_PER_SAMPLE: u32 = 4;

struct GpuProfiler {
    tried: bool,
    ok: bool,
    heap: Option<ComPtr<ID3D12QueryHeap>>,
    readback: Option<ComPtr<ID3D12Resource>>,
    readback_ptr: *const u64,
    next_slot: u32,
    pending: Vec<(u32, u64, u32, u32, u32, bool)>,
    freq: u64,
    samples_done: u64,
    sum_cs_us: f64,
    sum_barrier_us: f64,
    sum_vs_ps_us: f64,
    sum_total_us: f64,
    last_dims: (u32, u32, u32, bool),
}

impl Default for GpuProfiler {
    fn default() -> Self {
        Self {
            tried: false,
            ok: false,
            heap: None,
            readback: None,
            readback_ptr: ptr::null(),
            next_slot: 0,
            pending: Vec::new(),
            freq: 0,
            samples_done: 0,
            sum_cs_us: 0.0,
            sum_barrier_us: 0.0,
            sum_vs_ps_us: 0.0,
            sum_total_us: 0.0,
            last_dims: (0, 0, 0, false),
        }
    }
}

impl GpuProfiler {
    // SAFETY: Caller holds `EmuDevice` lock; `dev` is live and `create_buf` is unhooked original.
    unsafe fn ensure_init(&mut self, dev: *mut ID3D12Device, create_buf: FnCreateBuffer) -> bool {
        if self.tried {
            return self.ok;
        }
        self.tried = true;
        let desc = D3D12QueryHeapDesc {
            typ: D3D12_QUERY_HEAP_TYPE_TIMESTAMP,
            count: PROF_SLOTS * PROF_TIMESTAMPS_PER_SAMPLE,
            node_mask: 0,
        };
        let mut raw_heap: *mut c_void = ptr::null_mut();
        // SAFETY: `dev` is live and `desc` is valid.
        let hr = unsafe {
            ((*(*dev).vtbl).create_query_heap)(dev, &desc, &IID_ID3D12_QUERY_HEAP, &mut raw_heap)
        };
        if hr < 0 || raw_heap.is_null() {
            let msg = format!("[gpu_prof] create_query_heap failed hr={hr:#x}");
            eprintln!("{msg}");
            if capture_enabled() {
                capture_log("warn", &msg);
            }
            return false;
        }
        // SAFETY: Newly created COM query heap owned by `ComPtr`.
        let heap = unsafe { ComPtr::from_raw(raw_heap as *mut ID3D12QueryHeap) };
        let rb_bytes = u64::from(PROF_SLOTS) * u64::from(PROF_TIMESTAMPS_PER_SAMPLE) * 8;
        let mut raw_rb: *mut ID3D12Resource = ptr::null_mut();
        // SAFETY: `dev` is live and `create_buf` is unhooked original.
        let hr_rb = unsafe {
            create_buf(
                dev,
                D3D12_HEAP_TYPE_READBACK,
                rb_bytes,
                D3D12_RESOURCE_FLAG_NONE,
                D3D12_RESOURCE_STATE_COPY_DEST,
                &mut raw_rb,
            )
        };
        if hr_rb < 0 || raw_rb.is_null() {
            let msg = format!("[gpu_prof] create readback failed hr={hr_rb:#x}");
            eprintln!("{msg}");
            if capture_enabled() {
                capture_log("warn", &msg);
            }
            return false;
        }
        // SAFETY: Newly created COM readback buffer owned by `ComPtr`.
        let rb = unsafe { ComPtr::from_raw(raw_rb) }.unwrap();
        let mut mapped: *mut c_void = ptr::null_mut();
        let range = D3D12Range {
            begin: 0,
            end: rb_bytes as usize,
        };
        // SAFETY: `rb` is a live READBACK buffer of `rb_bytes`.
        let hr_map = unsafe { ((*(*rb.as_ptr()).vtbl).map)(rb.as_ptr(), 0, &range, &mut mapped) };
        if hr_map < 0 || mapped.is_null() {
            let msg = format!("[gpu_prof] map readback failed hr={hr_map:#x}");
            eprintln!("{msg}");
            if capture_enabled() {
                capture_log("warn", &msg);
            }
            return false;
        }
        self.heap = heap;
        self.readback = Some(rb);
        self.readback_ptr = mapped as *const u64;
        self.ok = true;
        true
    }

    fn alloc_slot(&mut self) -> Option<u32> {
        if !self.ok {
            return None;
        }
        let slot = self.next_slot;
        self.next_slot = (self.next_slot + 1) % PROF_SLOTS;
        Some(slot)
    }

    // SAFETY: Caller holds `EmuDevice` lock; `completed` comes from the device fence.
    unsafe fn harvest(&mut self, completed: u64, freq: u64) {
        if freq != 0 {
            self.freq = freq;
        }
        let eff_freq = if freq != 0 { freq } else { self.freq };
        if !self.ok || eff_freq == 0 || self.readback_ptr.is_null() || self.pending.is_empty() {
            return;
        }
        let us_per_tick = 1_000_000.0 / (eff_freq as f64);
        let mut i = 0;
        while i < self.pending.len() {
            let (slot, fv, nx, ny, nz, fused) = self.pending[i];
            if fv > completed {
                i += 1;
                continue;
            }
            self.pending.swap_remove(i);
            let base = (slot as usize) * (PROF_TIMESTAMPS_PER_SAMPLE as usize);
            // SAFETY: Fence `fv <= completed`, so GPU finished writing these 4 u64 slots.
            let (t0, t1, t2, t3) = unsafe {
                (
                    *self.readback_ptr.add(base),
                    *self.readback_ptr.add(base + 1),
                    *self.readback_ptr.add(base + 2),
                    *self.readback_ptr.add(base + 3),
                )
            };
            if self.samples_done == 0 {
                let raw_msg = format!(
                    "[gpu_prof_raw] slot={slot} fv={fv} completed={completed} freq={eff_freq} dims={nx}x{ny}x{nz} fused={fused} t=[{t0},{t1},{t2},{t3}]"
                );
                eprintln!("{raw_msg}");
                if capture_enabled() {
                    capture_log("info", &raw_msg);
                }
            }
            if t3 >= t0 && t1 >= t0 && t2 >= t1 && t3 >= t2 && t0 != 0 {
                let cs_us = (t1 - t0) as f64 * us_per_tick;
                let bar_us = (t2 - t1) as f64 * us_per_tick;
                let vs_us = (t3 - t2) as f64 * us_per_tick;
                let tot_us = (t3 - t0) as f64 * us_per_tick;
                if self.last_dims != (nx, ny, nz, fused) {
                    self.samples_done = 0;
                    self.sum_cs_us = 0.0;
                    self.sum_barrier_us = 0.0;
                    self.sum_vs_ps_us = 0.0;
                    self.sum_total_us = 0.0;
                    self.last_dims = (nx, ny, nz, fused);
                }
                self.samples_done += 1;
                self.sum_cs_us += cs_us;
                self.sum_barrier_us += bar_us;
                self.sum_vs_ps_us += vs_us;
                self.sum_total_us += tot_us;
                if self.samples_done == 1 || self.samples_done.is_multiple_of(32) || self.pending.is_empty() {
                    let n = self.samples_done as f64;
                    let msg = format!(
                        "[gpu_prof] dims={}x{}x{} fused={} n={} avg_cs_us={:.3} avg_bar_us={:.3} avg_vs_ps_us={:.3} avg_total_us={:.3}",
                        nx,
                        ny,
                        nz,
                        fused,
                        self.samples_done,
                        self.sum_cs_us / n,
                        self.sum_barrier_us / n,
                        self.sum_vs_ps_us / n,
                        self.sum_total_us / n
                    );
                    eprintln!("{msg}");
                    if capture_enabled() {
                        capture_log("info", &msg);
                    }
                }
            }
        }
    }
}

const K_SCRATCH_READ: D3D12ResourceStates = EMU_SCRATCH_READ;

const K_NORM_READ_STATE: D3D12ResourceStates = D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT
    | D3D12_RESOURCE_STATE_COPY_SOURCE
    | D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE;

/// Combined read state required by the emulated ExecuteIndirect loop when the
/// game argument buffer is the source of records (`count_buf == null`): the
/// emulated CS/AS reads it via root SRV, ExecuteIndirect consumes it as
/// argument/count buffer, and prefix copies read it as CopySource.
#[inline]
fn indirect_args_read_state(
    count_is_null: bool,
    has_prefix: bool,
    args_heap: D3D12HeapType,
) -> Option<D3D12ResourceStates> {
    if !count_is_null || args_heap == D3D12_HEAP_TYPE_UPLOAD {
        return None;
    }
    let mut st = D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT
        | D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE;
    if has_prefix {
        st |= D3D12_RESOURCE_STATE_COPY_SOURCE;
    }
    Some(st)
}

// ---------------------------------------------------------------------------
// Unhooked COM callback tables supplied by `mh-proxy`
// ---------------------------------------------------------------------------
pub type FnCreateComputePso = unsafe extern "system" fn(
    *mut ID3D12Device,
    *const D3D12ComputePipelineStateDesc,
    *const GUID,
    *mut *mut c_void,
) -> HRESULT;
pub type FnCreateGfxPso = unsafe extern "system" fn(
    *mut ID3D12Device2,
    *const D3D12PipelineStateStreamDesc,
    *const GUID,
    *mut *mut c_void,
) -> HRESULT;
pub type FnCreateBuffer = unsafe extern "system" fn(
    *mut ID3D12Device,
    D3D12HeapType,
    u64,
    D3D12ResourceFlags,
    D3D12ResourceStates,
    *mut *mut ID3D12Resource,
) -> HRESULT;
pub type FnCreateRootSignature = unsafe extern "system" fn(
    *mut ID3D12Device,
    u32,
    *const c_void,
    usize,
    *const GUID,
    *mut *mut c_void,
) -> HRESULT;
pub type FnCreateCommandSignature = unsafe extern "system" fn(
    *mut ID3D12Device,
    *const D3D12CommandSignatureDesc,
    *mut ID3D12RootSignature,
    *const GUID,
    *mut *mut c_void,
) -> HRESULT;

#[derive(Clone, Copy, Default)]
pub struct EmuDeviceOps {
    pub create_compute_pso: Option<FnCreateComputePso>,
    pub create_gfx_pso: Option<FnCreateGfxPso>,
    pub create_buffer: Option<FnCreateBuffer>,
    pub create_root_signature: Option<FnCreateRootSignature>,
    pub create_command_signature: Option<FnCreateCommandSignature>,
}

#[derive(Clone, Copy, Default)]
pub struct EmuClOps {
    pub resource_barrier:
        Option<unsafe extern "system" fn(*mut ID3D12GraphicsCommandList, u32, *const D3D12ResourceBarrier)>,
    pub set_pipeline_state:
        Option<unsafe extern "system" fn(*mut ID3D12GraphicsCommandList, *mut c_void)>,
    pub set_compute_rs:
        Option<unsafe extern "system" fn(*mut ID3D12GraphicsCommandList, *mut c_void)>,
    pub set_graphics_rs:
        Option<unsafe extern "system" fn(*mut ID3D12GraphicsCommandList, *mut c_void)>,
    pub set_compute_table:
        Option<unsafe extern "system" fn(*mut ID3D12GraphicsCommandList, u32, D3D12GpuDescriptorHandle)>,
    pub set_graphics_table:
        Option<unsafe extern "system" fn(*mut ID3D12GraphicsCommandList, u32, D3D12GpuDescriptorHandle)>,
    pub set_compute_consts:
        Option<unsafe extern "system" fn(*mut ID3D12GraphicsCommandList, u32, u32, *const c_void, u32)>,
    pub set_graphics_consts:
        Option<unsafe extern "system" fn(*mut ID3D12GraphicsCommandList, u32, u32, *const c_void, u32)>,
    pub set_compute_cbv:
        Option<unsafe extern "system" fn(*mut ID3D12GraphicsCommandList, u32, D3D12GpuVirtualAddress)>,
    pub set_graphics_cbv:
        Option<unsafe extern "system" fn(*mut ID3D12GraphicsCommandList, u32, D3D12GpuVirtualAddress)>,
    pub set_compute_srv:
        Option<unsafe extern "system" fn(*mut ID3D12GraphicsCommandList, u32, D3D12GpuVirtualAddress)>,
    pub set_graphics_srv:
        Option<unsafe extern "system" fn(*mut ID3D12GraphicsCommandList, u32, D3D12GpuVirtualAddress)>,
    pub set_compute_uav:
        Option<unsafe extern "system" fn(*mut ID3D12GraphicsCommandList, u32, D3D12GpuVirtualAddress)>,
    pub set_graphics_uav:
        Option<unsafe extern "system" fn(*mut ID3D12GraphicsCommandList, u32, D3D12GpuVirtualAddress)>,
    pub ia_set_index_buffer:
        Option<unsafe extern "system" fn(*mut ID3D12GraphicsCommandList, *const D3D12IndexBufferView)>,
    pub ia_set_primitive_topology:
        Option<unsafe extern "system" fn(*mut ID3D12GraphicsCommandList, D3D12PrimitiveTopology)>,
    pub dispatch:
        Option<unsafe extern "system" fn(*mut ID3D12GraphicsCommandList, u32, u32, u32)>,
    pub draw_indexed_instanced:
        Option<unsafe extern "system" fn(*mut ID3D12GraphicsCommandList, u32, u32, u32, i32, u32)>,
    pub draw_instanced:
        Option<unsafe extern "system" fn(*mut ID3D12GraphicsCommandList, u32, u32, u32, u32)>,
    pub execute_indirect: Option<
        unsafe extern "system" fn(
            *mut ID3D12GraphicsCommandList,
            *mut c_void,
            u32,
            *mut c_void,
            u64,
            *mut c_void,
            u64,
        ),
    >,
    pub copy_buffer_region: Option<
        unsafe extern "system" fn(*mut ID3D12GraphicsCommandList, *mut c_void, u64, *mut c_void, u64, u64),
    >,
    pub end_query: Option<
        unsafe extern "system" fn(*mut ID3D12GraphicsCommandList, *mut ID3D12QueryHeap, D3D12QueryType, u32),
    >,
    pub resolve_query_data: Option<
        unsafe extern "system" fn(
            *mut ID3D12GraphicsCommandList,
            *mut ID3D12QueryHeap,
            D3D12QueryType,
            u32,
            u32,
            *mut ID3D12Resource,
            u64,
        ),
    >,
    pub create_buffer: Option<FnCreateBuffer>,
    pub create_command_signature: Option<FnCreateCommandSignature>,
    pub create_compute_pso: Option<FnCreateComputePso>,
    pub create_gfx_pso: Option<FnCreateGfxPso>,
    pub create_root_signature: Option<FnCreateRootSignature>,
}

pub type PfnQueueExecuteCommandLists =
    unsafe extern "system" fn(*mut ID3D12CommandQueue, u32, *const *mut ID3D12CommandList);

// ---------------------------------------------------------------------------
// Global device capability state
// ---------------------------------------------------------------------------
fn native16_map() -> &'static RwLock<HashMap<usize, bool>> {
    static M: OnceLock<RwLock<HashMap<usize, bool>>> = OnceLock::new();
    M.get_or_init(|| RwLock::new(HashMap::new()))
}

/// Queries `D3D12_FEATURE_D3D12_OPTIONS3` (`BarycentricsSupported`, feature id
/// `21`, 20-byte struct, `i32` flag at offset 16) once per device and caches
/// the result. Devices without the feature report unsupported.
///
/// # Safety
/// `dev` must be null or a live `ID3D12Device*`.
pub unsafe fn device_barycentrics_supported(dev: *mut ID3D12Device) -> bool {
    if dev.is_null() {
        return false;
    }
    let key = dev as usize;
    if let Ok(g) = barycentrics_map().read() {
        if let Some(&v) = g.get(&key) {
            return v;
        }
    }
    let mut buf = [0u8; 20];
    // SAFETY: `dev` is a live `ID3D12Device*` and `buf` is a writable 20-byte
    // `D3D12_FEATURE_DATA_D3D12_OPTIONS3` as required by feature id 21.
    let hr = unsafe {
        ((*(*dev).vtbl).check_feature_support)(dev, 21, buf.as_mut_ptr() as *mut c_void, 20)
    };
    let supported = hr >= 0
        && i32::from_le_bytes([buf[16], buf[17], buf[18], buf[19]]) != 0;
    if let Ok(mut g) = barycentrics_map().write() {
        g.insert(key, supported);
    }
    supported
}

fn barycentrics_map() -> &'static RwLock<HashMap<usize, bool>> {
    static M: OnceLock<RwLock<HashMap<usize, bool>>> = OnceLock::new();
    M.get_or_init(|| RwLock::new(HashMap::new()))
}

/// Mix applied to `gfx_aux_hash` / pipeline keys when the GFX pixel shader was
/// sanitized (barycentrics stripped), avoiding collisions with original blobs.
const SANITIZED_PS_AUX_MIX: u64 = 0x9e37_79b9_7f4a_7c15;

/// Returns sanitized PS DXBC bytes only when the device lacks barycentrics
/// support, the PS declares `SV_Barycentrics` and `mh_dxil` strips it.
fn sanitize_ps_for_device(dev: *mut ID3D12Device, ps_bytes: &[u8]) -> Option<Arc<[u8]>> {
    // SAFETY: `dev` is a live device supplied by the caller of the PSO hook.
    if ps_bytes.is_empty() || unsafe { device_barycentrics_supported(dev) } {
        return None;
    }
    if !mh_dxil::dxbc_requires_barycentrics(ps_bytes) {
        return None;
    }
    crate::cache::sanitize_ps_barycentrics_bytes(ps_bytes)
}

pub fn set_device_native16(dev: *mut ID3D12Device, supported: bool) {
    if dev.is_null() {
        return;
    }
    if let Ok(mut g) = native16_map().write() {
        g.insert(dev as usize, supported);
    }
}

pub fn get_device_native16(dev: *mut ID3D12Device) -> bool {
    if dev.is_null() {
        return false;
    }
    native16_map()
        .read()
        .ok()
        .and_then(|g| g.get(&(dev as usize)).copied())
        .unwrap_or(false)
}

/// Preloads `pipeline_lib.bin` and `pso_cache.bin` v2 into RAM on device creation.
///
/// # Safety
/// `dev` must be a valid live `ID3D12Device*`.
// SAFETY: Caller guarantees `dev` is a valid live `ID3D12Device*`.
pub unsafe fn on_device_created(dev: *mut ID3D12Device) {
    if dev.is_null() {
        return;
    }
    if let Some(cell) = get_pso_cache_state(dev as usize) {
        if let Ok(mut g) = cell.lock() {
            // SAFETY: Caller guarantees `dev` is a live `ID3D12Device*`.
            unsafe { init_pso_cache_locked(dev, &mut g) };
        }
    }
}

/// Called by the proxy when a device is destroyed/released: releases all
/// retired `TopologyCache` values and clears per-CL TopologyCache accounting so
/// no COM `Release()` is deferred past device teardown.
pub fn on_device_destroyed(dev: *mut c_void) {
    crate::track::clear_all_cl_topo_accounting();
    let key = dev as usize;
    if key == 0 {
        return;
    }
    if let Ok(mut g) = native16_map().write() {
        g.remove(&key);
    }
    if let Ok(mut g) = barycentrics_map().write() {
        g.remove(&key);
    }
    if let Some(slot) = find_emu_device(key) {
        // Serialize with `handle_execute_command_lists` (which holds
        // `submit_mu` and may wait on `pacing_event` outside `inner`) before
        // closing the event handle, then clear under `inner`.
        let _submit_guard = slot.submit_mu.lock().unwrap_or_else(|p| p.into_inner());
        let mut d = slot.inner.lock().unwrap_or_else(|p| p.into_inner());
        d.topo_cache.clear_pending_release();
        d.close_pacing_event();
    }
}

/// Per-stage emulation ownership flags for command list `cl`:
/// `(graphics_dirty, compute_dirty)` from a single lookup + lock.
pub fn cl_stage_emu_flags(cl: *mut c_void) -> (bool, bool) {
    if cl.is_null() {
        return (false, false);
    }
    let Some(arc) = find_cl_state(cl as usize) else {
        return (false, false);
    };
    let flags = match arc.lock() {
        Ok(s) => (s.graphics_state_dirty, s.compute_state_dirty),
        Err(p) => {
            let s = p.into_inner();
            (s.graphics_state_dirty, s.compute_state_dirty)
        }
    };
    flags
}

/// `true` when emulation owns un-restored graphics driver state on `cl`.
pub fn cl_emu_graphics_active(cl: *mut c_void) -> bool {
    cl_stage_emu_flags(cl).0
}

/// `true` when emulation owns un-restored compute driver state on `cl`.
pub fn cl_emu_compute_active(cl: *mut c_void) -> bool {
    cl_stage_emu_flags(cl).1
}

/// Returns whether emulation currently owns (has mutated) driver state on
/// command list `cl` (compatibility helper: graphics || compute dirty). Used
/// by `mh-proxy` hooks to defer host root-parameter updates while emulation
/// state is active without forcing a flush/restore.
pub fn cl_emu_active(cl: *mut c_void) -> bool {
    let (g, c) = cl_stage_emu_flags(cl);
    g || c
}

// ---------------------------------------------------------------------------
// EmuPso & global O(1) stand-in lookup
// ---------------------------------------------------------------------------
#[derive(Default)]
struct VariantInfo {
    available: bool,
    cs: Option<ComPtr<ID3D12PipelineState>>,
    gfx: Option<ComPtr<ID3D12PipelineState>>,
    max_prims: u32,
    max_verts: u32,
    vertex_bytes: u32,
    max_groups: u32,
    idx_region: u32,
    compacted: bool,
    index_r16: bool,
}

#[derive(Default)]
struct Tier0Info {
    available: bool,
    gfx: Option<ComPtr<ID3D12PipelineState>>,
    max_prims: u32,
}

struct DeferredFallback {
    attempted: bool,
    lazy_load_from_disk: bool,
    dev: *mut ID3D12Device2,
    compute_rs: *mut ID3D12RootSignature,
    base_stream: AlignedStreamBuf,
    ps_bytes: Vec<u8>,
    cs_bytes: Vec<u8>,
    vs_bytes: Vec<u8>,
    layout_hash: u64,
    bundle_crc: u32,
    packed_attr: bool,
    max_prims: u32,
    max_verts: u32,
    vertex_bytes: u32,
    max_groups: u32,
    idx_region: u32,
    gfx_aux_hash: u64,
    pod_safe: bool,
    is_line: bool,
    orig_rs_flags: u32,
    gfx_rs_flags: u32,
}

struct EmuPso {
    layout_hash: u64,
    mesh_group_id: u64,
    #[allow(dead_code)]
    ms_hash64: u64,
    #[allow(dead_code)]
    root_sig_hash64: u64,
    has_entry: bool,
    entry_index_size: u32,
    entry_uvi_size: u32,
    rejected: bool,
    auto_fast: bool,
    has_as: bool,
    is_line: bool,
    game_rs: usize,
    gfx_rs: *mut ID3D12RootSignature,
    compute_rs: *mut ID3D12RootSignature,
    rs_params: Arc<[RsParamLayout]>,
    rs_param_sig_info: Arc<[RootParamSigInfo]>,
    emu_uav: i32,
    emu_srv: i32,
    emu_args_gfx: i32,
    emu_args_compute: i32,
    emu_off_gfx: i32,
    emu_off_compute: i32,
    off_is_cbv: bool,
    gfx_param_map: Arc<[i32]>,
    compute_param_map: Arc<[i32]>,
    gfx_cbv_shrink: Arc<[(u32, u32)]>,
    /// Optional real dummy compute PSO retained when no existing variant PSO
    /// pointer is safe to hand back as the game-visible pipeline state.
    #[allow(dead_code)]
    extra_stand_pso: Option<ComPtr<ID3D12PipelineState>>,
    as_cs_pso: Option<ComPtr<ID3D12PipelineState>>,
    fast: VariantInfo,
    fallback: VariantInfo,
    deferred_fallback: Option<DeferredFallback>,
    tier0: Tier0Info,
    /// Saved raw MS DXBC for lazy `static_topo` analysis on first `DispatchMesh`
    /// (zero DXIL parsing during `CreatePipelineState` / `ColdStart`).
    ms_dxbc_for_topo: Option<Vec<u8>>,
    topo_deps: Option<TopoDeps>,
}

// SAFETY: Always accessed behind `Mutex<EmuPso>` inside process-lifetime leaked memory.
unsafe impl Send for EmuPso {}
// SAFETY: Always accessed behind `Mutex<EmuPso>` inside process-lifetime leaked memory.
unsafe impl Sync for EmuPso {}

type PsoMap = RwLock<HashMap<usize, &'static Mutex<EmuPso>>>;

/// Monotonic generation bumped whenever `pso_map` entries are inserted or
/// removed so `ClState` cached `EmuPso` pointers can be validated cheaply.
static PSO_MAP_GEN: AtomicU64 = AtomicU64::new(1);

fn pso_map() -> &'static PsoMap {
    static M: OnceLock<&'static PsoMap> = OnceLock::new();
    M.get_or_init(|| Box::leak(Box::new(RwLock::new(HashMap::new()))))
}

#[inline]
fn pso_map_generation() -> u64 {
    PSO_MAP_GEN.load(Ordering::Acquire)
}

fn find_emu_pso(pso: usize) -> Option<&'static Mutex<EmuPso>> {
    if pso == 0 {
        return None;
    }
    pso_map().read().ok()?.get(&pso).copied()
}

/// O(1) check whether a COM `ID3D12PipelineState*` is a stand-in created by `mh-emu`.
#[inline]
pub fn is_emu_pso(pso: *mut c_void) -> bool {
    if pso.is_null() {
        return false;
    }
    find_emu_pso(pso as usize).is_some()
}

/// Pure parser for `MESH_HYBRID_SYNTHETIC_STANDIN` (opt-in only).
#[inline]
pub fn parse_synthetic_standin(value: Option<&str>) -> bool {
    value.is_some_and(|v| {
        let t = v.trim();
        t == "1" || t.eq_ignore_ascii_case("true") || t.eq_ignore_ascii_case("yes") || t.eq_ignore_ascii_case("on")
    })
}

/// Returns `true` only when `MESH_HYBRID_SYNTHETIC_STANDIN=1` (default off).
#[inline]
pub fn synthetic_standin_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        parse_synthetic_standin(std::env::var("MESH_HYBRID_SYNTHETIC_STANDIN").ok().as_deref())
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StandInCandidate {
    FastGfx,
    FastCs,
    FallbackGfx,
    FallbackCs,
    AsCs,
    Tier0Gfx,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StandinPolicyChoice {
    Real(StandInCandidate, usize),
    Dummy,
    /// No usable real candidate and no dummy compute root signature available:
    /// the full path must build a real PSO from the original stream (null_vs).
    FallbackStream,
}

fn collect_standin_candidates(e: &EmuPso) -> Vec<(StandInCandidate, usize)> {
    let mut v = Vec::with_capacity(6);
    if let Some(p) = e.fast.gfx.as_ref() {
        v.push((StandInCandidate::FastGfx, p.as_ptr() as usize));
    }
    if let Some(p) = e.fast.cs.as_ref() {
        v.push((StandInCandidate::FastCs, p.as_ptr() as usize));
    }
    if let Some(p) = e.fallback.gfx.as_ref() {
        v.push((StandInCandidate::FallbackGfx, p.as_ptr() as usize));
    }
    if let Some(p) = e.fallback.cs.as_ref() {
        v.push((StandInCandidate::FallbackCs, p.as_ptr() as usize));
    }
    if let Some(p) = e.as_cs_pso.as_ref() {
        v.push((StandInCandidate::AsCs, p.as_ptr() as usize));
    }
    if let Some(p) = e.tier0.gfx.as_ref() {
        v.push((StandInCandidate::Tier0Gfx, p.as_ptr() as usize));
    }
    v
}

fn choose_standin_policy(
    candidates: &[(StandInCandidate, usize)],
    collides: impl Fn(usize) -> bool,
) -> StandinPolicyChoice {
    const PREFERENCE: [StandInCandidate; 6] = [
        StandInCandidate::FastGfx,
        StandInCandidate::FastCs,
        StandInCandidate::FallbackGfx,
        StandInCandidate::FallbackCs,
        StandInCandidate::AsCs,
        StandInCandidate::Tier0Gfx,
    ];
    for kind in PREFERENCE {
        let Some(&(_, addr)) = candidates.iter().find(|(c, _)| *c == kind) else {
            continue;
        };
        if addr != 0 && !collides(addr) {
            return StandinPolicyChoice::Real(kind, addr);
        }
    }
    StandinPolicyChoice::Dummy
}

/// Chooses between an existing variant PSO, a dummy compute PSO, or degrading to
/// the original-stream `null_vs` real PSO fallback.
fn choose_standin_policy_ext(
    candidates: &[(StandInCandidate, usize)],
    collides: impl Fn(usize) -> bool,
    riid_supported: bool,
    dummy_available: bool,
) -> StandinPolicyChoice {
    if !riid_supported {
        return StandinPolicyChoice::FallbackStream;
    }
    match choose_standin_policy(candidates, collides) {
        StandinPolicyChoice::Real(kind, addr) => StandinPolicyChoice::Real(kind, addr),
        StandinPolicyChoice::Dummy if dummy_available => StandinPolicyChoice::Dummy,
        _ => StandinPolicyChoice::FallbackStream,
    }
}

const DUMMY_CS_HLSL: &str = "[numthreads(1,1,1)]\nvoid main() {}\n";

fn minimal_dummy_cs() -> Option<&'static [u8]> {
    static CS: OnceLock<Option<Vec<u8>>> = OnceLock::new();
    CS.get_or_init(|| {
        let dxc = DxcSession::discover().ok()?;
        dxc.compile_hlsl(DUMMY_CS_HLSL, "cs_6_0", "main")
            .ok()
            .filter(|b| !b.is_empty())
    })
    .as_deref()
}

// SAFETY: `dev` and `compute_rs` must be live COM objects; `ops` holds unhooked originals.
unsafe fn create_dummy_compute_pso(
    dev: *mut ID3D12Device,
    compute_rs: *mut ID3D12RootSignature,
    cs_hint: Option<&[u8]>,
    ops: &EmuDeviceOps,
) -> Option<ComPtr<ID3D12PipelineState>> {
    let create_cs = ops.create_compute_pso?;
    if dev.is_null() || compute_rs.is_null() {
        return None;
    }
    let try_one = |cs: &[u8]| -> (Option<ComPtr<ID3D12PipelineState>>, bool) {
        if cs.is_empty() {
            return (None, false);
        }
        let cd = D3D12ComputePipelineStateDesc {
            p_root_signature: compute_rs as *mut c_void,
            cs: D3D12ShaderBytecode {
                p_shader_bytecode: cs.as_ptr() as *const c_void,
                bytecode_length: cs.len(),
            },
            node_mask: 0,
            cached_pso: D3D12CachedPipelineState {
                p_cached_blob: ptr::null(),
                cached_blob_size_in_bytes: 0,
            },
            flags: 0,
        };
        let mut raw: *mut c_void = ptr::null_mut();
        // SAFETY: `dev`, `compute_rs`, and `cd` are valid for the synchronous call.
        let hr = unsafe { create_cs(dev, &cd, &IID_ID3D12_PIPELINE_STATE, &mut raw) };
        if hr < 0 || raw.is_null() {
            if !raw.is_null() {
                // SAFETY: Failed creation may still return an owning COM ref.
                unsafe {
                    drop(ComPtr::from_raw(raw as *mut ID3D12PipelineState));
                }
            }
            let eff_hr = if hr < 0 { hr } else { E_FAIL };
            // SAFETY: `dev` is live.
            unsafe {
                log_driver_pso_failure("dummy_compute", "live", eff_hr, dev, None);
            }
            // SAFETY: `dev` is live.
            let removed = unsafe { is_device_removed_hr(dev, eff_hr) };
            (None, removed)
        } else {
            // SAFETY: `create_cs` succeeded with `IID_ID3D12_PIPELINE_STATE`.
            (unsafe { ComPtr::from_raw(raw as *mut ID3D12PipelineState) }, false)
        }
    };
    if let Some(hint) = cs_hint {
        let (p, removed) = try_one(hint);
        if p.is_some() {
            return p;
        }
        if removed {
            return None;
        }
    }
    let min = minimal_dummy_cs()?;
    try_one(min).0
}

fn is_pso_pointer_collision(addr: usize, emu_id: usize) -> bool {
    if addr == 0 {
        return true;
    }
    match pso_map().read() {
        Ok(g) => match g.get(&addr) {
            None => false,
            Some(cell) => (*cell as *const Mutex<EmuPso> as usize) != emu_id,
        },
        Err(_) => true,
    }
}

fn register_pso_pointer(ptr: *mut c_void, emu_cell: &'static Mutex<EmuPso>) -> bool {
    let key = ptr as usize;
    if key == 0 {
        return false;
    }
    let emu_id = emu_cell as *const Mutex<EmuPso> as usize;
    if let Ok(mut g) = pso_map().write() {
        if let Some(&cell) = g.get(&key) {
            return (cell as *const Mutex<EmuPso> as usize) == emu_id;
        }
        g.insert(key, emu_cell);
        PSO_MAP_GEN.fetch_add(1, Ordering::AcqRel);
        true
    } else {
        false
    }
}

// SAFETY: `p` must be a live `ID3D12PipelineState` with a retainable COM refcount.
unsafe fn add_ref_pso(p: *mut ID3D12PipelineState) -> u32 {
    if p.is_null() {
        return 0;
    }
    // SAFETY: Caller guarantees `p` is a live COM PSO.
    unsafe { ((*(*p).vtbl).base.base.base.base.add_ref)(p as *mut _) }
}

// SAFETY: `p` must be a live `ID3D12PipelineState` with a caller-owned ref.
unsafe fn release_pso(p: *mut ID3D12PipelineState) {
    if p.is_null() {
        return;
    }
    // SAFETY: Caller guarantees `p` is a live COM PSO with one caller-owned ref.
    unsafe {
        ((*(*p).vtbl).base.base.base.base.release)(p as *mut _);
    }
}

// SAFETY: `raw` must be a live COM `IUnknown` (synthetic stand-in) with a caller-owned ref.
unsafe fn release_unknown(raw: *mut c_void) {
    if raw.is_null() {
        return;
    }
    let unk = raw as *mut mh_d3d12_raw::vtables::IUnknown;
    // SAFETY: Caller guarantees `unk` is a live COM object with one caller-owned ref.
    unsafe {
        ((*(*unk).vtbl).release)(unk);
    }
}

/// Selects and acquires the game-visible PSO handle for a newly created EmuPso.
///
/// By default this always returns a REAL driver `ID3D12PipelineState*` with one
/// extra caller-owned reference: either an existing variant PSO (preferring
/// `fast.gfx`, `fast.cs`, `fallback.gfx`, `fallback.cs`, `as_cs`, `tier0.gfx`)
/// or a freshly-created dummy compute PSO. The synthetic `EmuStandInPso` COM
/// wrapper is used only when `MESH_HYBRID_SYNTHETIC_STANDIN=1`.
///
/// # Safety
/// `dev`, `compute_rs`, and `gfx_rs` (if non-null) must be live COM objects;
/// `ops` must hold unhooked originals; `emu_cell` must be a leaked `'static`
/// mutex not yet registered in `pso_map`.
#[allow(clippy::too_many_arguments)]
unsafe fn acquire_standin_handle(
    emu_cell: &'static Mutex<EmuPso>,
    dev: *mut ID3D12Device,
    compute_rs: *mut ID3D12RootSignature,
    gfx_rs: *mut ID3D12RootSignature,
    riid_supported: bool,
    is_line: bool,
    cs_hint: Option<&[u8]>,
    ops: &EmuDeviceOps,
) -> Option<*mut c_void> {
    if synthetic_standin_enabled() && riid_supported && !gfx_rs.is_null() {
        // SAFETY: `dev` and `gfx_rs` are live COM objects and `EmuStandInPso`
        // retains references to both.
        let raw = unsafe { EmuStandInPso::new_raw(dev, gfx_rs, ops.create_gfx_pso, is_line) };
        if raw.is_null() {
            return None;
        }
        if register_pso_pointer(raw, emu_cell) {
            return Some(raw);
        }
        // SAFETY: `raw` is a live synthetic stand-in with ref_count == 1.
        unsafe { release_unknown(raw) };
        return None;
    }

    let emu_id = emu_cell as *const Mutex<EmuPso> as usize;
    let candidates = {
        let Ok(e) = emu_cell.lock() else {
            return None;
        };
        collect_standin_candidates(&e)
    };
    let dummy_available = !compute_rs.is_null() && ops.create_compute_pso.is_some();
    match choose_standin_policy_ext(
        &candidates,
        |addr| is_pso_pointer_collision(addr, emu_id),
        riid_supported,
        dummy_available,
    ) {
        StandinPolicyChoice::Real(_, addr) => {
            let p = addr as *mut ID3D12PipelineState;
            // SAFETY: Candidate is retained live by `emu_cell`.
            let n = unsafe { add_ref_pso(p) };
            if n == 0 {
                return None;
            }
            if !register_pso_pointer(p as *mut c_void, emu_cell) {
                // SAFETY: We just took one caller reference above.
                unsafe { release_pso(p) };
                return None;
            }
            Some(p as *mut c_void)
        }
        StandinPolicyChoice::Dummy => {
            // SAFETY: `dev`/`compute_rs` live (checked below) and `ops` unhooked originals.
            let dummy = unsafe { create_dummy_compute_pso(dev, compute_rs, cs_hint, ops) }?;
            let p = dummy.as_ptr();
            if is_pso_pointer_collision(p as usize, emu_id) {
                return None;
            }
            // SAFETY: `p` is a freshly-created live COM PSO.
            let n = unsafe { add_ref_pso(p) };
            if n == 0 {
                return None;
            }
            {
                let Ok(mut e) = emu_cell.lock() else {
                    // SAFETY: Release the caller reference taken above.
                    unsafe { release_pso(p) };
                    return None;
                };
                e.extra_stand_pso = Some(dummy);
            }
            if !register_pso_pointer(p as *mut c_void, emu_cell) {
                // SAFETY: Release the caller reference; `emu_cell` keeps the dummy alive.
                unsafe { release_pso(p) };
                return None;
            }
            Some(p as *mut c_void)
        }
        StandinPolicyChoice::FallbackStream => None,
    }
}

/// Builds a real driver PSO from the original game stream by replacing the
/// mesh/AS/VS/PS/cached/topology subobjects with `null_vs_bytecode()` and the
/// requested topology, keeping the stream's original root signature.
///
/// On success, `*out` receives the caller-owned reference returned by
/// `create_gfx`, the same pointer is registered in `pso_map` for `emu`, and an
/// extra retained reference is stored in `emu.extra_stand_pso` so the object
/// survives a later game `Release`.
///
/// # Safety
/// `dev2`, `riid`, and `out` must be valid per `CreatePipelineState`; `sv` must
/// stay alive for the duration of the call; `emu` must be a leaked `'static`
/// mutex; `create_gfx` must be the unhooked original.
#[allow(clippy::too_many_arguments)]
unsafe fn try_create_stream_fallback(
    emu: &'static Mutex<EmuPso>,
    dev2: *mut ID3D12Device2,
    sv: &StreamView,
    riid: *const GUID,
    out: *mut *mut c_void,
    is_line: bool,
    create_gfx: FnCreateGfxPso,
) -> Result<(), HRESULT> {
    let mut fallback_buf = AlignedStreamBuf::new();
    for it in &sv.items {
        // SAFETY: `it.ptr` spans `it.size` readable bytes inside the live caller stream.
        let raw = unsafe { core::slice::from_raw_parts(it.ptr, it.size) };
        match it.typ {
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_MS
            | D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_AS
            | D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PS
            | D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_VS
            | D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_CACHED_PSO
            | D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PRIMITIVE_TOPOLOGY => {}
            _ => fallback_buf.append_raw(raw),
        }
    }
    let null_vs = null_vs_bytecode();
    if null_vs.is_empty() {
        return Err(E_FAIL);
    }
    fallback_buf.append_subobj(
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_VS,
        D3D12ShaderBytecode {
            p_shader_bytecode: null_vs.as_ptr() as *const c_void,
            bytecode_length: null_vs.len(),
        },
    );
    fallback_buf.append_subobj(
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PRIMITIVE_TOPOLOGY,
        if is_line {
            D3D12_PRIMITIVE_TOPOLOGY_TYPE_LINE
        } else {
            D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE
        },
    );
    let sd = fallback_buf.as_mut_stream_desc();
    let mut raw_out: *mut c_void = ptr::null_mut();
    let mut used_cache = false;
    let stand_key = fnv1a64(fallback_buf.as_bytes()) ^ if is_line { 0x101 } else { 0 };
    let dev = dev2 as *mut ID3D12Device;

    // 1. Try cached stand-in blob (`pso_cache` source) if present.
    let cached_blob = get_pso_cache_state(dev2 as usize).and_then(|cell| {
        cell.lock().ok().and_then(|pst| {
            pst.stand_in_blobs
                .get(&stand_key)
                .filter(|b| !b.is_empty())
                .cloned()
        })
    });
    if let Some(blob) = cached_blob {
        let mut cached_buf = fallback_buf.clone();
        cached_buf.append_subobj(
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_CACHED_PSO,
            D3D12CachedPipelineState {
                p_cached_blob: blob.as_ptr() as *const c_void,
                cached_blob_size_in_bytes: blob.len(),
            },
        );
        let cd = cached_buf.as_mut_stream_desc();
        // SAFETY: `dev2`, `cd` (blob buffer and cached_buf stay alive), `riid`, and `raw_out` are valid.
        let hr = unsafe { create_gfx(dev2, &cd, riid, &mut raw_out) };
        if hr >= 0 && !raw_out.is_null() {
            used_cache = true;
        } else {
            if !raw_out.is_null() {
                // SAFETY: Failed creation may still return an owning COM ref.
                unsafe {
                    release_unknown(raw_out);
                }
                raw_out = ptr::null_mut();
            }
            let eff_hr = if hr < 0 { hr } else { E_FAIL };
            // SAFETY: `dev` is live.
            unsafe {
                log_driver_pso_failure("stream_fallback", "pso_cache", eff_hr, dev, None);
            }
            // SAFETY: `dev` is live.
            if unsafe { is_device_removed_hr(dev, eff_hr) } {
                return Err(eff_hr);
            }
        }
    }

    // 2. Live creation fallback.
    if !used_cache {
        // SAFETY: `dev2`, `sd`, `riid`, and `raw_out` are valid per CreatePipelineState contract.
        let hr = unsafe { create_gfx(dev2, &sd, riid, &mut raw_out) };
        if hr < 0 || raw_out.is_null() {
            if !raw_out.is_null() {
                // SAFETY: Failed creation may still return an owning COM ref.
                unsafe {
                    release_unknown(raw_out);
                }
            }
            let eff_hr = if hr < 0 { hr } else { E_FAIL };
            // SAFETY: `dev` is live.
            unsafe {
                log_driver_pso_failure("stream_fallback", "live", eff_hr, dev, None);
            }
            return Err(eff_hr);
        }
        // Best-effort: cache the driver's CachedPSO blob for future fallbacks
        // (parity with `emu.cpp` `standInBlobs`).
        let unk = raw_out as *mut mh_d3d12_raw::vtables::IUnknown;
        let mut pso_raw: *mut c_void = ptr::null_mut();
        // SAFETY: `raw_out` is a live COM object returned by `create_gfx`;
        // IID matches `ID3D12PipelineState`.
        let qhr = unsafe {
            ((*(*unk).vtbl).query_interface)(unk, &IID_ID3D12_PIPELINE_STATE, &mut pso_raw)
        };
        if qhr >= 0 && !pso_raw.is_null() {
            // SAFETY: QueryInterface returned an owning `ID3D12PipelineState`.
            if let Some(pso) = unsafe { ComPtr::from_raw(pso_raw as *mut ID3D12PipelineState) } {
                let mut cb_raw: *mut ID3DBlob = ptr::null_mut();
                // SAFETY: `pso` is live; slot 8 is `GetCachedBlob`.
                let chr =
                    unsafe { ((*(*pso.as_ptr()).vtbl).get_cached_blob)(pso.as_ptr(), &mut cb_raw) };
                if chr >= 0 && !cb_raw.is_null() {
                    // SAFETY: `GetCachedBlob` returned an owning `ID3DBlob`.
                    if let Some(cb) = unsafe { ComPtr::from_raw(cb_raw) } {
                        // SAFETY: `cb` is a live `ID3DBlob`.
                        let (p, n) = unsafe {
                            (
                                ((*(*cb.as_ptr()).vtbl).get_buffer_pointer)(cb.as_ptr())
                                    as *const u8,
                                ((*(*cb.as_ptr()).vtbl).get_buffer_size)(cb.as_ptr()),
                            )
                        };
                        if !p.is_null() && n > 0 {
                            // SAFETY: `p` is readable for `n` bytes while `cb` is alive.
                            let bytes = unsafe { core::slice::from_raw_parts(p, n) }.to_vec();
                            if let Some(cell) = get_pso_cache_state(dev2 as usize) {
                                if let Ok(mut pst) = cell.lock() {
                                    if pst.stand_in_blobs.len() < 256
                                        && !pst.stand_in_blobs.contains_key(&stand_key)
                                    {
                                        pst.stand_in_blobs.insert(stand_key, bytes);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    let p = raw_out as *mut ID3D12PipelineState;
    // Retain our own reference while keeping the caller's create reference in `*out`.
    // SAFETY: `p` is a live COM interface returned by `create_gfx`.
    let n = unsafe { add_ref_pso(p) };
    if n == 0 {
        // SAFETY: Release the caller reference; null `*out` so no dangling handle escapes.
        unsafe {
            release_pso(p);
            *out = ptr::null_mut();
        }
        return Err(E_FAIL);
    }
    // SAFETY: The AddRef above created one owning reference for this ComPtr.
    let Some(retained) = (unsafe { ComPtr::from_raw(p) }) else {
        // SAFETY: Release the caller reference (AddRef succeeded, so `p` is valid).
        unsafe {
            release_pso(p);
            *out = ptr::null_mut();
        }
        return Err(E_FAIL);
    };
    {
        let Ok(mut e) = emu.lock() else {
            drop(retained);
            // SAFETY: Release the caller reference; `retained` drop released the extra ref.
            unsafe {
                release_pso(p);
                *out = ptr::null_mut();
            }
            return Err(E_FAIL);
        };
        e.extra_stand_pso = Some(retained);
    }
    let emu_id = emu as *const Mutex<EmuPso> as usize;
    if is_pso_pointer_collision(raw_out as usize, emu_id)
        || !register_pso_pointer(raw_out, emu)
    {
        // SAFETY: Release the caller reference; the retained reference stays in `emu`.
        unsafe {
            release_pso(p);
            *out = ptr::null_mut();
        }
        return Err(E_FAIL);
    }
    // SAFETY: `out` validated non-null by caller; stores the create-owned reference.
    unsafe {
        *out = raw_out;
    }
    Ok(())
}

/// Removes a released stand-in PSO pointer from the global lookup table.
pub fn unregister_emu_pso(pso: usize) {
    if pso == 0 {
        return;
    }
    let removed_key = if let Ok(mut g) = pso_map().write() {
        PSO_MAP_GEN.fetch_add(1, Ordering::AcqRel);
        g.remove(&pso).and_then(|cell| {
            cell.lock().ok().map(|e| {
                if e.mesh_group_id != 0 {
                    e.mesh_group_id
                } else {
                    e.layout_hash
                }
            })
        })
    } else {
        None
    };
    if let Some(k) = removed_key {
        notify_pso_released(k);
    }
}

/// Stack-formats a canonical `PipelineLibrary1` key into UTF-16 (`mh_<16>_<s>_<8>_<16>\0`).
#[inline]
fn format_pipeline_key_w(
    layout_hash: u64,
    stage: u32,
    bundle_crc32: u32,
    aux_hash: u64,
    out: &mut [u16; 64],
) -> *const u16 {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut i = 0usize;
    out[i] = b'm' as u16;
    i += 1;
    out[i] = b'h' as u16;
    i += 1;
    out[i] = b'_' as u16;
    i += 1;
    for shift in (0..16).rev() {
        out[i] = HEX[((layout_hash >> (shift * 4)) & 0xF) as usize] as u16;
        i += 1;
    }
    out[i] = b'_' as u16;
    i += 1;
    if stage < 10 {
        out[i] = (b'0' + stage as u8) as u16;
        i += 1;
    } else {
        out[i] = (b'0' + (stage / 10) as u8) as u16;
        i += 1;
        out[i] = (b'0' + (stage % 10) as u8) as u16;
        i += 1;
    }
    out[i] = b'_' as u16;
    i += 1;
    for shift in (0..8).rev() {
        out[i] = HEX[((bundle_crc32 >> (shift * 4)) & 0xF) as usize] as u16;
        i += 1;
    }
    out[i] = b'_' as u16;
    i += 1;
    for shift in (0..16).rev() {
        out[i] = HEX[((aux_hash >> (shift * 4)) & 0xF) as usize] as u16;
        i += 1;
    }
    out[i] = 0;
    out.as_ptr()
}

// ---------------------------------------------------------------------------
// Command signatures with DISPATCH_MESH
// ---------------------------------------------------------------------------
#[derive(Clone, Debug)]
struct MeshSigInfo {
    root_sig: usize,
    layout: CommandSignatureLayout,
}

static MESH_SIG_COUNT: AtomicUsize = AtomicUsize::new(0);

fn sig_map() -> &'static RwLock<HashMap<usize, Arc<MeshSigInfo>>> {
    static M: OnceLock<RwLock<HashMap<usize, Arc<MeshSigInfo>>>> = OnceLock::new();
    M.get_or_init(|| RwLock::new(HashMap::new()))
}

/// Records or clears a command signature pointer for `ExecuteIndirect(DISPATCH_MESH)`.
///
/// # Safety
/// If `desc` is non-null, `desc.p_argument_descs` must have at least `min(num_argument_descs, 64)` entries.
// SAFETY: Caller guarantees `desc` (when non-null) points to a readable descriptor array of the stated bound.
pub unsafe fn register_command_signature(
    sig: *mut c_void,
    desc: *const D3D12CommandSignatureDesc,
    root_sig: *mut c_void,
    mesh: bool,
) {
    if sig.is_null() {
        return;
    }
    let key = sig as usize;
    if !mesh {
        if let Ok(mut g) = sig_map().write() {
            if g.remove(&key).is_some() {
                MESH_SIG_COUNT.store(g.len(), Ordering::Release);
            }
        }
        return;
    }
    let mut layout = CommandSignatureLayout {
        supported: false,
        reason: "null_desc",
        ..CommandSignatureLayout::default()
    };
    if !desc.is_null() {
        // SAFETY: Caller guarantees `desc` is readable.
        let d = unsafe { &*desc };
        let n = d.num_argument_descs as usize;
        if n > 0 && n <= 64 && !d.p_argument_descs.is_null() {
            // SAFETY: Bounded to `<= 64` readable entries.
            let slice = unsafe { core::slice::from_raw_parts(d.p_argument_descs, n) };
            let mut inputs = Vec::with_capacity(n);
            for a in slice {
                let mut inp = IndirectArgDescInput {
                    typ: a.typ,
                    ..Default::default()
                };
                match a.typ {
                    D3D12_INDIRECT_ARGUMENT_TYPE_CONSTANT => {
                        // SAFETY: Union variant matches `CONSTANT`.
                        let c = unsafe { a.data.constant };
                        inp.root_param_index = c.root_parameter_index;
                        inp.dest_offset_dwords = c.dest_offset_in_32bit_values;
                        inp.num_dwords = c.num_32bit_values_to_set;
                    }
                    D3D12_INDIRECT_ARGUMENT_TYPE_CONSTANT_BUFFER_VIEW => {
                        // SAFETY: Union variant matches `CBV`.
                        inp.root_param_index = unsafe { a.data.constant_buffer_view.root_parameter_index };
                    }
                    D3D12_INDIRECT_ARGUMENT_TYPE_SHADER_RESOURCE_VIEW => {
                        // SAFETY: Union variant matches `SRV`.
                        inp.root_param_index = unsafe { a.data.shader_resource_view.root_parameter_index };
                    }
                    D3D12_INDIRECT_ARGUMENT_TYPE_UNORDERED_ACCESS_VIEW => {
                        // SAFETY: Union variant matches `UAV`.
                        inp.root_param_index = unsafe { a.data.unordered_access_view.root_parameter_index };
                    }
                    _ => {}
                }
                inputs.push(inp);
            }
            layout = analyze_command_signature(&inputs, d.byte_stride);
        } else if n > 64 {
            layout.reason = "too_many_arguments";
        }
    }
    if let Ok(mut g) = sig_map().write() {
        if g.len() >= 4096 && !g.contains_key(&key) {
            g.clear();
        }
        g.insert(
            key,
            Arc::new(MeshSigInfo {
                root_sig: root_sig as usize,
                layout,
            }),
        );
        MESH_SIG_COUNT.store(g.len(), Ordering::Release);
    }
}

/// O(1) check whether a command signature contains `DISPATCH_MESH`.
pub fn is_mesh_command_signature(sig: *const c_void) -> bool {
    if sig.is_null() || MESH_SIG_COUNT.load(Ordering::Acquire) == 0 {
        return false;
    }
    sig_map()
        .read()
        .ok()
        .map(|g| g.contains_key(&(sig as usize)))
        .unwrap_or(false)
}

fn get_mesh_sig_info(sig: *const c_void) -> Option<Arc<MeshSigInfo>> {
    if sig.is_null() || MESH_SIG_COUNT.load(Ordering::Acquire) == 0 {
        return None;
    }
    sig_map().read().ok()?.get(&(sig as usize)).cloned()
}

/// Result of attempting to intercept `ID3D12GraphicsCommandList::ExecuteIndirect`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExecuteIndirectOutcome {
    /// Signature does not contain `DISPATCH_MESH`; forward to original runtime method.
    NotMesh,
    /// Mesh command signature emulated successfully.
    Emulated,
    /// Mesh command signature could not be emulated (do NOT call native `ExecuteIndirect`).
    Failed,
}

// ---------------------------------------------------------------------------
// Per-device GPU emulation resources
// ---------------------------------------------------------------------------
struct UploadBlock {
    /// Keeps the persistently mapped upload resource alive for the device
    /// lifetime; slots in this block stay valid until their fence completes.
    #[allow(dead_code)]
    resource: ComPtr<ID3D12Resource>,
    va: u64,
    ptr: *mut u32,
}

// SAFETY: `ptr` points into the persistently mapped upload buffer owned by
// `resource`; access is serialized by the owning device `inner` Mutex.
unsafe impl Send for UploadBlock {}
// SAFETY: See `Send`; `EmuDevice` synchronization guarantees single access.
unsafe impl Sync for UploadBlock {}

struct UploadRingState {
    cursor: u32,
    reserva_id_next: u64,
    fence_next: u64,
    slot_pending: Vec<u64>,
    slot_reserva_id: Vec<u64>,
    blocks: Vec<UploadBlock>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ScratchOwnerKind {
    Fast = 0,
    Fallback = 1,
    As = 2,
}

#[derive(Clone, Debug)]
struct ScratchOwner {
    owner_cl: u64,
    /// Recording generation/epoch of the owning `ClState` (`emu_scratch_gen`).
    gen: u64,
    kind: ScratchOwnerKind,
    base: u64,
    fence: u64,
    /// Live (read/written) ranges reserved by this owner.
    ranges: Vec<(u64, u64)>,
    /// Write-only trash write footprints (`[base+K_TRASH_OFFSET, +16B)`).
    /// Trash may overlap other owners' trash but never any live range.
    trash: Vec<(u64, u64)>,
}

/// Diagnostic view of one active scratch owner range (for GPU tests and
/// `MESH_HYBRID_TRACE_SLOTS=1`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScratchDebugRange {
    pub cl_id: u64,
    pub kind: u8,
    pub base: u64,
    pub lo: u64,
    pub hi: u64,
    pub fence: u64,
}

struct EmuDevice {
    key: usize,
    dev: ComPtr<ID3D12Device>,
    tried: bool,
    ok: bool,
    scratch: Option<ComPtr<ID3D12Resource>>,
    scratch_va: u64,
    /// Fusion batch admission cap (`SCRATCH_FUSION_BATCH_CAP` = 32), kept
    /// independent from the physical FAST slot count (<= 12).
    scratch_ring_slots: u32,
    scratch_slot_stride: u64,
    scratch_total_bytes: u64,
    /// `true` when `d.scratch_owners` contains at least one submitted owner
    /// (`fence != 0`). Lets `drain_scratch_owners()` skip `GetCompletedValue`
    /// entirely while only unsubmitted owners exist (hot-path cost 0).
    scratch_submitted_owners: u32,
    /// Active per-CL scratch reservations (fast slot / fallback base / exclusive AS).
    scratch_owners: Vec<ScratchOwner>,
    /// Highest valid base offset for non-AS items (`total - item max rel`).
    scratch_base_max: u64,
    /// First base offset of the fallback zone (0: shared arena managed by
    /// range/obstacle isolation; FAST owners reserve their full window).
    scratch_fallback_start: u64,
    /// Number of usable 4 MiB FAST slots in `[0, scratch_fallback_start)`.
    scratch_fast_slot_count: u32,
    /// GPU VA of the 512-byte zeroed upload buffer (used as zero-off CBV).
    zero_va: u64,
    /// GPU VA of the fast indirect marker CBV: `[0,0,0,1,0,0]` at `zero_va + 256`.
    indirect_marker_va: u64,
    fence: Option<ComPtr<ID3D12Fence>>,
    /// Lazily-created Win32 auto-reset event used by in-flight submission
    /// pacing (`ID3D12Fence::SetEventOnCompletion` + `WaitForSingleObject`).
    /// Only created when the pacing cap is actually reached.
    pacing_event: Option<HANDLE>,
    /// Dedicated TopologyCache fence (readback compactor + retirement).
    /// Best-effort: if creation failed it stays `None` and the compactor fails closed.
    topo_fence: Option<ComPtr<ID3D12Fence>>,
    /// Monotonic u64 counter for `topo_fence`; never 0.
    topo_fence_next: AtomicU64,
    dispatch_sig: Option<ComPtr<ID3D12CommandSignature>>,
    draw_indexed_sig: Option<ComPtr<ID3D12CommandSignature>>,
    zero_blob: Option<ComPtr<ID3D12Resource>>,
    as_dispatch_arg_buf: Option<ComPtr<ID3D12Resource>>,
    as_dispatch_arg_state: D3D12ResourceStates,
    norm_buf: Option<ComPtr<ID3D12Resource>>,
    norm_va: u64,
    norm_state: D3D12ResourceStates,
    committed_norm_state: D3D12ResourceStates,
    draw_rec_buf: Option<ComPtr<ID3D12Resource>>,
    draw_rec_state: D3D12ResourceStates,
    committed_draw_rec_state: D3D12ResourceStates,
    count_prep_rs: Option<ComPtr<ID3D12RootSignature>>,
    count_prep_pso: Option<ComPtr<ID3D12PipelineState>>,
    internal_sigs: InternalSigMap,
    upload_ring: UploadRingState,
    first_queue: AtomicUsize,
    multi_queue_disabled: AtomicBool,
    profiler: GpuProfiler,
    topo_cache: TopoCacheStore<TopoGpuEntry>,
    topo_compactor: TopoCompactor,
    /// Reusable scratch for `build_topo_deps_key_into` (zero allocation on
    /// TopologyCache hits after warm-up).
    topo_tracked_vas_scratch: Vec<u64>,
    /// Diagnostic counters for TopologyCache batch planning (tests).
    topo_plan_calls: u64,
    topo_can_admit_calls: u64,
}

impl EmuDevice {
    /// Releases the lazily-created pacing event handle. Must be called under
    /// the device `inner` lock (or from `Drop`); taking the handle first makes
    /// repeated cleanup safe and leaves `pacing_event = None` so a recreated
    /// device lazily allocates a fresh event.
    fn close_pacing_event(&mut self) {
        if let Some(h) = self.pacing_event.take() {
            if !h.is_null() {
                // SAFETY: `h` was created by `CreateEventW`, owned solely by
                // this device, and is only accessed under `inner`/Drop.
                unsafe {
                    CloseHandle(h);
                }
            }
        }
    }

    fn completed_device_fence(&self) -> u64 {
        self.fence
            .as_ref()
            // SAFETY: Fence is live and owned by this device.
            .map(|f| unsafe { ((*(*f.as_ptr()).vtbl).get_completed_value)(f.as_ptr()) })
            .unwrap_or(0)
    }

    /// Releases scratch owners whose submission fence has completed.
    /// Cost is zero (no COM `GetCompletedValue`) when no submitted owners are
    /// tracked (only unsubmitted owners or empty).
    fn drain_scratch_owners(&mut self) {
        if self.scratch_submitted_owners == 0 || self.scratch_owners.is_empty() {
            return;
        }
        let completed = self.completed_device_fence();
        let before = self.scratch_owners.len();
        self.scratch_owners
            .retain(|o| !scratch_owner_should_drain(o.fence, completed));
        if self.scratch_owners.len() != before || self.scratch_submitted_owners == 0 {
            self.scratch_submitted_owners = self
                .scratch_owners
                .iter()
                .filter(|o| o.fence != 0)
                .count() as u32;
        }
    }

    /// Lowest in-flight scratch-owner submission fence value that has not
    /// completed yet (`None` if only unsubmitted/free owners remain).
    fn min_inflight_scratch_fence(&self, completed: u64) -> Option<u64> {
        self.scratch_owners
            .iter()
            .filter(|o| o.fence != 0 && o.fence > completed)
            .map(|o| o.fence)
            .min()
    }

    fn scratch_owner_present(
        &self,
        owner_cl: u64,
        gen: u64,
        kind: ScratchOwnerKind,
        base: u64,
    ) -> bool {
        self.scratch_owners.iter().any(|o| {
            scratch_owner_active(o.owner_cl, o.gen, owner_cl, gen)
                && o.kind == kind
                && o.base == base
        })
    }

    /// True when `alloc` (live or trash) cannot coexist with any active owner
    /// from a distinct CL: live-vs-live, live-vs-trash and trash-vs-live
    /// overlap conflict; trash-vs-trash overlap is allowed (write-only sinks).
    fn scratch_alloc_conflicts_other(&self, owner_cl: u64, alloc: &ScratchSlotAlloc) -> bool {
        self.scratch_alloc_conflicts_owners(owner_cl, alloc)
    }

    fn scratch_alloc_conflicts_owners(&self, skip_owner_cl: u64, alloc: &ScratchSlotAlloc) -> bool {
        let cand_live = alloc.live_ranges();
        let (cand_tlo, cand_thi) = alloc.trash_range();
        for o in &self.scratch_owners {
            // Same-CL scratch reuse is ordered by its K_SCRATCH_READ -> UAV ->
            // K_SCRATCH_READ transitions, so same-owner overlaps (including
            // AS + non-AS coexistence) are safe.
            if skip_owner_cl != u64::MAX && o.owner_cl == skip_owner_cl {
                continue;
            }
            for &(alo, ahi) in &cand_live {
                if alo >= ahi {
                    continue;
                }
                for &(olo, ohi) in &o.ranges {
                    if alo < ohi && olo < ahi {
                        return true;
                    }
                }
                for &(tlo, thi) in &o.trash {
                    if alo < thi && tlo < ahi {
                        return true;
                    }
                }
            }
            if cand_tlo < cand_thi {
                for &(olo, ohi) in &o.ranges {
                    if cand_tlo < ohi && olo < cand_thi {
                        return true;
                    }
                }
            }
        }
        false
    }

    fn touch_scratch_owner(
        &mut self,
        owner_cl: u64,
        gen: u64,
        kind: ScratchOwnerKind,
        base: u64,
        alloc: &ScratchSlotAlloc,
    ) {
        if let Some(o) = self.scratch_owners.iter_mut().find(|o| {
            scratch_owner_active(o.owner_cl, o.gen, owner_cl, gen)
                && o.kind == kind
                && o.base == base
        }) {
            for &(lo, hi) in &alloc.live_ranges() {
                if lo < hi && !o.ranges.contains(&(lo, hi)) {
                    o.ranges.push((lo, hi));
                    if trace_slots_enabled() {
                        trace_scratch_slot(owner_cl, kind, base, lo, hi);
                    }
                }
            }
            let (tlo, thi) = alloc.trash_range();
            if tlo < thi && !o.trash.contains(&(tlo, thi)) {
                o.trash.push((tlo, thi));
            }
        }
    }

    /// Registers a brand-new owner already populated with `alloc`'s ranges,
    /// avoiding the follow-up `touch_scratch_owner` scan on sequential
    /// fallback overflow items.
    fn push_scratch_owner_with_alloc(
        &mut self,
        owner_cl: u64,
        gen: u64,
        kind: ScratchOwnerKind,
        alloc: &ScratchSlotAlloc,
    ) {
        let mut ranges = Vec::with_capacity(3);
        for &(lo, hi) in &alloc.live_ranges() {
            if lo < hi {
                ranges.push((lo, hi));
            }
        }
        let mut trash = Vec::with_capacity(1);
        let (tlo, thi) = alloc.trash_range();
        if tlo < thi {
            trash.push((tlo, thi));
        }
        self.scratch_owners.push(ScratchOwner {
            owner_cl,
            gen,
            kind,
            base: alloc.base_offset,
            fence: 0,
            ranges,
            trash,
        });
    }

    /// Current completed value of the dedicated TopologyCache fence (`0` when
    /// no dedicated fence exists).
    fn completed_topo_fence(&self) -> u64 {
        self.topo_fence
            .as_ref()
            // SAFETY: Fence is live and owned by this device.
            .map(|f| unsafe { ((*(*f.as_ptr()).vtbl).get_completed_value)(f.as_ptr()) })
            .unwrap_or(0)
    }

    /// Syncs global invalidations and drains retired `TopologyCache` entries
    /// whose per-entry last-use fence completed on the dedicated topo fence.
    fn refresh_topo_retire(&mut self) {
        self.topo_cache.sync_global_invalidations();
        let completed = self.completed_topo_fence();
        self.topo_cache.drain_released(completed);
    }
}

impl Drop for EmuDevice {
    fn drop(&mut self) {
        self.close_pacing_event();
    }
}

// SAFETY: Synchronized by `record_mu` / `inner` / `submit_mu`.
unsafe impl Send for EmuDevice {}
// SAFETY: Synchronized by `record_mu` / `inner` / `submit_mu`.
unsafe impl Sync for EmuDevice {}

struct EmuDeviceSlot {
    record_mu: Mutex<()>,
    /// Serializes the whole submission sequence (slot fence assignment ->
    /// `ExecuteCommandLists` -> upload/topo `Signal`) so two threads can never
    /// interleave fingerprints and complete a fence before an earlier list ran.
    submit_mu: Mutex<()>,
    inner: Mutex<EmuDevice>,
}

type DevMap = Mutex<HashMap<usize, &'static EmuDeviceSlot>>;

fn dev_map() -> &'static DevMap {
    static M: OnceLock<&'static DevMap> = OnceLock::new();
    M.get_or_init(|| Box::leak(Box::new(Mutex::new(HashMap::new()))))
}

fn find_emu_device(key: usize) -> Option<&'static EmuDeviceSlot> {
    if key == 0 {
        return None;
    }
    dev_map().lock().ok()?.get(&key).copied()
}

/// Creates one upload-ring block (`UPLOAD_SLOTS` slots × 256 B), persistently
/// mapped for CPU writes. Returns `None` on any D3D12 failure.
// SAFETY: `dev` must be a live `ID3D12Device*` and `create_buf` an unhooked `CreateCommittedResource` helper.
unsafe fn create_upload_block(
    dev: *mut ID3D12Device,
    create_buf: FnCreateBuffer,
    block_idx: u32,
) -> Option<UploadBlock> {
    let mut raw_upload: *mut ID3D12Resource = ptr::null_mut();
    // SAFETY: `dev` is live; `create_buf` is an unhooked original.
    let hr = unsafe {
        create_buf(
            dev,
            D3D12_HEAP_TYPE_UPLOAD,
            u64::from(UPLOAD_SLOTS) * UPLOAD_SLOT_BYTES,
            D3D12_RESOURCE_FLAG_NONE,
            D3D12_RESOURCE_STATE_GENERIC_READ,
            &mut raw_upload,
        )
    };
    if hr < 0 || raw_upload.is_null() {
        return None;
    }
    // SAFETY: `create_buf` succeeded.
    let upload = unsafe { ComPtr::from_raw(raw_upload) }?;
    let name = format!("mesh_hybrid upload dims #{block_idx}");
    // SAFETY: Valid resource.
    unsafe {
        set_obj_name(upload.as_ptr() as *mut c_void, &name);
    }
    // SAFETY: Buffer resource yields valid GPU VA.
    let va = unsafe { ((*(*upload.as_ptr()).vtbl).get_gpu_virtual_address)(upload.as_ptr()) };
    let none = D3D12Range { begin: 0, end: 0 };
    let mut mapped: *mut c_void = ptr::null_mut();
    // SAFETY: Upload buffer can be persistently mapped with an empty read range.
    let mhr = unsafe { ((*(*upload.as_ptr()).vtbl).map)(upload.as_ptr(), 0, &none, &mut mapped) };
    if mhr < 0 || mapped.is_null() {
        return None;
    }
    Some(UploadBlock {
        resource: upload,
        va,
        ptr: mapped as *mut u32,
    })
}

/// Global upload slot → block-local mapping helpers.
#[inline]
fn upload_slot_block_local(slot: u32) -> (usize, usize) {
    let block = (slot / UPLOAD_SLOTS) as usize;
    let local = (slot % UPLOAD_SLOTS) as usize;
    (block, local)
}

/// GPU virtual address of a global upload slot (`0` if the slot is out of range).
#[inline]
fn upload_slot_va(d: &EmuDevice, slot: u32) -> u64 {
    let (block, local) = upload_slot_block_local(slot);
    match d.upload_ring.blocks.get(block) {
        Some(b) => b.va + (local as u64) * UPLOAD_SLOT_BYTES,
        None => 0,
    }
}

/// CPU-mapped pointer for a global upload slot.
///
/// # Safety
/// `slot` must be a currently valid global upload slot (reserved by this or a
/// previous dispatch) within `d.upload_ring`.
#[inline]
unsafe fn upload_slot_ptr(d: &EmuDevice, slot: u32) -> *mut u32 {
    let (block, local) = upload_slot_block_local(slot);
    // SAFETY: Caller guarantees `slot` is valid; bounds checks fail-safe below.
    d.upload_ring
        .blocks
        .get(block)
        .map(|b| {
            // SAFETY: Caller guarantees `slot` is valid and `b.ptr` maps
            // `UPLOAD_SLOTS * UPLOAD_SLOT_U32S` u32s persistently.
            unsafe { b.ptr.add(local * UPLOAD_SLOT_U32S) }
        })
        .unwrap_or(ptr::null_mut())
}

// SAFETY: Caller guarantees `obj` is null or a live COM object exposing `ID3D12Object::SetName`.
unsafe fn set_obj_name(obj: *mut c_void, name: &str) {
    if obj.is_null() {
        return;
    }
    let w: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
    let res = obj as *mut ID3D12Resource;
    // SAFETY: Caller guarantees `obj` inherits `ID3D12Object`.
    unsafe {
        let _ = ((*(*res).vtbl).base.base.base.set_name)(obj, w.as_ptr());
    }
}

// SAFETY: Caller guarantees `dev` is null or a live `ID3D12Device*` and `ops` holds unhooked originals.
unsafe fn get_or_create_emu_device(
    dev: *mut ID3D12Device,
    ops: &EmuDeviceOps,
) -> Option<&'static EmuDeviceSlot> {
    if dev.is_null() {
        return None;
    }
    let key = dev as usize;
    let slot = {
        let mut g = dev_map().lock().ok()?;
        if let Some(&s) = g.get(&key) {
            s
        } else {
            // SAFETY: Retain our own reference on `dev` for process lifetime.
            unsafe {
                ((*(*dev).vtbl).base.base.add_ref)(dev as *mut _);
            }
            // SAFETY: AddRef succeeded above.
            let dev_com = unsafe { ComPtr::from_raw(dev) }?;
            let leaked = Box::leak(Box::new(EmuDeviceSlot {
                record_mu: Mutex::new(()),
                submit_mu: Mutex::new(()),
                inner: Mutex::new(EmuDevice {
                    key,
                    dev: dev_com,
                    tried: false,
                    ok: false,
                    scratch: None,
                    scratch_va: 0,
                    scratch_ring_slots: SCRATCH_FUSION_BATCH_CAP,
                    scratch_slot_stride: SCRATCH_SLOT_STRIDE,
                    scratch_total_bytes: u64::from(K_SCRATCH_TOTAL),
                    scratch_submitted_owners: 0,
                    scratch_owners: Vec::new(),
                    scratch_base_max: 0,
                    scratch_fallback_start: 0,
                    scratch_fast_slot_count: 0,
                    zero_va: 0,
                    indirect_marker_va: 0,
                    fence: None,
                    pacing_event: None,
                    topo_fence: None,
                    topo_fence_next: AtomicU64::new(0),
                    dispatch_sig: None,
                    draw_indexed_sig: None,
                    zero_blob: None,
                    as_dispatch_arg_buf: None,
                    as_dispatch_arg_state: D3D12_RESOURCE_STATE_COMMON,
                    norm_buf: None,
                    norm_va: 0,
                    norm_state: D3D12_RESOURCE_STATE_COMMON,
                    committed_norm_state: D3D12_RESOURCE_STATE_COMMON,
                    draw_rec_buf: None,
                    draw_rec_state: D3D12_RESOURCE_STATE_COMMON,
                    committed_draw_rec_state: D3D12_RESOURCE_STATE_COMMON,
                    count_prep_rs: None,
                    count_prep_pso: None,
                    internal_sigs: HashMap::new(),
                    upload_ring: UploadRingState {
                        cursor: 0,
                        reserva_id_next: 0,
                        fence_next: 0,
                        slot_pending: Vec::new(),
                        slot_reserva_id: Vec::new(),
                        blocks: Vec::new(),
                    },
                    first_queue: AtomicUsize::new(0),
                    multi_queue_disabled: AtomicBool::new(false),
                    profiler: GpuProfiler::default(),
                    topo_cache: TopoCacheStore::new(topo_cache_budget_bytes()),
                    topo_compactor: TopoCompactor::default(),
                    topo_tracked_vas_scratch: Vec::new(),
                    topo_plan_calls: 0,
                    topo_can_admit_calls: 0,
                }),
            }));
            g.insert(key, leaked);
            &*leaked
        }
    };

    let Ok(mut d) = slot.inner.lock() else {
        return None;
    };
    if d.tried {
        return if d.ok { Some(slot) } else { None };
    }
    d.tried = true;
    let (Some(create_buf), Some(create_sig)) = (ops.create_buffer, ops.create_command_signature)
    else {
        return None;
    };

    // 1. Scratch pool (one contiguous arena sized from VRAM-aware
    // `MESH_HYBRID_SCRATCH_MB`, default 96 MiB on <=6 GiB/unknown GPUs and
    // 128 MiB above 6 GiB). Falls back to smaller safe candidates if
    // CreateCommittedResource fails.
    // SAFETY: `dev` is live.
    let dedicated_vram = unsafe { query_adapter_dedicated_vram(dev) };
    let requested_pool_mb = effective_scratch_pool_mb(dedicated_vram);
    let pool_candidates = scratch_pool_candidates_mb(requested_pool_mb);
    let mut raw_scratch: *mut ID3D12Resource = ptr::null_mut();
    let mut scratch_total_bytes = 0u64;
    let mut chosen_pool_mb = 0u32;
    let mut hr = E_FAIL;
    for mb in pool_candidates {
        let sz = scratch_pool_total_bytes(mb);
        if sz < u64::from(K_SCRATCH_TOTAL) {
            continue;
        }
        let mut candidate: *mut ID3D12Resource = ptr::null_mut();
        // SAFETY: `dev` is live; `create_buf` is unhooked original.
        hr = unsafe {
            create_buf(
                dev,
                D3D12_HEAP_TYPE_DEFAULT,
                sz,
                D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                EMU_SCRATCH_READ,
                &mut candidate,
            )
        };
        if hr >= 0 && !candidate.is_null() {
            raw_scratch = candidate;
            scratch_total_bytes = sz;
            chosen_pool_mb = mb;
            break;
        }
    }
    if hr < 0 || raw_scratch.is_null() {
        return None;
    }
    // SAFETY: `create_buf` succeeded.
    let scratch = unsafe { ComPtr::from_raw(raw_scratch) }?;
    // SAFETY: Valid resource.
    unsafe {
        set_obj_name(scratch.as_ptr() as *mut c_void, "mesh_hybrid scratch");
    }
    // SAFETY: Buffer resource yields valid GPU VA.
    let scratch_va = unsafe { ((*(*scratch.as_ptr()).vtbl).get_gpu_virtual_address)(scratch.as_ptr()) };

    // 2. Upload ring (grown lazily in blocks of 4096 * 256 B): per slot
    // `[ox,oy,oz,nx,ny,nz]` at +0 (256-byte aligned, compact-mode root CBV)
    // and dims at +128 B.
    // SAFETY: `dev` is live and `create_buf` is an unhooked original.
    let first_upload_block = (unsafe { create_upload_block(dev, create_buf, 0) })?;

    // 3. Fence
    let mut raw_fence: *mut c_void = ptr::null_mut();
    // SAFETY: `dev` is live; IID matches `ID3D12Fence`.
    let hr = unsafe {
        ((*(*dev).vtbl).create_fence)(dev, 0, D3D12_FENCE_FLAG_NONE, &IID_ID3D12_FENCE, &mut raw_fence)
    };
    if hr < 0 || raw_fence.is_null() {
        return None;
    }
    // SAFETY: `CreateFence` succeeded.
    let fence = unsafe { ComPtr::from_raw(raw_fence as *mut ID3D12Fence) }?;

    // 3b. Dedicated TopologyCache fence (best-effort; compactor fails closed if absent).
    let mut raw_topo_fence: *mut c_void = ptr::null_mut();
    // SAFETY: `dev` is live; IID matches `ID3D12Fence`.
    let thr = unsafe {
        ((*(*dev).vtbl).create_fence)(
            dev,
            0,
            D3D12_FENCE_FLAG_NONE,
            &IID_ID3D12_FENCE,
            &mut raw_topo_fence,
        )
    };
    let topo_fence = if thr >= 0 {
        // SAFETY: `CreateFence` succeeded and returned an owning reference.
        unsafe { ComPtr::from_raw(raw_topo_fence as *mut ID3D12Fence) }
    } else {
        if !raw_topo_fence.is_null() {
            // SAFETY: Failed `CreateFence` may still return a non-null pointer; release it.
            unsafe { drop(ComPtr::from_raw(raw_topo_fence as *mut ID3D12Fence)) };
        }
        None
    };
    if topo_fence.is_none() && capture_enabled() {
        capture_log(
            "warn",
            "emu: CreateFence(topo) fallo; TopologyCache compactor deshabilitado fail-safe",
        );
    }

    // 4. Internal command signatures: {DISPATCH} (12 B) & {DRAW_INDEXED} (20 B)
    let da_disp = D3D12IndirectArgumentDesc {
        typ: D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH,
        data: D3D12IndirectArgumentDescUnion {
            constant_buffer_view: D3D12IndirectArgRootDescriptor {
                root_parameter_index: 0,
            },
        },
    };
    let dsd_disp = D3D12CommandSignatureDesc {
        byte_stride: 12,
        num_argument_descs: 1,
        p_argument_descs: &da_disp,
        node_mask: 0,
    };
    let mut raw_dsig: *mut c_void = ptr::null_mut();
    // SAFETY: `dev` is live and `dsd_disp` is valid for the call.
    let hr = unsafe {
        create_sig(
            dev,
            &dsd_disp,
            ptr::null_mut(),
            &IID_ID3D12_COMMAND_SIGNATURE,
            &mut raw_dsig,
        )
    };
    if hr < 0 || raw_dsig.is_null() {
        return None;
    }
    // SAFETY: `create_sig` succeeded.
    let dispatch_sig = unsafe { ComPtr::from_raw(raw_dsig as *mut ID3D12CommandSignature) }?;

    let da_draw = D3D12IndirectArgumentDesc {
        typ: D3D12_INDIRECT_ARGUMENT_TYPE_DRAW_INDEXED,
        data: D3D12IndirectArgumentDescUnion {
            constant_buffer_view: D3D12IndirectArgRootDescriptor {
                root_parameter_index: 0,
            },
        },
    };
    let dsd_draw = D3D12CommandSignatureDesc {
        byte_stride: 20,
        num_argument_descs: 1,
        p_argument_descs: &da_draw,
        node_mask: 0,
    };
    let mut raw_drawsig: *mut c_void = ptr::null_mut();
    // SAFETY: `dev` is live and `dsd_draw` is valid for the call.
    let hr = unsafe {
        create_sig(
            dev,
            &dsd_draw,
            ptr::null_mut(),
            &IID_ID3D12_COMMAND_SIGNATURE,
            &mut raw_drawsig,
        )
    };
    if hr < 0 || raw_drawsig.is_null() {
        return None;
    }
    // SAFETY: `create_sig` succeeded.
    let draw_indexed_sig = unsafe { ComPtr::from_raw(raw_drawsig as *mut ID3D12CommandSignature) }?;

    // 5. zero_blob (512 B upload): `[0,0,0,0]` CBV at +0 (zero offset) and
    // fast-indirect marker `[0,0,0,1]` CBV at +256 (256-byte aligned).
    let mut raw_zero: *mut ID3D12Resource = ptr::null_mut();
    // SAFETY: `dev` is live.
    let hr = unsafe {
        create_buf(
            dev,
            D3D12_HEAP_TYPE_UPLOAD,
            512,
            D3D12_RESOURCE_FLAG_NONE,
            D3D12_RESOURCE_STATE_GENERIC_READ,
            &mut raw_zero,
        )
    };
    if hr < 0 || raw_zero.is_null() {
        return None;
    }
    // SAFETY: `create_buf` succeeded.
    let zero_blob = unsafe { ComPtr::from_raw(raw_zero) }?;
    // SAFETY: Buffer resource yields a valid GPU VA.
    let zero_va = unsafe { ((*(*zero_blob.as_ptr()).vtbl).get_gpu_virtual_address)(zero_blob.as_ptr()) };
    let none = D3D12Range { begin: 0, end: 0 };
    let mut zmap: *mut c_void = ptr::null_mut();
    // SAFETY: Upload buffer map/zero/unmap.
    let zhr = unsafe { ((*(*zero_blob.as_ptr()).vtbl).map)(zero_blob.as_ptr(), 0, &none, &mut zmap) };
    if zhr < 0 || zmap.is_null() {
        return None;
    }
    // SAFETY: `zmap` is 512 writable bytes.
    unsafe {
        ptr::write_bytes(zmap as *mut u8, 0, 512);
        let marker = (zmap as *mut u32).add(256 / 4);
        *marker.add(0) = 0;
        *marker.add(1) = 0;
        *marker.add(2) = 0;
        *marker.add(3) = 1;
        let wrote = D3D12Range { begin: 0, end: 512 };
        ((*(*zero_blob.as_ptr()).vtbl).unmap)(zero_blob.as_ptr(), 0, &wrote);
    }
    let indirect_marker_va = zero_va + 256;

    // 6. as_dispatch_arg_buf (256 B default heap, no UAV flag to avoid UAV/INDIRECT conflict)
    let mut raw_as_arg: *mut ID3D12Resource = ptr::null_mut();
    // SAFETY: `dev` is live.
    let ahr = unsafe {
        create_buf(
            dev,
            D3D12_HEAP_TYPE_DEFAULT,
            256,
            D3D12_RESOURCE_FLAG_NONE,
            D3D12_RESOURCE_STATE_COMMON,
            &mut raw_as_arg,
        )
    };
    let as_dispatch_arg_buf = if ahr >= 0 && !raw_as_arg.is_null() {
        // SAFETY: `create_buf` succeeded.
        unsafe {
            set_obj_name(raw_as_arg as *mut c_void, "mesh_hybrid as_dispatch_args");
            ComPtr::from_raw(raw_as_arg)
        }
    } else {
        None
    };

    let base_max = scratch_pool_base_max(scratch_total_bytes);
    let fast_slots = scratch_pool_fast_slot_count(scratch_total_bytes);
    d.scratch = Some(scratch);
    d.scratch_va = scratch_va;
    // Fusion batch cap stays 32 independent from the 12 physical 4 MiB FAST
    // windows: small FAST items pack sequentially inside an owned window and
    // overflow items route to fallback/large bases.
    d.scratch_ring_slots = SCRATCH_FUSION_BATCH_CAP;
    d.scratch_slot_stride = SCRATCH_SLOT_STRIDE;
    d.scratch_total_bytes = scratch_total_bytes;
    // Compact v0.10.12 layout: data arena in `[0, 48 MiB)` shared by the
    // 4 MiB FAST slot windows and FALLBACK/large items using range obstacles;
    // draw-args/trash live at `base + K_DRAW_ARGS_OFFSET/TRASH_OFFSET`.
    d.scratch_base_max = base_max;
    d.scratch_fallback_start = 0;
    d.scratch_fast_slot_count = fast_slots;
    d.scratch_owners.clear();
    d.scratch_submitted_owners = 0;
    d.fence = Some(fence);
    d.topo_fence = topo_fence;
    d.dispatch_sig = Some(dispatch_sig);
    d.draw_indexed_sig = Some(draw_indexed_sig);
    d.zero_blob = Some(zero_blob);
    d.zero_va = zero_va;
    d.indirect_marker_va = indirect_marker_va;
    if capture_enabled() {
        capture_log(
            "info",
            &format!(
                "emu: scratch pool total_bytes={} pool_mb={} fast_slots={} base_max={}",
                scratch_total_bytes, chosen_pool_mb, fast_slots, base_max
            ),
        );
    }
    d.as_dispatch_arg_buf = as_dispatch_arg_buf;
    d.as_dispatch_arg_state = D3D12_RESOURCE_STATE_COMMON;
    {
        let u = &mut d.upload_ring;
        u.blocks = vec![first_upload_block];
        u.cursor = 0;
        u.reserva_id_next = 0;
        u.fence_next = 0;
        u.slot_pending = vec![0; UPLOAD_SLOTS as usize];
        u.slot_reserva_id = vec![0; UPLOAD_SLOTS as usize];
    }
    d.ok = true;
    drop(d);
    Some(slot)
}

// ---------------------------------------------------------------------------
// Barrier & binding helpers
// ---------------------------------------------------------------------------
#[inline]
fn make_transition(
    res: *mut c_void,
    before: D3D12ResourceStates,
    after: D3D12ResourceStates,
) -> D3D12ResourceBarrier {
    D3D12ResourceBarrier {
        typ: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
        flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        data: D3D12ResourceBarrierUnion {
            transition: D3D12ResourceTransitionBarrier {
                p_resource: res,
                subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                state_before: before,
                state_after: after,
            },
        },
    }
}

#[inline]
fn make_uav_barrier(res: *mut c_void) -> D3D12ResourceBarrier {
    D3D12ResourceBarrier {
        typ: D3D12_RESOURCE_BARRIER_TYPE_UAV,
        flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        data: D3D12ResourceBarrierUnion {
            uav: D3D12ResourceUavBarrier { p_resource: res },
        },
    }
}

#[inline]
fn trace_rs_event(
    cl: *mut ID3D12GraphicsCommandList,
    event: &str,
    graphics: bool,
    rs: *mut c_void,
) {
    if trace_roots_enabled() {
        trace_cl_rs_event(cl as usize, event, graphics, rs as usize);
    }
}

#[derive(Clone, Copy)]
struct ShrinkConstPayload {
    gfx_idx: u32,
    orig_idx: usize,
    num_dwords: u32,
}

/// Shrunk `32BIT_CONSTANTS` params whose tracked game value is a non-empty
/// `RootArg::Consts` (needs a dedicated 256-byte-aligned upload slot because
/// D3D12 requires root CBV addresses to be 256-byte aligned).
fn shrink_const_payloads(
    bs: &BindState,
    map: &[i32],
    shrink: &[(u32, u32)],
) -> Vec<ShrinkConstPayload> {
    let mut out = Vec::new();
    for &(orig, num_dwords) in shrink {
        let orig_idx = orig as usize;
        let Some(&gfx_idx) = map.get(orig_idx) else {
            continue;
        };
        if gfx_idx < 0 {
            continue;
        }
        if let Some(RootArg::Consts(vals)) = bs.args.get(orig_idx) {
            if !vals.is_empty() {
                out.push(ShrinkConstPayload {
                    gfx_idx: gfx_idx as u32,
                    orig_idx,
                    num_dwords,
                });
            }
        }
    }
    out
}

fn release_upload_slots_from(d: &mut EmuDevice, s: &mut ClState, from: usize) {
    if from >= s.emu_upload_slots.len() {
        return;
    }
    let u = &mut d.upload_ring;
    for r in &s.emu_upload_slots[from..] {
        let _ = release_reserved_upload_slot(
            r.slot,
            r.reserva_id,
            &mut u.slot_pending,
            &mut u.slot_reserva_id,
        );
    }
    s.emu_upload_slots.truncate(from);
}

#[inline]
fn shrink_cache_matches(
    entry: &ShrinkCbCacheEntry,
    gfx_idx: u32,
    num_dwords: u32,
    vals: &[u32],
) -> bool {
    if entry.gfx_idx != gfx_idx || entry.num_dwords != num_dwords {
        return false;
    }
    let n = (num_dwords as usize).min(UPLOAD_SLOT_U32S);
    entry.vals.len() == n
        && (0..n).all(|j| entry.vals[j] == vals.get(j).copied().unwrap_or(0))
}

/// Uploads each shrunk `Consts` root parameter into a 256-byte-aligned
/// upload-ring slot (offset 0, immutable until this recording's fence
/// completes) and returns `gfx root param index -> CBV VA` pairs. Identical
/// payloads reuse the CL's still-reserved immutable slot instead of growing
/// the ring on every draw.
///
/// # Safety
/// Caller holds the device serialization lock; `ops` are unhooked originals.
unsafe fn upload_shrink_cb_plan(
    d: &mut EmuDevice,
    s: &mut ClState,
    ops: &EmuClOps,
    bs: &BindState,
    map: &[i32],
    shrink: &[(u32, u32)],
) -> Option<Vec<(u32, u64)>> {
    let payloads = shrink_const_payloads(bs, map, shrink);
    if payloads.is_empty() {
        return Some(Vec::new());
    }
    // Drop cache entries whose slot was released/submitted/recycled.
    {
        let u = &d.upload_ring;
        s.emu_shrink_cb_cache.retain(|e| {
            let idx = e.slot as usize;
            idx < u.slot_pending.len()
                && u.slot_pending[idx] == crate::logic::UPLOAD_SLOT_RESERVED
                && u.slot_reserva_id.get(idx).copied() == Some(e.reserva_id)
        });
    }
    let mut vas: Vec<(u32, u64)> = Vec::with_capacity(payloads.len());
    let mut miss_indices: Vec<usize> = Vec::new();
    for (pi, p) in payloads.iter().enumerate() {
        let vals: &[u32] = match bs.args.get(p.orig_idx) {
            Some(RootArg::Consts(v)) => v.as_slice(),
            _ => &[],
        };
        if let Some(e) = s
            .emu_shrink_cb_cache
            .iter()
            .find(|e| shrink_cache_matches(e, p.gfx_idx, p.num_dwords, vals))
        {
            vas.push((p.gfx_idx, e.va));
        } else {
            vas.push((p.gfx_idx, 0));
            miss_indices.push(pi);
        }
    }
    if miss_indices.is_empty() {
        return Some(vas);
    }
    let before = s.emu_upload_slots.len();
    let want = miss_indices.len() as u64;
    // SAFETY: caller holds the device lock and `ops` are unhooked originals.
    let accepted = unsafe { reserve_upload_slots(d, s, want, ops) };
    if accepted < want {
        release_upload_slots_from(d, s, before);
        return None;
    }
    let mut new_entries: Vec<ShrinkCbCacheEntry> = Vec::with_capacity(miss_indices.len());
    for (k, &pi) in miss_indices.iter().enumerate() {
        let p = &payloads[pi];
        let reserved = s.emu_upload_slots[before + k];
        let slot = reserved.slot;
        let slot_va = upload_slot_va(d, slot);
        // SAFETY: `slot` was just reserved and belongs to `d.upload_ring`.
        let ptr = unsafe { upload_slot_ptr(d, slot) };
        if slot_va == 0 || ptr.is_null() {
            release_upload_slots_from(d, s, before);
            return None;
        }
        let vals: &[u32] = match bs.args.get(p.orig_idx) {
            Some(RootArg::Consts(v)) => v.as_slice(),
            _ => &[],
        };
        let n = (p.num_dwords as usize).min(UPLOAD_SLOT_U32S);
        let padded: Vec<u32> = (0..n).map(|j| vals.get(j).copied().unwrap_or(0)).collect();
        // SAFETY: `ptr` maps `UPLOAD_SLOT_U32S` writable u32s owned by this CL.
        unsafe {
            for (j, &v) in padded.iter().enumerate() {
                *ptr.add(j) = v;
            }
        }
        vas[pi].1 = slot_va;
        new_entries.push(ShrinkCbCacheEntry {
            gfx_idx: p.gfx_idx,
            num_dwords: p.num_dwords,
            vals: padded,
            slot,
            reserva_id: reserved.reserva_id,
            va: slot_va,
        });
    }
    for ne in new_entries {
        s.emu_shrink_cb_cache.retain(|e| e.gfx_idx != ne.gfx_idx);
        s.emu_shrink_cb_cache.push(ne);
    }
    Some(vas)
}

/// Binds all tracked root parameters. For graphics emulated root signatures
/// with CBV-shrunk params, shrunk args are bound as root CBVs instead of root
/// constants (host root signatures must call [`bind_root_args`] with no shrink).
// SAFETY: Caller guarantees `cl` is live and every `ops` function pointer is an unhooked original.
#[allow(clippy::too_many_arguments)]
unsafe fn bind_root_args_impl(
    cl: *mut ID3D12GraphicsCommandList,
    ops: &EmuClOps,
    bs: &BindState,
    graphics: bool,
    map: Option<&[i32]>,
    shrink: &[(u32, u32)],
    shrink_vas: &[(u32, u64)],
    mut last: Option<&mut Vec<BoundRootArg>>,
) {
    for (i, arg) in bs.args.iter().enumerate() {
        let idx = match map {
            Some(m) => match m.get(i).copied() {
                Some(v) if v >= 0 => v as u32,
                _ => continue,
            },
            None => i as u32,
        };
        let is_shrunk = graphics
            && !shrink.is_empty()
            && shrink.iter().any(|&(o, _)| o as usize == i);
        let shrink_va = if is_shrunk {
            match arg {
                RootArg::Consts(_) => shrink_vas
                    .iter()
                    .find(|&&(gi, _)| gi == idx)
                    .map(|&(_, va)| va),
                RootArg::Cbv(va) => Some(*va),
                _ => None,
            }
        } else {
            None
        };
        let effective_va = shrink_va.unwrap_or(0);
        // Delta-binding: skip params whose tracked RootArg AND effective shrunk
        // CBV VA are unchanged since the last bind (RS changes clear the cache).
        let skip = last
            .as_ref()
            .and_then(|c| c.get(i))
            .is_some_and(|prev| prev.arg == *arg && prev.va == effective_va);
        if !skip {
            if trace_roots_enabled() && !matches!(arg, RootArg::None) {
                let kind = match arg {
                    RootArg::Table(_) => "table",
                    RootArg::Consts(_) => "consts",
                    RootArg::Cbv(_) => "cbv",
                    RootArg::Srv(_) => "srv",
                    RootArg::Uav(_) => "uav",
                    RootArg::None => "none",
                };
                trace_roots_event(
                    "bind_root_arg",
                    &format!(
                        "cl=0x{:x} graphics={} root_param={} kind={}",
                        cl as usize,
                        u8::from(graphics),
                        idx,
                        kind
                    ),
                );
            }
            // SAFETY: Caller guarantees `cl` is live and `ops` function pointers are unhooked originals.
            unsafe {
                if is_shrunk {
                    match arg {
                        RootArg::Consts(_) => {
                            if let Some(va) = shrink_va {
                                if let Some(f) = ops.set_graphics_cbv {
                                    f(cl, idx, va);
                                }
                            }
                        }
                        RootArg::Cbv(va) => {
                            if let Some(f) = ops.set_graphics_cbv {
                                f(cl, idx, *va);
                            }
                        }
                        _ => {}
                    }
                } else {
                    match arg {
                        RootArg::None => {}
                        RootArg::Table(ptr) => {
                            let h = D3D12GpuDescriptorHandle { ptr: *ptr };
                            if graphics {
                                if let Some(f) = ops.set_graphics_table {
                                    f(cl, idx, h);
                                }
                            } else if let Some(f) = ops.set_compute_table {
                                f(cl, idx, h);
                            }
                        }
                        RootArg::Consts(vals) if !vals.is_empty() => {
                            if graphics {
                                if let Some(f) = ops.set_graphics_consts {
                                    f(cl, idx, vals.len() as u32, vals.as_ptr() as *const c_void, 0);
                                }
                            } else if let Some(f) = ops.set_compute_consts {
                                f(cl, idx, vals.len() as u32, vals.as_ptr() as *const c_void, 0);
                            }
                        }
                        RootArg::Cbv(va) => {
                            if graphics {
                                if let Some(f) = ops.set_graphics_cbv {
                                    f(cl, idx, *va);
                                }
                            } else if let Some(f) = ops.set_compute_cbv {
                                f(cl, idx, *va);
                            }
                        }
                        RootArg::Srv(va) => {
                            if graphics {
                                if let Some(f) = ops.set_graphics_srv {
                                    f(cl, idx, *va);
                                }
                            } else if let Some(f) = ops.set_compute_srv {
                                f(cl, idx, *va);
                            }
                        }
                        RootArg::Uav(va) => {
                            if graphics {
                                if let Some(f) = ops.set_graphics_uav {
                                    f(cl, idx, *va);
                                }
                            } else if let Some(f) = ops.set_compute_uav {
                                f(cl, idx, *va);
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        if let Some(cache) = last.as_deref_mut() {
            if cache.len() <= i {
                cache.resize(i + 1, BoundRootArg::default());
            }
            cache[i] = BoundRootArg {
                arg: arg.clone(),
                va: effective_va,
            };
        }
    }
}

// SAFETY: Caller guarantees `cl` is live and every `ops` function pointer is an unhooked original.
unsafe fn bind_root_args(
    cl: *mut ID3D12GraphicsCommandList,
    ops: &EmuClOps,
    bs: &BindState,
    graphics: bool,
    map: Option<&[i32]>,
) {
    // SAFETY: caller upholds the same contract; no CBV-shrink conversion (host RS).
    unsafe { bind_root_args_impl(cl, ops, bs, graphics, map, &[], &[], None) };
}

// SAFETY: Caller guarantees `cl` is live and every `ops` function pointer is an unhooked original.
unsafe fn bind_root_args_tracked(
    cl: *mut ID3D12GraphicsCommandList,
    ops: &EmuClOps,
    bs: &BindState,
    graphics: bool,
    map: Option<&[i32]>,
    last: &mut Vec<BoundRootArg>,
) {
    // SAFETY: caller upholds the same contract.
    unsafe { bind_root_args_impl(cl, ops, bs, graphics, map, &[], &[], Some(last)) };
}

// SAFETY: Caller guarantees `cl` is live, `shrink_vas` values are live GPU VAs and
// every `ops` function pointer is an unhooked original.
unsafe fn bind_gfx_root_args_shrink(
    cl: *mut ID3D12GraphicsCommandList,
    ops: &EmuClOps,
    bs: &BindState,
    map: &[i32],
    shrink: &[(u32, u32)],
    shrink_vas: &[(u32, u64)],
) {
    // SAFETY: caller upholds the same contract.
    unsafe { bind_root_args_impl(cl, ops, bs, true, Some(map), shrink, shrink_vas, None) };
}

// SAFETY: Caller guarantees `cl` is live, `shrink_vas` values are live GPU VAs and
// every `ops` function pointer is an unhooked original.
unsafe fn bind_gfx_root_args_shrink_tracked(
    cl: *mut ID3D12GraphicsCommandList,
    ops: &EmuClOps,
    bs: &BindState,
    map: &[i32],
    shrink: &[(u32, u32)],
    shrink_vas: &[(u32, u64)],
    last: &mut Vec<BoundRootArg>,
) {
    // SAFETY: caller upholds the same contract.
    unsafe { bind_root_args_impl(cl, ops, bs, true, Some(map), shrink, shrink_vas, Some(last)) };
}

// SAFETY: Caller guarantees `cl` is live and `ops` function pointers are unhooked originals.
unsafe fn bind_compute_off(
    cl: *mut ID3D12GraphicsCommandList,
    ops: &EmuClOps,
    idx: u32,
    off: &[u32; 6],
    off_va: u64,
    off_is_cbv: bool,
) -> bool {
    if idx == u32::MAX {
        return false;
    }
    if off_is_cbv {
        if let Some(f) = ops.set_compute_cbv {
            // SAFETY: Caller guarantees `cl` is live and `f` is an unhooked original.
            unsafe { f(cl, idx, off_va) };
            true
        } else {
            false
        }
    } else if let Some(f) = ops.set_compute_consts {
        // SAFETY: Caller guarantees `cl` is live and `f` is an unhooked original.
        unsafe { f(cl, idx, EMU_OFF_DWORDS, off.as_ptr() as *const c_void, 0) };
        true
    } else {
        false
    }
}

// SAFETY: Caller guarantees `cl` is live and `ops` function pointers are unhooked originals.
unsafe fn bind_graphics_off(
    cl: *mut ID3D12GraphicsCommandList,
    ops: &EmuClOps,
    idx: u32,
    off: &[u32; 6],
    off_va: u64,
    off_is_cbv: bool,
) -> bool {
    if idx == u32::MAX {
        return false;
    }
    if off_is_cbv {
        if let Some(f) = ops.set_graphics_cbv {
            // SAFETY: Caller guarantees `cl` is live and `f` is an unhooked original.
            unsafe { f(cl, idx, off_va) };
            true
        } else {
            false
        }
    } else if let Some(f) = ops.set_graphics_consts {
        // SAFETY: Caller guarantees `cl` is live and `f` is an unhooked original.
        unsafe { f(cl, idx, EMU_OFF_DWORDS, off.as_ptr() as *const c_void, 0) };
        true
    } else {
        false
    }
}

/// One reservation attempt (scan existing blocks, lazily grow up to the cap).
///
/// # Safety
/// Caller must hold the device serialization lock; `d.fence` (if present) must
/// be a live COM object and `ops` must hold unhooked originals.
unsafe fn reserve_upload_slots_once(
    d: &mut EmuDevice,
    s: &mut ClState,
    total_chunks: u64,
    ops: &EmuClOps,
) -> u64 {
    if total_chunks == 0 {
        return 0;
    }
    let dev_ptr = d.dev.as_ptr();
    let create_buf = ops.create_buffer;
    let completed = d.completed_device_fence();
    let mut accepted = {
        let u = &mut d.upload_ring;
        reserve_upload_ring_existing(
            &mut u.slot_pending,
            &mut u.slot_reserva_id,
            &mut u.cursor,
            &mut u.reserva_id_next,
            total_chunks,
            completed,
            &mut s.emu_upload_slots,
        )
    };
    if accepted >= total_chunks {
        return accepted;
    }
    let (new_blocks, _final) = plan_upload_growth(
        d.upload_ring.blocks.len(),
        UPLOAD_SLOTS,
        UPLOAD_MAX_BLOCKS,
        accepted,
        total_chunks,
    );
    if new_blocks == 0 {
        return accepted;
    }
    let Some(create_buf) = create_buf else {
        return accepted;
    };
    for _ in 0..new_blocks {
        let next_block_idx = d.upload_ring.blocks.len() as u32;
        // SAFETY: `dev_ptr` is live and `create_buf` is an unhooked original.
        let Some(block) = (unsafe {
            create_upload_block(dev_ptr, create_buf, next_block_idx)
        }) else {
            break;
        };
        d.upload_ring.blocks.push(block);
        let total_slots = d.upload_ring.blocks.len() * UPLOAD_SLOTS as usize;
        d.upload_ring.slot_pending.resize(total_slots, 0);
        d.upload_ring.slot_reserva_id.resize(total_slots, 0);
    }
    let more = {
        let u = &mut d.upload_ring;
        reserve_upload_ring_existing(
            &mut u.slot_pending,
            &mut u.slot_reserva_id,
            &mut u.cursor,
            &mut u.reserva_id_next,
            total_chunks - accepted,
            completed,
            &mut s.emu_upload_slots,
        )
    };
    accepted += more;
    accepted
}

static MAX_OBSERVED_INFLIGHT: AtomicU64 = AtomicU64::new(0);
static INFLIGHT_WAIT_COUNT: AtomicU64 = AtomicU64::new(0);
static PACING_WARN_COUNT: AtomicU64 = AtomicU64::new(0);

/// Maximum observed active (assigned but not yet fence-completed) emulated
/// submissions seen at submission time (diagnostic/test counter).
pub fn debug_max_observed_inflight() -> u64 {
    MAX_OBSERVED_INFLIGHT.load(Ordering::Relaxed)
}

/// Number of times a new emulated submission had to pace/wait for the in-flight
/// cap (`MESH_HYBRID_MAX_INFLIGHT` / test override).
pub fn debug_inflight_wait_count() -> u64 {
    INFLIGHT_WAIT_COUNT.load(Ordering::Relaxed)
}

/// Resets the in-flight pacing diagnostic counters (tests).
pub fn debug_reset_inflight_stats() {
    MAX_OBSERVED_INFLIGHT.store(0, Ordering::Relaxed);
    INFLIGHT_WAIT_COUNT.store(0, Ordering::Relaxed);
    PACING_WARN_COUNT.store(0, Ordering::Relaxed);
}

fn log_pacing_warn(msg: &str) {
    let n = PACING_WARN_COUNT.fetch_add(1, Ordering::Relaxed);
    if capture_enabled() && (n < 16 || n.is_multiple_of(1024)) {
        capture_log("warn", msg);
    }
}

/// Lazily creates the per-device auto-reset Win32 event used for paced waits.
// SAFETY: `d` is locked by the caller; event handle is owned by `d`.
unsafe fn ensure_pacing_event(d: &mut EmuDevice) -> HANDLE {
    if let Some(h) = d.pacing_event {
        if !h.is_null() {
            return h;
        }
    }
    // SAFETY: Null security attributes/name create an unnamed auto-reset event
    // (`bManualReset = 0`, initially non-signaled); the returned handle is
    // owned by `d` and closed in `Drop`.
    let h = unsafe { CreateEventW(ptr::null(), 0, 0, ptr::null()) };
    if h.is_null() {
        log_pacing_warn("emu: pacing CreateEventW fallo; se omite espera con evento");
        return ptr::null_mut();
    }
    d.pacing_event = Some(h);
    h
}

/// Bounded wait for `fence->GetCompletedValue() >= target`, using the Win32
/// event with `SetEventOnCompletion` + `WaitForSingleObject` in slices when
/// available, with a poll fallback. Never blocks beyond `deadline`.
// SAFETY: `fence` must be a live `ID3D12Fence*`; `event` is either null or a
// valid Win32 event handle.
unsafe fn wait_pacing_fence(
    fence: *mut ID3D12Fence,
    event: HANDLE,
    target: u64,
    deadline: Instant,
) -> bool {
    if fence.is_null() {
        return false;
    }
    let mut use_event = !event.is_null();
    loop {
        // SAFETY: `fence` is live.
        let completed = unsafe { ((*(*fence).vtbl).get_completed_value)(fence) };
        if completed >= target {
            return true;
        }
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        let rem = deadline.saturating_duration_since(now);
        if use_event {
            // SAFETY: `event` is a valid Win32 event handle owned by the device.
            // Clear any stale signal from a previous slice/target before arming.
            let _ = unsafe { ResetEvent(event) };
            // SAFETY: `fence` is live, `event` is a valid event handle.
            let hr = unsafe {
                ((*(*fence).vtbl).set_event_on_completion)(fence, target, event)
            };
            if hr < 0 {
                log_pacing_warn(&format!(
                    "emu: pacing SetEventOnCompletion fallo hr=0x{:08x}; se usa polling acotado",
                    hr as u32
                ));
                use_event = false;
            } else {
                let slice = rem
                    .min(Duration::from_millis(u64::from(PACING_WAIT_SLICE_MS)))
                    .as_millis()
                    .max(1) as u32;
                // SAFETY: `event` is a valid Win32 event handle.
                let wr = unsafe { WaitForSingleObject(event, slice) };
                if wr == WAIT_OBJECT_0 || wr == WAIT_TIMEOUT {
                    continue;
                }
                log_pacing_warn(&format!(
                    "emu: pacing WaitForSingleObject fallo result={wr}; se usa polling acotado"
                ));
                use_event = false;
            }
        }
        let poll = Duration::from_micros(FENCE_WAIT_POLL_US).min(rem);
        std::thread::sleep(poll.max(Duration::from_micros(1)));
    }
}

/// Waits (bounded by `deadline`) until the device fence reaches `target`.
/// Does not hold any additional lock internally.
fn wait_device_fence_at_least(d: &EmuDevice, target: u64, deadline: Instant) -> bool {
    let Some(f) = d.fence.as_ref() else {
        return false;
    };
    loop {
        // SAFETY: `f` is live and owned by `d`.
        let completed = unsafe { ((*(*f.as_ptr()).vtbl).get_completed_value)(f.as_ptr()) };
        if completed >= target {
            return true;
        }
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        let rem = deadline.saturating_duration_since(now);
        let poll = Duration::from_micros(FENCE_WAIT_POLL_US).min(rem);
        std::thread::sleep(poll.max(Duration::from_micros(1)));
    }
}

/// Reserves up to `total_chunks` upload-ring slots, appending reservations to
/// `s.emu_upload_slots` and returning how many were accepted. The ring is a
/// sequence of 4096-slot × 256 B blocks: a fast circular scan reuses freed
/// slots first; when capacity is exhausted new blocks are created lazily via
/// `ops.create_buffer` up to [`UPLOAD_MAX_BLOCKS`]. If only in-flight submitted
/// slots block the request, waits boundedly on the device fence for completion
/// so callers avoid dropping draws.
///
/// # Safety
/// Caller must hold the device serialization lock; `d.fence` (if present) must
/// be a live COM object and `ops` must hold unhooked originals.
unsafe fn reserve_upload_slots(
    d: &mut EmuDevice,
    s: &mut ClState,
    total_chunks: u64,
    ops: &EmuClOps,
) -> u64 {
    if total_chunks == 0 {
        return 0;
    }
    let mut accepted = 0u64;
    let mut deadline: Option<Instant> = None;
    loop {
        let remaining = total_chunks - accepted;
        // SAFETY: caller upholds the device lock and ops contract.
        let more = unsafe { reserve_upload_slots_once(d, s, remaining, ops) };
        accepted += more;
        if accepted >= total_chunks {
            return accepted;
        }
        let total_slots = d.upload_ring.blocks.len().saturating_mul(UPLOAD_SLOTS as usize) as u64;
        if accepted == 0 && total_chunks > total_slots {
            return accepted;
        }
        let completed = d.completed_device_fence();
        let Some(min_fv) = min_inflight_upload_fence(&d.upload_ring.slot_pending, completed)
        else {
            // Only unsubmitted RESERVED/free slots remain: waiting on the GPU
            // fence cannot make progress (and we must never block a submitter
            // that needs the device lock to assign a fence).
            let _unsubmitted = upload_ring_has_reserved(&d.upload_ring.slot_pending);
            return accepted;
        };
        let dl = *deadline.get_or_insert_with(|| {
            Instant::now() + Duration::from_millis(FENCE_WAIT_BUDGET_MS)
        });
        if !wait_device_fence_at_least(d, min_fv, dl) {
            return accepted;
        }
    }
}

/// Shared single-slot upload reservation (used by the `ExecuteIndirect` path)
/// with the same multi-block growth logic as [`reserve_upload_slots`].
///
/// # Safety
/// Same contract as [`reserve_upload_slots`].
unsafe fn reserve_one_upload_slot(
    d: &mut EmuDevice,
    s: &mut ClState,
    ops: &EmuClOps,
) -> bool {
    // SAFETY: Caller upholds the device-lock/ops contract of `reserve_upload_slots`.
    unsafe { reserve_upload_slots(d, s, 1, ops) == 1 }
}

// ---------------------------------------------------------------------------
// Per-CL scratch range isolation (fast slots / fallback bases / exclusive AS)
// ---------------------------------------------------------------------------
fn trace_slots_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var("MESH_HYBRID_TRACE_SLOTS").ok().is_some_and(|v| {
            v == "1" || v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("on")
        })
    })
}

fn trace_scratch_slot(cl: u64, kind: ScratchOwnerKind, base: u64, lo: u64, hi: u64) {
    let msg = format!(
        "scratch_slot cl={} kind={} base={} lo={} hi={} len={}",
        cl,
        kind as u8,
        base,
        lo,
        hi,
        hi.saturating_sub(lo)
    );
    if capture_enabled() {
        capture_log("info", &msg);
    }
    eprintln!("[mh_slot] {msg}");
}

/// Ensures `s` owns a FAST/compacted 4 MiB base slot; returns its slot index.
///
/// Hot path: a cached slot whose recorded `emu_scratch_gen` still matches is
/// reused with zero owner scans and zero COM calls (reset/upload-reset bumps
/// the generation and clears the slot). On acquisition, the owner reserves the
/// full 4 MiB window probe ranges from the start (index window + 64 KiB
/// draw-args + trash) so no other CL or fallback allocation can overlap it.
fn ensure_cl_fast_slot(d: &mut EmuDevice, s: &mut ClState) -> Option<u32> {
    let gen = s.emu_scratch_gen;
    if s.emu_scratch_fast_slot != SCRATCH_NO_SLOT && s.emu_scratch_fast_owner_gen == gen {
        s.emu_scratch_has_owner = true;
        return Some(s.emu_scratch_fast_slot);
    }
    d.drain_scratch_owners();
    if s.emu_scratch_fast_slot != SCRATCH_NO_SLOT {
        let base = u64::from(s.emu_scratch_fast_slot) * SCRATCH_SLOT_STRIDE;
        if d.scratch_owner_present(s.id, gen, ScratchOwnerKind::Fast, base) {
            s.emu_scratch_fast_owner_gen = gen;
            s.emu_scratch_has_owner = true;
            return Some(s.emu_scratch_fast_slot);
        }
        s.emu_scratch_fast_slot = SCRATCH_NO_SLOT;
        s.emu_scratch_fast_owner_gen = 0;
    }
    for slot in 0..d.scratch_fast_slot_count {
        let base = u64::from(slot) * SCRATCH_SLOT_STRIDE;
        // Full-window probe: data [base, base+4 MiB), extra [base+48 MiB,
        // +64 KiB) (covers draw-args + VS params record) and trash [base+
        // K_TRASH_OFFSET, +16 B).
        let Some(probe) = crate::logic::try_alloc_scratch_at_base(
            &[],
            &[],
            slot,
            base,
            d.scratch_total_bytes,
            SCRATCH_SLOT_STRIDE,
            0,
            0,
            true,
            true,
            0,
        ) else {
            continue;
        };
        let foreign_base_collision = d
            .scratch_owners
            .iter()
            .any(|o| o.owner_cl != s.id && o.base == base);
        let pending_conflict = s.pending_allocs.iter().any(|a| probe.conflicts_with(a));
        if foreign_base_collision
            || pending_conflict
            || d.scratch_alloc_conflicts_other(s.id, &probe)
        {
            continue;
        }
        let mut ranges = Vec::with_capacity(2);
        for &(lo, hi) in &probe.live_ranges() {
            if lo < hi {
                ranges.push((lo, hi));
            }
        }
        let mut trash = Vec::with_capacity(1);
        let (tlo, thi) = probe.trash_range();
        if tlo < thi {
            trash.push((tlo, thi));
        }
        d.scratch_owners.push(ScratchOwner {
            owner_cl: s.id,
            gen,
            kind: ScratchOwnerKind::Fast,
            base,
            fence: 0,
            ranges,
            trash,
        });
        s.emu_scratch_fast_slot = slot;
        s.emu_scratch_fast_owner_gen = gen;
        s.emu_scratch_has_owner = true;
        return Some(slot);
    }
    None
}

/// Searches `[scratch_fallback_start, scratch_base_max]` for the first
/// 256-byte-aligned base whose live ranges do not overlap any active owner /
/// pending live or trash range and whose trash never overlaps foreign or
/// pending live ranges (trash-vs-trash overlap is allowed). Also used for large
/// index-only partitions (`index_only = true`) when the 4 MiB FAST window does
/// not fit or all 12 FAST slots are occupied by other CLs. All owners' ranges
/// (including same-CL FAST full-window reservations) are treated as obstacles
/// so a large/fallback base can never collide with an owned FAST window.
#[allow(clippy::too_many_arguments)]
fn alloc_fallback_base(
    d: &mut EmuDevice,
    owner_cl: u64,
    gen: u64,
    existing: &[ScratchSlotAlloc],
    used_idx: u64,
    idx_region: u64,
    used_vtx: u64,
    index_only: bool,
    compacted: bool,
    vertex_bytes: u64,
) -> Option<u64> {
    let total = d.scratch_total_bytes;
    let start = d.scratch_fallback_start;
    let max = d.scratch_base_max;
    if start > max {
        return None;
    }
    // Obstacles from all active owners' live/trash ranges (including FAST
    // owners that reserve their complete window) + exact bases.
    let mut obstacles_live: Vec<(u64, u64)> = Vec::new();
    let mut obstacles_trash: Vec<(u64, u64)> = Vec::new();
    let mut forbidden_bases: Vec<u64> = Vec::new();
    for o in &d.scratch_owners {
        // Same-CL reuse is ordered by barriers; only foreign owners and the
        // CL's own FAST full-window reservations block a new base. Same-CL
        // AS/FALLBACK owners are skipped so AS+non-AS interleaving works.
        if o.owner_cl == owner_cl && o.kind != ScratchOwnerKind::Fast {
            continue;
        }
        forbidden_bases.push(o.base);
        obstacles_live.extend_from_slice(&o.ranges);
        obstacles_trash.extend_from_slice(&o.trash);
    }
    // Pending allocations of the current batch (own items) are also disjoint:
    // their live ranges forbid candidate live+trash; their trash only forbids
    // candidate live.
    for a in existing {
        for &(lo, hi) in &a.live_ranges() {
            if lo < hi {
                obstacles_live.push((lo, hi));
            }
        }
        let (tlo, thi) = a.trash_range();
        if tlo < thi {
            obstacles_trash.push((tlo, thi));
        }
    }
    let candidate = find_free_scratch_base(
        &obstacles_live,
        &obstacles_trash,
        &forbidden_bases,
        start,
        max,
        total,
        used_idx,
        idx_region,
        used_vtx,
        index_only,
        compacted,
        vertex_bytes,
    )?;
    // Final validation against the same pure allocator used everywhere else.
    crate::logic::try_alloc_scratch_at_base(
        existing,
        &[],
        0,
        candidate,
        total,
        used_idx,
        idx_region,
        used_vtx,
        index_only,
        compacted,
        vertex_bytes,
    )?;
    d.scratch_owners.push(ScratchOwner {
        owner_cl,
        gen,
        kind: ScratchOwnerKind::Fallback,
        base: candidate,
        fence: 0,
        ranges: Vec::new(),
        trash: Vec::new(),
    });
    Some(candidate)
}

/// Reserves the exclusive AS scratch base (`0`) for `s`, serializing AS+MS
/// reclaim across CLs via the device fence. Waits boundedly when blocking
/// foreign owners are already submitted/in flight; returns false only when an
/// unsubmitted foreign owner blocks progress or the wait budget expires.
fn ensure_cl_as_owner(d: &mut EmuDevice, s: &mut ClState) -> bool {
    let deadline = Instant::now() + Duration::from_millis(FENCE_WAIT_BUDGET_MS);
    loop {
        d.drain_scratch_owners();
        let gen = s.emu_scratch_gen;
        // Reuse ONLY an AS owner of the current recording generation.
        if d.scratch_owners.iter().any(|o| {
            o.kind == ScratchOwnerKind::As && scratch_owner_active(o.owner_cl, o.gen, s.id, gen)
        }) {
            s.emu_scratch_as_owned = true;
            s.emu_scratch_has_owner = true;
            return true;
        }
        // Exclusivity across distinct CLs: any AS owner (old or current gen) or
        // any scratch owner of another CL blocks a new AS reservation.
        let mut blocked = false;
        let mut has_unsubmitted_blocker = false;
        let mut min_fv: Option<u64> = None;
        for o in &d.scratch_owners {
            if o.owner_cl == s.id {
                continue;
            }
            blocked = true;
            if o.fence == 0 {
                has_unsubmitted_blocker = true;
            } else {
                min_fv = Some(min_fv.map_or(o.fence, |m: u64| m.min(o.fence)));
            }
        }
        if !blocked {
            d.scratch_owners.push(ScratchOwner {
                owner_cl: s.id,
                gen,
                kind: ScratchOwnerKind::As,
                base: 0,
                fence: 0,
                ranges: vec![(0, u64::from(K_SCRATCH_TOTAL))],
                trash: Vec::new(),
            });
            s.emu_scratch_as_owned = true;
            s.emu_scratch_has_owner = true;
            if trace_slots_enabled() {
                trace_scratch_slot(s.id, ScratchOwnerKind::As, 0, 0, u64::from(K_SCRATCH_TOTAL));
            }
            return true;
        }
        if has_unsubmitted_blocker {
            return false;
        }
        let Some(target) = min_fv else {
            return false;
        };
        let completed = d.completed_device_fence();
        if target <= completed {
            continue;
        }
        if Instant::now() >= deadline || !wait_device_fence_at_least(d, target, deadline) {
            return false;
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ScratchAllocError {
    /// Fusion batch cap reached; caller flushes the batch and retries.
    BatchFull,
    /// Occupied by other CLs / in-flight owners; waiting on the device fence
    /// may free capacity.
    Occupied,
    /// Request cannot fit anywhere regardless of occupancy.
    Infeasible,
}

fn fallback_base_feasible(
    d: &EmuDevice,
    used_idx: u64,
    idx_region: u64,
    used_vtx: u64,
    index_only: bool,
    compacted: bool,
    vertex_bytes: u64,
) -> bool {
    find_free_scratch_base(
        &[],
        &[],
        &[],
        d.scratch_fallback_start,
        d.scratch_base_max,
        d.scratch_total_bytes,
        used_idx,
        idx_region,
        used_vtx,
        index_only,
        compacted,
        vertex_bytes,
    )
    .is_some()
}

/// Allocates one scratch item for `s`: FAST items use the CL's owned 4 MiB
/// slot, tightly packed sequentially via the O(1) pure allocator
/// [`crate::logic::try_alloc_scratch_fast_seq`] (no Vec/heap/interval sorting).
/// Oversized index-only items (>4 MiB), window exhaustion or no free FAST slot
/// route to a non-overlapping large/fallback base (`index_only = true`).
/// FALLBACK items use one per-batch base from `emu_scratch_fallback_bases`
/// (index = pending batch length) or allocate a new non-overlapping base.
///
/// Waiting/retrying for in-flight owners is handled by [`alloc_cl_scratch_item`].
#[allow(clippy::too_many_arguments)]
fn alloc_cl_scratch_item_attempt(
    d: &mut EmuDevice,
    s: &mut ClState,
    is_fast: bool,
    used_idx_bytes: u64,
    idx_region: u64,
    used_vtx_bytes: u64,
    compacted: bool,
    vertex_bytes: u64,
) -> Result<ScratchSlotAlloc, ScratchAllocError> {
    if used_idx_bytes == 0 || used_idx_bytes > u64::from(K_SCRATCH_CAP) {
        return Err(ScratchAllocError::Infeasible);
    }
    // Fusion batch cap: at most `scratch_ring_slots`
    // (`SCRATCH_FUSION_BATCH_CAP` = 32) pending items per batch, independent
    // from the physical FAST slot count (12). The fusion caller flushes and
    // retries; the immediate path has empty `pending_allocs`.
    if scratch_batch_full(s.pending_allocs.len(), d.scratch_ring_slots) {
        return Err(ScratchAllocError::BatchFull);
    }
    if is_fast {
        if used_idx_bytes <= SCRATCH_SLOT_STRIDE {
            if let Some(slot) = ensure_cl_fast_slot(d, s) {
                let win_base = u64::from(slot) * SCRATCH_SLOT_STRIDE;
                if let Some(alloc) = crate::logic::try_alloc_scratch_fast_seq(
                    &s.pending_allocs,
                    slot,
                    win_base,
                    SCRATCH_SLOT_STRIDE,
                    d.scratch_total_bytes,
                    used_idx_bytes,
                    idx_region,
                    used_vtx_bytes,
                    true,
                    compacted,
                    vertex_bytes,
                ) {
                    // The FAST owner already reserves the whole window
                    // (index + 64 KiB extra + trash), so no per-draw conflict
                    // scan or touch_scratch_owner is needed.
                    return Ok(alloc);
                }
            }
        }
        // Large index-only partition or window exhausted: first try the
        // O(batch)-scan sequential fallback packer (no Vec/sort per item). It
        // starts after the CL's own FAST window so it never overlaps the
        // window's full reservation.
        let base_idx = s.pending_allocs.len();
        let own_fast_end = if s.emu_scratch_fast_slot != SCRATCH_NO_SLOT
            && s.emu_scratch_fast_owner_gen == s.emu_scratch_gen
        {
            u64::from(s.emu_scratch_fast_slot.saturating_add(1)) * SCRATCH_SLOT_STRIDE
        } else {
            0
        };
        if let Some(alloc) = crate::logic::try_alloc_scratch_fallback_seq(
            &s.pending_allocs,
            base_idx as u32,
            own_fast_end,
            d.scratch_base_max,
            d.scratch_total_bytes,
            used_idx_bytes,
            idx_region,
            0,
            true,
            compacted,
            vertex_bytes,
        ) {
            if !d.scratch_alloc_conflicts_other(s.id, &alloc) {
                d.push_scratch_owner_with_alloc(
                    s.id,
                    s.emu_scratch_gen,
                    ScratchOwnerKind::Fallback,
                    &alloc,
                );
                s.emu_scratch_has_owner = true;
                return Ok(alloc);
            }
        }
        // General fallback search for holes / mixed foreign owners.
        d.drain_scratch_owners();
        let Some(new_base) = alloc_fallback_base(
            d,
            s.id,
            s.emu_scratch_gen,
            &s.pending_allocs,
            used_idx_bytes,
            idx_region,
            0,
            true,
            compacted,
            vertex_bytes,
        ) else {
            return Err(
                if fallback_base_feasible(
                    d,
                    used_idx_bytes,
                    idx_region,
                    0,
                    true,
                    compacted,
                    vertex_bytes,
                ) {
                    ScratchAllocError::Occupied
                } else {
                    ScratchAllocError::Infeasible
                },
            );
        };
        let Some(alloc) = crate::logic::try_alloc_scratch_at_base(
            &s.pending_allocs,
            &[],
            base_idx as u32,
            new_base,
            d.scratch_total_bytes,
            used_idx_bytes,
            idx_region,
            0,
            true,
            compacted,
            vertex_bytes,
        ) else {
            return Err(ScratchAllocError::Infeasible);
        };
        d.touch_scratch_owner(
            s.id,
            s.emu_scratch_gen,
            ScratchOwnerKind::Fallback,
            new_base,
            &alloc,
        );
        s.emu_scratch_has_owner = true;
        Ok(alloc)
    } else {
        d.drain_scratch_owners();
        let base_idx = s.pending_allocs.len();
        // Reuse a fallback base already owned by this CL at this batch index.
        if let Some(&base) = s.emu_scratch_fallback_bases.get(base_idx) {
            if let Some(alloc) = crate::logic::try_alloc_scratch_at_base(
                &s.pending_allocs,
                &[],
                base_idx as u32,
                base,
                d.scratch_total_bytes,
                used_idx_bytes,
                idx_region,
                used_vtx_bytes,
                false,
                compacted,
                vertex_bytes,
            ) {
                if !d.scratch_alloc_conflicts_other(s.id, &alloc) {
                    d.touch_scratch_owner(
                        s.id,
                        s.emu_scratch_gen,
                        ScratchOwnerKind::Fallback,
                        base,
                        &alloc,
                    );
                    s.emu_scratch_has_owner = true;
                    return Ok(alloc);
                }
            }
        }
        let Some(new_base) = alloc_fallback_base(
            d,
            s.id,
            s.emu_scratch_gen,
            &s.pending_allocs,
            used_idx_bytes,
            idx_region,
            used_vtx_bytes,
            false,
            compacted,
            vertex_bytes,
        ) else {
            return Err(if fallback_base_feasible(
                d,
                used_idx_bytes,
                idx_region,
                used_vtx_bytes,
                false,
                compacted,
                vertex_bytes,
            ) {
                ScratchAllocError::Occupied
            } else {
                ScratchAllocError::Infeasible
            });
        };
        let Some(alloc) = crate::logic::try_alloc_scratch_at_base(
            &s.pending_allocs,
            &[],
            base_idx as u32,
            new_base,
            d.scratch_total_bytes,
            used_idx_bytes,
            idx_region,
            used_vtx_bytes,
            false,
            compacted,
            vertex_bytes,
        ) else {
            return Err(ScratchAllocError::Infeasible);
        };
        d.touch_scratch_owner(
            s.id,
            s.emu_scratch_gen,
            ScratchOwnerKind::Fallback,
            new_base,
            &alloc,
        );
        s.emu_scratch_has_owner = true;
        if base_idx < s.emu_scratch_fallback_bases.len() {
            s.emu_scratch_fallback_bases[base_idx] = new_base;
        } else {
            s.emu_scratch_fallback_bases.push(new_base);
        }
        Ok(alloc)
    }
}

/// Allocates one scratch item for `s`, waiting boundedly for in-flight
/// submitted owner fences to complete when occupancy blocks the request.
///
/// # Safety
/// Caller holds the device serialization lock (`inner`).
#[allow(clippy::too_many_arguments)]
unsafe fn alloc_cl_scratch_item(
    d: &mut EmuDevice,
    s: &mut ClState,
    is_fast: bool,
    used_idx_bytes: u64,
    idx_region: u64,
    used_vtx_bytes: u64,
    compacted: bool,
    vertex_bytes: u64,
) -> Option<ScratchSlotAlloc> {
    let deadline = Instant::now() + Duration::from_millis(FENCE_WAIT_BUDGET_MS);
    loop {
        match alloc_cl_scratch_item_attempt(
            d,
            s,
            is_fast,
            used_idx_bytes,
            idx_region,
            used_vtx_bytes,
            compacted,
            vertex_bytes,
        ) {
            Ok(alloc) => return Some(alloc),
            Err(ScratchAllocError::BatchFull) => return None,
            Err(ScratchAllocError::Infeasible) => {
                note_scratch_clamped("infeasible", used_idx_bytes);
                return None;
            }
            Err(ScratchAllocError::Occupied) => {
                d.drain_scratch_owners();
                let completed = d.completed_device_fence();
                if Instant::now() >= deadline {
                    return None;
                }
                let target = d.min_inflight_scratch_fence(completed)?;
                if !wait_device_fence_at_least(d, target, deadline) {
                    return None;
                }
            }
        }
    }
}

fn release_scratch_owners_unsubmitted(d: &mut EmuDevice, owner_cl: u64) {
    d.scratch_owners.retain(|o| {
        !scratch_owner_should_release_unsubmitted(o.owner_cl, o.fence, owner_cl)
    });
}


/// Diagnostic snapshot of a command list's reserved upload-ring slots.
pub fn debug_upload_slots(cl: *mut c_void) -> Vec<(u32, u64)> {
    let Some(arc) = find_cl_state(cl as usize) else {
        return Vec::new();
    };
    let slots = match arc.lock() {
        Ok(s) => s
            .emu_upload_slots
            .iter()
            .map(|r| (r.slot, r.reserva_id))
            .collect(),
        Err(p) => p
            .into_inner()
            .emu_upload_slots
            .iter()
            .map(|r| (r.slot, r.reserva_id))
            .collect(),
    };
    slots
}

/// Total byte size of the device scratch pool (`0` when the device has no
/// emulation scratch or is unknown). Exposed for GPU tests/diagnostics.
pub fn debug_scratch_total_bytes(dev: *mut c_void) -> u64 {
    let Some(ds) = find_emu_device(dev as usize) else {
        return 0;
    };
    let Ok(d) = ds.inner.lock() else {
        return 0;
    };
    d.scratch_total_bytes
}

/// Number of usable 4 MiB FAST slots in the device scratch pool (`0` when
/// unknown). This is the physical FAST window capacity (<= 12), not the
/// fusion batch admission cap (32).
pub fn debug_scratch_fast_slot_count(dev: *mut c_void) -> u32 {
    let Some(ds) = find_emu_device(dev as usize) else {
        return 0;
    };
    let Ok(d) = ds.inner.lock() else {
        return 0;
    };
    d.scratch_fast_slot_count
}

/// Device fusion batch admission cap stored in `scratch_ring_slots`
/// (`SCRATCH_FUSION_BATCH_CAP` = 32; `0` when unknown).
pub fn debug_scratch_fusion_batch_cap(dev: *mut c_void) -> u32 {
    let Some(ds) = find_emu_device(dev as usize) else {
        return 0;
    };
    let Ok(d) = ds.inner.lock() else {
        return 0;
    };
    d.scratch_ring_slots
}

/// Diagnostic snapshot of the active per-CL scratch reservations (for
/// `gpu_v0109_parallel_cl_scratch_debug_layer` and `MESH_HYBRID_TRACE_SLOTS=1`).
pub fn debug_scratch_ranges(dev: *mut c_void) -> Vec<ScratchDebugRange> {
    let Some(ds) = find_emu_device(dev as usize) else {
        return Vec::new();
    };
    let Ok(mut d) = ds.inner.lock() else {
        return Vec::new();
    };
    d.drain_scratch_owners();
    let mut out = Vec::new();
    for o in &d.scratch_owners {
        // Owners that never received any allocation range are bookkeeping-only
        // (or freed as unsubmitted); skip them instead of emitting lo=hi=base.
        for &(lo, hi) in &o.ranges {
            if lo < hi {
                out.push(ScratchDebugRange {
                    cl_id: o.owner_cl,
                    kind: o.kind as u8,
                    base: o.base,
                    lo,
                    hi,
                    fence: o.fence,
                });
            }
        }
    }
    out
}

/// Diagnostic `(hits, misses)` counters of the device TopologyCache.
pub fn debug_topo_cache_stats(dev: *mut c_void) -> (u64, u64) {
    let Some(ds) = find_emu_device(dev as usize) else {
        return (0, 0);
    };
    let Ok(d) = ds.inner.lock() else {
        return (0, 0);
    };
    (d.topo_cache.hits, d.topo_cache.misses)
}

/// Diagnostic `(plan_topo_miss calls, can_admit_batch calls)` made by
/// TopologyCache batch planning on the device.
pub fn debug_topo_plan_stats(dev: *mut c_void) -> (u64, u64) {
    let Some(ds) = find_emu_device(dev as usize) else {
        return (0, 0);
    };
    let Ok(d) = ds.inner.lock() else {
        return (0, 0);
    };
    (d.topo_plan_calls, d.topo_can_admit_calls)
}

// ---------------------------------------------------------------------------
// PSO creation helpers (`pipeline_lib.bin` -> `pso_cache.bin` v2 -> cold)
// ---------------------------------------------------------------------------
fn utf16_nul(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

#[allow(clippy::too_many_arguments)]
// SAFETY: Caller guarantees `dev` is a live `ID3D12Device*`, `rs` is live or null, and `ops` are unhooked originals.
unsafe fn create_cs_pso(
    dev: *mut ID3D12Device,
    rs: *mut ID3D12RootSignature,
    cs: &[u8],
    ops: &EmuDeviceOps,
    layout_hash: u64,
    bundle_crc32: u32,
    stage: PsoStage,
    aux_hash: u64,
) -> Result<ComPtr<ID3D12PipelineState>, HRESULT> {
    let create_cs = ops.create_compute_pso.ok_or(E_INVALIDARG)?;
    if dev.is_null() || rs.is_null() || cs.is_empty() {
        return Err(E_INVALIDARG);
    }
    if is_pso_variant_failed(dev as usize, layout_hash, stage, aux_hash) {
        return Err(E_INVALIDARG);
    }
    let mut cd = D3D12ComputePipelineStateDesc {
        p_root_signature: rs as *mut c_void,
        cs: D3D12ShaderBytecode {
            p_shader_bytecode: cs.as_ptr() as *const c_void,
            bytecode_length: cs.len(),
        },
        node_mask: 0,
        cached_pso: D3D12CachedPipelineState {
            p_cached_blob: ptr::null(),
            cached_blob_size_in_bytes: 0,
        },
        flags: 0,
    };

    // 1. Try ID3D12PipelineLibrary1
    if bundle_crc32 != 0 {
        // SAFETY: `dev` is a live `ID3D12Device*`.
        let lib_ptr = unsafe { get_pipeline_library_ptr(dev) };
        if !lib_ptr.is_null() {
            // SAFETY: `get_pipeline_library_ptr` AddRef'd `lib_ptr`.
            let lib = unsafe { ComPtr::from_raw(lib_ptr) }.unwrap();
            let key = utf16_nul(&make_pipeline_key(
                layout_hash,
                stage as u32,
                bundle_crc32,
                aux_hash,
            ));
            let mut out: *mut c_void = ptr::null_mut();
            // SAFETY: `lib`, `key`, and `cd` are valid for the call.
            let hr = unsafe {
                ((*(*lib.as_ptr()).vtbl).base.load_compute_pipeline)(
                    lib.as_ptr() as *mut _,
                    key.as_ptr(),
                    &cd as *const _ as *const c_void,
                    &IID_ID3D12_PIPELINE_STATE,
                    &mut out,
                )
            };
            if hr >= 0 && !out.is_null() {
                // SAFETY: `LoadComputePipeline` succeeded.
                if let Some(pso) = unsafe { ComPtr::from_raw(out as *mut ID3D12PipelineState) } {
                    if capture_enabled() {
                        capture_log(
                            "info",
                            &format!(
                                "emu: pipeline_lib hit stage={} layout={layout_hash:016x}",
                                stage as u32
                            ),
                        );
                    }
                    return Ok(pso);
                }
            }
            if !out.is_null() {
                // SAFETY: `LoadComputePipeline` may return an owning COM ref even on failure.
                unsafe {
                    drop(ComPtr::from_raw(out as *mut ID3D12PipelineState));
                }
            }
            let eff_hr = if hr < 0 { hr } else { E_FAIL };
            // SAFETY: `dev` is live.
            unsafe {
                log_driver_pso_failure(
                    pso_stage_name(stage),
                    "pipeline_lib",
                    eff_hr,
                    dev,
                    Some(layout_hash),
                );
            }
            // SAFETY: `dev` is live.
            if unsafe { is_device_removed_hr(dev, eff_hr) } {
                return Err(eff_hr);
            }
        }
    }

    // 2. Try pso_cache.bin v2
    // SAFETY: `dev` is a live `ID3D12Device*`.
    if let Some(blob) = unsafe { lookup_cached_pso(dev, layout_hash, bundle_crc32, stage, aux_hash) } {
        cd.cached_pso = D3D12CachedPipelineState {
            p_cached_blob: blob.as_ptr() as *const c_void,
            cached_blob_size_in_bytes: blob.len(),
        };
        let mut out: *mut c_void = ptr::null_mut();
        // SAFETY: `blob` stays alive for the call.
        let hr = unsafe { create_cs(dev, &cd, &IID_ID3D12_PIPELINE_STATE, &mut out) };
        if hr >= 0 && !out.is_null() {
            // SAFETY: `create_cs` succeeded.
            if let Some(pso) = unsafe { ComPtr::from_raw(out as *mut ID3D12PipelineState) } {
                if capture_enabled() {
                    capture_log(
                        "info",
                        &format!(
                            "emu: pso_cache hit stage={} layout={layout_hash:016x}",
                            stage as u32
                        ),
                    );
                }
                return Ok(pso);
            }
        }
        if !out.is_null() {
            // SAFETY: `create_cs` may return an owning COM ref even on failure.
            unsafe {
                drop(ComPtr::from_raw(out as *mut ID3D12PipelineState));
            }
        }
        let eff_hr = if hr < 0 { hr } else { E_FAIL };
        // SAFETY: `dev` is live.
        let (rr_field, removed) = unsafe { removed_reason_field(dev) };
        let reason_suffix = if removed {
            ""
        } else {
            "; reintento sin CachedPSO"
        };
        if capture_enabled() {
            capture_log(
                "warn",
                &format!(
                    "emu: pso_cache rechazado stage={} hr=0x{:08x} ({}){}{}",
                    pso_stage_name(stage),
                    eff_hr as u32,
                    hr_symbolic_name(eff_hr),
                    rr_field,
                    reason_suffix
                ),
            );
        }
        // SAFETY: `dev` is live.
        if unsafe { is_device_removed_hr(dev, eff_hr) } {
            return Err(eff_hr);
        }
        cd.cached_pso = D3D12CachedPipelineState {
            p_cached_blob: ptr::null(),
            cached_blob_size_in_bytes: 0,
        };
    }

    // 3. Cold compile
    let mut out: *mut c_void = ptr::null_mut();
    // SAFETY: `dev` and `cd` are valid for the call.
    let hr = unsafe { create_cs(dev, &cd, &IID_ID3D12_PIPELINE_STATE, &mut out) };
    if hr >= 0 && !out.is_null() {
        // SAFETY: `create_cs` succeeded.
        if let Some(pso) = unsafe { ComPtr::from_raw(out as *mut ID3D12PipelineState) } {
            return Ok(pso);
        }
    }
    if !out.is_null() {
        // SAFETY: `create_cs` may return an owning COM ref even on failure.
        unsafe {
            drop(ComPtr::from_raw(out as *mut ID3D12PipelineState));
        }
    }
    let eff_hr = if hr < 0 { hr } else { E_FAIL };
    // SAFETY: `dev` is live.
    unsafe {
        log_driver_pso_failure(
            pso_stage_name(stage),
            "live",
            eff_hr,
            dev,
            Some(layout_hash),
        );
    }
    if is_cacheable_pso_failure_hr(eff_hr) {
        mark_pso_variant_failed(dev as usize, layout_hash, stage, aux_hash);
    }
    Err(eff_hr)
}

/// Emits the extended `driver_pso_failure_detail` line describing the exact
/// pipeline-state stream subobjects and root-signature flags used on a failed
/// `CreatePipelineState`/`LoadPipeline` attempt. Early-returns before
/// `inspect_stream_bytes` when capture is disabled, and dedupes to one line per
/// failed `(layout_hash, stage, aux_hash)`.
#[allow(clippy::too_many_arguments)]
fn log_pso_failure_detail(
    stage: PsoStage,
    layout_hash: u64,
    stream: &AlignedStreamBuf,
    ps_len: usize,
    orig_rs_flags: u32,
    gfx_rs_flags: u32,
    dev: *mut ID3D12Device,
    aux_hash: u64,
) {
    if !capture_enabled() {
        return;
    }
    if !should_log_pso_failure_detail(dev as usize, layout_hash, stage, aux_hash) {
        return;
    }
    let diag = inspect_stream_bytes(stream.as_bytes());
    let subobjs = if diag.ok {
        diag.description
    } else {
        "invalid".to_string()
    };
    let flags = match diag.flags {
        Some(f) => format!("0x{f:x}"),
        None => "none".to_string(),
    };
    capture_log(
        "warn",
        &format!(
            "emu: driver_pso_failure_detail stage={} layout={layout_hash:016x} subobjs=[{}] rs_flags=0x{:x} orig_rs_flags=0x{:x} flags={} ps_len={} input_layout_elems={:?}",
            pso_stage_name(stage),
            subobjs,
            gfx_rs_flags,
            orig_rs_flags,
            flags,
            ps_len,
            diag.input_layout_elements,
        ),
    );
}

#[allow(clippy::too_many_arguments)]
// SAFETY: Caller guarantees `dev2` is a live `ID3D12Device2*`, stream/bytecode buffers are valid, and `ops` are unhooked originals.
unsafe fn create_gfx_pso(
    dev2: *mut ID3D12Device2,
    base_stream: &AlignedStreamBuf,
    ps_bytes: &[u8],
    vs_bytes: &[u8],
    ops: &EmuDeviceOps,
    layout_hash: u64,
    bundle_crc32: u32,
    stage: PsoStage,
    aux_hash: u64,
    use_cache: bool,
    is_line: bool,
    orig_rs_flags: u32,
    gfx_rs_flags: u32,
) -> Result<ComPtr<ID3D12PipelineState>, HRESULT> {
    let create_gfx = ops.create_gfx_pso.ok_or(E_INVALIDARG)?;
    if dev2.is_null() || vs_bytes.is_empty() {
        return Err(E_INVALIDARG);
    }
    if is_pso_variant_failed(dev2 as usize, layout_hash, stage, aux_hash) {
        return Err(E_INVALIDARG);
    }
    let mut buf = base_stream.clone();
    if !ps_bytes.is_empty() {
        buf.append_subobj(
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PS,
            D3D12ShaderBytecode {
                p_shader_bytecode: ps_bytes.as_ptr() as *const c_void,
                bytecode_length: ps_bytes.len(),
            },
        );
    }
    buf.append_subobj(
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_VS,
        D3D12ShaderBytecode {
            p_shader_bytecode: vs_bytes.as_ptr() as *const c_void,
            bytecode_length: vs_bytes.len(),
        },
    );
    buf.append_subobj(
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PRIMITIVE_TOPOLOGY,
        if is_line {
            D3D12_PRIMITIVE_TOPOLOGY_TYPE_LINE
        } else {
            D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE
        },
    );

    let dev = dev2 as *mut ID3D12Device;
    if use_cache && bundle_crc32 != 0 {
        // 1. Try ID3D12PipelineLibrary1
        // SAFETY: `dev` is a live `ID3D12Device*`.
        let lib_ptr = unsafe { get_pipeline_library_ptr(dev) };
        if !lib_ptr.is_null() {
            // SAFETY: `get_pipeline_library_ptr` AddRef'd `lib_ptr`.
            let lib = unsafe { ComPtr::from_raw(lib_ptr) }.unwrap();
            let key = utf16_nul(&make_pipeline_key(
                layout_hash,
                stage as u32,
                bundle_crc32,
                aux_hash,
            ));
            let ld = buf.as_mut_stream_desc();
            let mut out: *mut c_void = ptr::null_mut();
            // SAFETY: `lib`, `key`, and `ld` are valid.
            let hr = unsafe {
                ((*(*lib.as_ptr()).vtbl).load_pipeline)(
                    lib.as_ptr(),
                    key.as_ptr(),
                    &ld,
                    &IID_ID3D12_PIPELINE_STATE,
                    &mut out,
                )
            };
            if hr >= 0 && !out.is_null() {
                // SAFETY: `LoadPipeline` succeeded.
                if let Some(pso) = unsafe { ComPtr::from_raw(out as *mut ID3D12PipelineState) } {
                    if capture_enabled() {
                        capture_log(
                            "info",
                            &format!(
                                "emu: pipeline_lib hit stage={} layout={layout_hash:016x}",
                                stage as u32
                            ),
                        );
                    }
                    return Ok(pso);
                }
            }
            if !out.is_null() {
                // SAFETY: `LoadPipeline` may return an owning COM ref even on failure.
                unsafe {
                    drop(ComPtr::from_raw(out as *mut ID3D12PipelineState));
                }
            }
            let eff_hr = if hr < 0 { hr } else { E_FAIL };
            // SAFETY: `dev` is live.
            unsafe {
                log_driver_pso_failure(
                    pso_stage_name(stage),
                    "pipeline_lib",
                    eff_hr,
                    dev,
                    Some(layout_hash),
                );
            }
            log_pso_failure_detail(
                stage,
                layout_hash,
                &buf,
                ps_bytes.len(),
                orig_rs_flags,
                gfx_rs_flags,
                dev,
                aux_hash,
            );
            // SAFETY: `dev` is live.
            if unsafe { is_device_removed_hr(dev, eff_hr) } {
                return Err(eff_hr);
            }
        }

        // 2. Try pso_cache.bin v2
        // SAFETY: `dev` is a live `ID3D12Device*`.
        if let Some(blob) =
            unsafe { lookup_cached_pso(dev, layout_hash, bundle_crc32, stage, aux_hash) }
        {
            let mut cached_buf = buf.clone();
            cached_buf.append_subobj(
                D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_CACHED_PSO,
                D3D12CachedPipelineState {
                    p_cached_blob: blob.as_ptr() as *const c_void,
                    cached_blob_size_in_bytes: blob.len(),
                },
            );
            let cd = cached_buf.as_mut_stream_desc();
            let mut out: *mut c_void = ptr::null_mut();
            // SAFETY: `cached_buf` and `blob` live during the call.
            let hr = unsafe { create_gfx(dev2, &cd, &IID_ID3D12_PIPELINE_STATE, &mut out) };
            if hr >= 0 && !out.is_null() {
                // SAFETY: `create_gfx` succeeded.
                if let Some(pso) = unsafe { ComPtr::from_raw(out as *mut ID3D12PipelineState) } {
                    if capture_enabled() {
                        capture_log(
                            "info",
                            &format!(
                                "emu: pso_cache hit stage={} layout={layout_hash:016x}",
                                stage as u32
                            ),
                        );
                    }
                    return Ok(pso);
                }
            }
            if !out.is_null() {
                // SAFETY: `create_gfx` may return an owning COM ref even on failure.
                unsafe {
                    drop(ComPtr::from_raw(out as *mut ID3D12PipelineState));
                }
            }
            let eff_hr = if hr < 0 { hr } else { E_FAIL };
            // SAFETY: `dev` is live.
            let (rr_field, removed) = unsafe { removed_reason_field(dev) };
            let reason_suffix = if removed {
                ""
            } else {
                "; reintento sin CachedPSO"
            };
            if capture_enabled() {
                capture_log(
                    "warn",
                    &format!(
                        "emu: pso_cache rechazado stage={} hr=0x{:08x} ({}){}{}",
                        pso_stage_name(stage),
                        eff_hr as u32,
                        hr_symbolic_name(eff_hr),
                        rr_field,
                        reason_suffix
                    ),
                );
            }
            log_pso_failure_detail(
                stage,
                layout_hash,
                &cached_buf,
                ps_bytes.len(),
                orig_rs_flags,
                gfx_rs_flags,
                dev,
                aux_hash,
            );
            // SAFETY: `dev` is live.
            if unsafe { is_device_removed_hr(dev, eff_hr) } {
                return Err(eff_hr);
            }
        }
    }

    // 3. Cold compile
    let desc = buf.as_mut_stream_desc();
    let mut out: *mut c_void = ptr::null_mut();
    // SAFETY: `dev2` and `desc` live during the call.
    let hr = unsafe { create_gfx(dev2, &desc, &IID_ID3D12_PIPELINE_STATE, &mut out) };
    if hr >= 0 && !out.is_null() {
        // SAFETY: `create_gfx` succeeded.
        if let Some(pso) = unsafe { ComPtr::from_raw(out as *mut ID3D12PipelineState) } {
            return Ok(pso);
        }
    }
    if !out.is_null() {
        // SAFETY: `create_gfx` may return an owning COM ref even on failure.
        unsafe {
            drop(ComPtr::from_raw(out as *mut ID3D12PipelineState));
        }
    }
    let eff_hr = if hr < 0 { hr } else { E_FAIL };
    // SAFETY: `dev` is live.
    unsafe {
        log_driver_pso_failure(
            pso_stage_name(stage),
            "live",
            eff_hr,
            dev,
            Some(layout_hash),
        );
    }
    log_pso_failure_detail(
        stage,
        layout_hash,
        &buf,
        ps_bytes.len(),
        orig_rs_flags,
        gfx_rs_flags,
        dev,
        aux_hash,
    );
    if is_cacheable_pso_failure_hr(eff_hr) {
        mark_pso_variant_failed(dev2 as usize, layout_hash, stage, aux_hash);
    }
    Err(eff_hr)
}

// SAFETY: `e` owns retained live COM refs for deferred fallback and `ops` holds unhooked originals.
unsafe fn ensure_fallback_variant(e: &mut EmuPso, ops: &EmuDeviceOps) -> bool {
    if e.fallback.available {
        return true;
    }
    let Some(df) = e.deferred_fallback.as_mut() else {
        return false;
    };
    if df.attempted {
        return e.fallback.available;
    }
    df.attempted = true;
    if df.lazy_load_from_disk {
        let exp = FallbackBundleExpectation {
            layout_hash: df.layout_hash,
            packed_attr: df.packed_attr,
            bundle_crc: df.bundle_crc,
            max_verts: df.max_verts,
            max_prims: df.max_prims,
            vertex_bytes: df.vertex_bytes,
            max_groups: df.max_groups,
            idx_region: df.idx_region,
        };
        let Some((cs, vs)) =
            load_fallback_bundle_for_parity(&get_paths().cache_root, &exp)
        else {
            // Fail-closed: never mix stale meta_index tuple with artifacts from
            // a different parity/layout.
            e.deferred_fallback = None;
            return false;
        };
        df.cs_bytes = cs;
        df.vs_bytes = vs;
    }
    if df.cs_bytes.is_empty() || df.vs_bytes.is_empty() {
        e.deferred_fallback = None;
        return false;
    }
    // SAFETY: Deferred fallback retains live device/root-signature COM refs; bytecode slices are valid.
    let Ok(cs) = (unsafe {
        create_cs_pso(
            df.dev as *mut ID3D12Device,
            df.compute_rs,
            &df.cs_bytes,
            ops,
            df.layout_hash,
            df.bundle_crc,
            PsoStage::CsFallback,
            0,
        )
    }) else {
        e.deferred_fallback = None;
        return false;
    };
    // SAFETY: Deferred fallback retains a live `ID3D12Device2` ref; stream and bytecode buffers are valid.
    let Ok(gfx) = (unsafe {
        create_gfx_pso(
            df.dev,
            &df.base_stream,
            &df.ps_bytes,
            &df.vs_bytes,
            ops,
            df.layout_hash,
            df.bundle_crc,
            PsoStage::GfxFallback,
            df.gfx_aux_hash,
            df.pod_safe,
            df.is_line,
            df.orig_rs_flags,
            df.gfx_rs_flags,
        )
    }) else {
        e.deferred_fallback = None;
        return false;
    };
    e.fallback = VariantInfo {
        available: true,
        cs: Some(cs),
        gfx: Some(gfx),
        max_prims: df.max_prims,
        max_verts: df.max_verts,
        vertex_bytes: df.vertex_bytes,
        max_groups: df.max_groups,
        idx_region: df.idx_region,
        compacted: false,
        index_r16: false,
    };
    e.deferred_fallback = None;
    true
}

// ---------------------------------------------------------------------------
// Public entry point: HandleCreateMeshPipelineState
// ---------------------------------------------------------------------------
fn profile_pso_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var("MESH_HYBRID_PROFILE_PSO")
            .ok()
            .is_some_and(|v| !v.is_empty() && v != "0")
    })
}

static PROFILE_PSO_IDX: AtomicUsize = AtomicUsize::new(0);

#[inline]
fn elapsed_us(t0: Option<Instant>, t1: Option<Instant>) -> u128 {
    match (t0, t1) {
        (Some(a), Some(b)) => b.saturating_duration_since(a).as_micros(),
        _ => 0,
    }
}

#[derive(Default)]
struct PsoProfile {
    enabled: bool,
    idx: usize,
    path: &'static str,
    t_start: Option<Instant>,
    hash_us: u128,
    stream_us: u128,
    dxil_meta_us: u128,
    rs_us: u128,
    standin_us: u128,
    bundle_io_us: u128,
    pipe_lib_us: u128,
    cold_compile_us: u128,
    deferred_us: u128,
}

impl PsoProfile {
    #[inline]
    fn new() -> Self {
        let enabled = profile_pso_enabled();
        if !enabled {
            return Self::default();
        }
        Self {
            enabled: true,
            idx: PROFILE_PSO_IDX.fetch_add(1, Ordering::Relaxed),
            path: "full",
            t_start: Some(Instant::now()),
            ..Self::default()
        }
    }

    #[inline]
    fn mark(&self) -> Option<Instant> {
        if self.enabled {
            Some(Instant::now())
        } else {
            None
        }
    }

    fn emit(&self) {
        if !self.enabled {
            return;
        }
        let total_us = self
            .t_start
            .map(|t| t.elapsed().as_micros())
            .unwrap_or(0);
        let msg = format!(
            "[mh_profile_pso] idx={} path={} total_us={} hash_us={} stream_us={} dxil_meta_us={} rs_us={} standin_us={} bundle_io_us={} pipe_lib_us={} cold_compile_us={} deferred_us={}",
            self.idx,
            self.path,
            total_us,
            self.hash_us,
            self.stream_us,
            self.dxil_meta_us,
            self.rs_us,
            self.standin_us,
            self.bundle_io_us,
            self.pipe_lib_us,
            self.cold_compile_us,
            self.deferred_us,
        );
        eprintln!("{msg}");
        if capture_enabled() {
            capture_log("info", &msg);
        }
    }
}

/// Handles `CreatePipelineState` / `PipelineLibrary1::LoadPipeline` when the
/// stream contains an `MS` subobject.
///
/// # Safety
/// `dev2`, `desc`, `riid`, and `out` must be valid per the D3D12 `CreatePipelineState` contract.
// SAFETY: Caller upholds the D3D12 `CreatePipelineState` pointer contract stated above.
pub unsafe fn handle_create_mesh_pipeline_state(
    dev2: *mut ID3D12Device2,
    sv: &StreamView,
    riid: *const GUID,
    out: *mut *mut c_void,
    ops: &EmuDeviceOps,
) -> HRESULT {
    let (Some(create_gfx), Some(_create_cs)) = (ops.create_gfx_pso, ops.create_compute_pso) else {
        return E_FAIL;
    };
    if dev2.is_null() || out.is_null() || riid.is_null() {
        return E_INVALIDARG;
    }

    let mut prof = PsoProfile::new();
    let t_step = prof.mark();

    // SAFETY: Caller keeps stream alive for the duration of this call.
    let ms = unsafe { sv.shader(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_MS) };
    // SAFETY: Caller keeps stream alive for the duration of this call.
    let ps = unsafe { sv.shader(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PS) };
    // SAFETY: Caller keeps stream alive for the duration of this call.
    let as_bc = unsafe { sv.shader(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_AS) };
    let Some(ms) = ms else {
        return E_INVALIDARG;
    };
    if !valid_bytecode_length(ms.bytecode_length as u64) {
        return E_INVALIDARG;
    }
    if let Some(p) = ps {
        if !valid_bytecode_length(p.bytecode_length as u64) {
            return E_INVALIDARG;
        }
    }
    if let Some(a) = as_bc {
        if !valid_bytecode_length(a.bytecode_length as u64) {
            return E_INVALIDARG;
        }
    }

    // SAFETY: Bytecode slices validated non-null and bounded above.
    let ms_bytes = unsafe {
        core::slice::from_raw_parts(ms.p_shader_bytecode as *const u8, ms.bytecode_length)
    };
    let ps_bytes = match ps {
        // SAFETY: PS bytecode pointer/length validated non-null and bounded above.
        Some(p) => unsafe {
            core::slice::from_raw_parts(p.p_shader_bytecode as *const u8, p.bytecode_length)
        },
        None => &[],
    };
    let as_bytes = match as_bc {
        // SAFETY: AS bytecode pointer/length validated non-null and bounded above.
        Some(a) => unsafe {
            core::slice::from_raw_parts(a.p_shader_bytecode as *const u8, a.bytecode_length)
        },
        None => &[],
    };
    let has_as = !as_bytes.is_empty();
    prof.stream_us += elapsed_us(t_step, prof.mark());

    // Resolve root signature & build emu_base_stream / pod_stream once (shared by zero_parse & full paths).
    let t_rs0 = prof.mark();
    // SAFETY: Caller keeps stream alive.
    let game_rs_ptr = unsafe { sv.root_signature() };
    let rs_info_cell = get_rs_info(game_rs_ptr as usize);
    let dev = dev2 as *mut ID3D12Device;
    // Barycentrics support is queried once per device. On devices without it
    // (e.g. Pascal GTX 1060) a PS declaring an unused SV_Barycentrics input is
    // sanitized before any GFX PSO creation attempt.
    let ps_sanitized_early = sanitize_ps_for_device(dev, ps_bytes);
    let rs_ready = match rs_info_cell {
        // SAFETY: `dev` is live and `ops` are unhooked originals.
        Some(c) => unsafe { ensure_rs_variants(dev, c, ops) },
        None => false,
    };
    let (
        root_sig_hash64,
        gfx_rs,
        compute_rs,
        emu_uav,
        emu_srv,
        emu_args_gfx,
        emu_args_compute,
        emu_off_gfx,
        emu_off_compute,
        off_is_cbv,
        gfx_param_map,
        compute_param_map,
        gfx_cbv_shrink,
        rs_params,
        rs_param_sig_info,
        orig_rs_flags,
        gfx_rs_flags,
    ) = if let Some(c) = rs_info_cell {
        if let Ok(info) = c.lock() {
            (
                info.original_hash64,
                if rs_ready {
                    info.gfx_variant_rs
                        .as_ref()
                        .map(|p| p.as_ptr())
                        .unwrap_or(ptr::null_mut())
                } else {
                    ptr::null_mut()
                },
                if rs_ready {
                    info.compute_rs
                        .as_ref()
                        .map(|p| p.as_ptr())
                        .unwrap_or(ptr::null_mut())
                } else {
                    ptr::null_mut()
                },
                info.emu_uav,
                info.emu_srv,
                info.emu_args_gfx,
                info.emu_args_compute,
                info.emu_off_gfx,
                info.emu_off_compute,
                info.off_is_cbv,
                Arc::clone(&info.gfx_param_map),
                Arc::clone(&info.compute_param_map),
                Arc::clone(&info.gfx_cbv_shrink),
                Arc::clone(&info.params),
                Arc::clone(&info.param_sig_info),
                info.orig_flags,
                info.gfx_flags,
            )
        } else {
            (
                0,
                ptr::null_mut(),
                ptr::null_mut(),
                -1,
                -1,
                -1,
                -1,
                -1,
                -1,
                false,
                Arc::from(&[][..]),
                Arc::from(&[][..]),
                Arc::from(&[][..]),
                Arc::from(&[][..]),
                Arc::from(&[][..]),
                0,
                0,
            )
        }
    } else {
        (
            0,
            ptr::null_mut(),
            ptr::null_mut(),
            -1,
            -1,
            -1,
            -1,
            -1,
            -1,
            false,
            Arc::from(&[][..]),
            Arc::from(&[][..]),
            Arc::from(&[][..]),
            Arc::from(&[][..]),
            Arc::from(&[][..]),
            0,
            0,
        )
    };
    prof.rs_us += elapsed_us(t_rs0, prof.mark());

    let t_st_build = prof.mark();
    let mut emu_base_stream = AlignedStreamBuf::new();
    let mut pod_stream = AlignedStreamBuf::new();
    let mut pod_safe = true;
    for it in &sv.items {
        // SAFETY: `it.ptr` spans `it.size` readable bytes inside the live caller stream.
        let raw = unsafe { core::slice::from_raw_parts(it.ptr, it.size) };
        match it.typ {
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_MS
            | D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_AS
            | D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PS
            | D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_VS
            | D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_CACHED_PSO
            | D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PRIMITIVE_TOPOLOGY
            | D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_ROOT_SIGNATURE => {}
            // The converted graphics PSO gets a canonical empty INPUT_LAYOUT
            // (added below before ROOT_SIGNATURE). Never carry a non-empty
            // mesh-stream input layout into a vertex+pixel PSO.
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_INPUT_LAYOUT => {}
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_FLAGS => {
                // Sanitize unknown FLAGS bits for the converted PSO while
                // keeping `pod_stream` raw/hash-consistent with the cache ABI.
                let f = if raw.len() >= 8 {
                    let mut b = [0u8; 4];
                    b.copy_from_slice(&raw[4..8]);
                    u32::from_le_bytes(b)
                } else {
                    0
                };
                emu_base_stream.append_subobj(
                    D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_FLAGS,
                    sanitize_gfx_pipeline_flags(f),
                );
                if is_safe_pod_gfx_subobject(it.typ) {
                    pod_stream.append_raw(raw);
                } else {
                    pod_safe = false;
                }
            }
            _ => {
                emu_base_stream.append_raw(raw);
                if is_safe_pod_gfx_subobject(it.typ) {
                    pod_stream.append_raw(raw);
                } else {
                    pod_safe = false;
                }
            }
        }
    }
    if pod_stream.is_empty() || !pod_stream.len_bytes().is_multiple_of(8) {
        pod_safe = false;
    }
    // Converted graphics PSO: empty input layout is required because the root
    // signature variant allows IA input layout while the emulated vertices are
    // produced by VS/CS without an IA input layout. This does NOT change
    // `pod_stream`/`gfx_aux_hash` (cache keyed by aux hash) nor ABI.
    emu_base_stream.append_empty_input_layout();
    if !gfx_rs.is_null() {
        emu_base_stream.append_subobj(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_ROOT_SIGNATURE, gfx_rs);
    }
    prof.stream_us += elapsed_us(t_st_build, prof.mark());

    // -----------------------------------------------------------------------
    // Zero-Parse O(1) fast path via `meta_index.bin` (`MHMI` v1)
    // -----------------------------------------------------------------------
    // SAFETY: `riid` validated non-null at entry.
    let riid_supported = is_supported_pso_riid(unsafe { &*riid });
    if pod_safe && rs_ready && root_sig_hash64 != 0 && !gfx_rs.is_null() && !compute_rs.is_null() && riid_supported {
        let native16 = get_device_native16(dev);
        let ps_gfx: &[u8] = ps_sanitized_early.as_deref().unwrap_or(ps_bytes);
        let sanitized_mix: u64 = if ps_sanitized_early.is_some() {
            SANITIZED_PS_AUX_MIX
        } else {
            0
        };
        let t_zp_hash = prof.mark();
        let ms_fast = fast_hash64(ms_bytes);
        let ps_fast = if ps_bytes.is_empty() { 0 } else { fast_hash64(ps_bytes) };
        let as_fast = if as_bytes.is_empty() { 0 } else { fast_hash64(as_bytes) };
        let gfx_fast = fast_hash64(pod_stream.as_bytes());
        let stream_hash = compute_stream_fast_hash(as_fast, ms_fast, ps_fast, root_sig_hash64, gfx_fast, 0);
        let q = MetaIndexQuery {
            stream_hash64: stream_hash,
            ms_fast_hash: ms_fast,
            ps_fast_hash: ps_fast,
            as_fast_hash: as_fast,
            gfx_state_fast_hash: gfx_fast,
            root_sig_hash64,
            ms_len: ms_bytes.len() as u32,
            ps_len: ps_bytes.len() as u32,
            as_len: as_bytes.len() as u32,
            gfx_state_len: pod_stream.len_bytes() as u32,
        };
        prof.hash_us += elapsed_us(t_zp_hash, prof.mark());

        let meta_arc: Option<Arc<MetaIndexTable>> = get_pso_cache_state(dev as usize)
            .and_then(|cell| cell.lock().ok().and_then(|st| st.meta_index.clone()));

        if let Some(meta_tbl) = meta_arc {
            let want_packed = packed_attr_enabled();
            if let Some(entry) = meta_tbl.lookup(&q).filter(|e| {
                !e.has_flag(mi_flags::FALLBACK_AVAILABLE)
                    || bundle_parity_compatible(
                        want_packed,
                        e.has_flag(mi_flags::FALLBACK_PACKED_ATTR),
                    )
            }) {
                let gfx_aux_hash_z = entry.gfx_aux_hash ^ sanitized_mix;
                let ps_blocked = !native16 && entry.has_flag(mi_flags::PS_NEEDS_NATIVE16);
                let fast_ok = !has_as
                    && !ps_blocked
                    && entry.has_flag(mi_flags::FAST_AVAILABLE)
                    && entry.has_flag(mi_flags::HAS_REGISTRY_ENTRY)
                    && entry.has_flag(mi_flags::USE_FAST_PATH)
                    && entry.bundle_crc32 != 0;
                if fast_ok {
                    if let (Some(fast_cs), Some(fast_vs)) = (
                        meta_tbl.blob(entry.fast_cs_blob_idx),
                        meta_tbl.blob(entry.fast_vs_blob_idx),
                    ) {
                        let t_pl = prof.mark();
                        let cs_key = (compute_rs as usize, entry.fast_cs_crc32, fast_cs.len() as u32);
                        let mut cs_pso: Option<ComPtr<ID3D12PipelineState>> = None;
                        let mut gfx_pso: Option<ComPtr<ID3D12PipelineState>> = None;
                        let mut tier0_pso: Option<ComPtr<ID3D12PipelineState>> = None;
                        let mut cs_from_ram_dedup = false;
                        let mut zero_parse_abort_hr: HRESULT = 0;
                        let tier0_blob: Option<&[u8]> = if !has_as
                            && entry.has_flag(mi_flags::TIER0_AVAILABLE)
                            && entry.tier0_vs_crc32 != 0
                            && entry.tier0_vs_blob_idx != NO_BLOB
                        {
                            meta_tbl.blob(entry.tier0_vs_blob_idx).filter(|b| !b.is_empty())
                        } else {
                            None
                        };

                        if let Some(pst_cell) = get_pso_cache_state(dev as usize) {
                            let (cached_cs, lib_ptr) = if let Ok(pst) = pst_cell.lock() {
                                let c = pst.cs_pso_cache.get(&cs_key).and_then(|p| {
                                    // SAFETY: AddRef while holding `pst` mutex.
                                    unsafe {
                                        ((*(*p.as_ptr()).vtbl).base.base.base.base.add_ref)(
                                            p.as_ptr() as *mut _,
                                        );
                                        ComPtr::from_raw(p.as_ptr())
                                    }
                                });
                                let l = pst.pipe_lib.as_ref().map(|p| {
                                    // SAFETY: AddRef while holding `pst` mutex.
                                    unsafe {
                                        ((*(*p.as_ptr()).vtbl).base.base.base.base.add_ref)(
                                            p.as_ptr() as *mut _,
                                        );
                                    }
                                    p.as_ptr()
                                }).unwrap_or(ptr::null_mut());
                                (c, l)
                            } else {
                                (None, ptr::null_mut())
                            };

                            if !lib_ptr.is_null() {
                                // SAFETY: `lib_ptr` was AddRef'd above.
                                let lib = unsafe { ComPtr::from_raw(lib_ptr) }.unwrap();
                                let mut key_buf = [0u16; 64];

                                // 1. CsFast (RAM dedup -> PipelineLibrary1::LoadComputePipeline)
                                if let Some(c) = cached_cs {
                                    cs_pso = Some(c);
                                    cs_from_ram_dedup = true;
                                } else if !is_pso_variant_failed(
                                    dev as usize,
                                    entry.layout_hash,
                                    PsoStage::CsFast,
                                    0,
                                ) {
                                    let cd = D3D12ComputePipelineStateDesc {
                                        p_root_signature: compute_rs as *mut c_void,
                                        cs: D3D12ShaderBytecode {
                                            p_shader_bytecode: fast_cs.as_ptr() as *const c_void,
                                            bytecode_length: fast_cs.len(),
                                        },
                                        node_mask: 0,
                                        cached_pso: D3D12CachedPipelineState {
                                            p_cached_blob: ptr::null(),
                                            cached_blob_size_in_bytes: 0,
                                        },
                                        flags: 0,
                                    };
                                    let kptr = format_pipeline_key_w(
                                        entry.layout_hash,
                                        PsoStage::CsFast as u32,
                                        entry.bundle_crc32,
                                        0,
                                        &mut key_buf,
                                    );
                                    let mut raw_cs: *mut c_void = ptr::null_mut();
                                    // SAFETY: `lib`, `kptr`, and `cd` are valid.
                                    let hr = unsafe {
                                        ((*(*lib.as_ptr()).vtbl).base.load_compute_pipeline)(
                                            lib.as_ptr() as *mut _,
                                            kptr,
                                            &cd as *const _ as *const c_void,
                                            &IID_ID3D12_PIPELINE_STATE,
                                            &mut raw_cs,
                                        )
                                    };
                                    if hr >= 0 && !raw_cs.is_null() {
                                        // SAFETY: `LoadComputePipeline` succeeded.
                                        if let Some(p) = unsafe {
                                            ComPtr::from_raw(raw_cs as *mut ID3D12PipelineState)
                                        } {
                                            if let Ok(mut pst) = pst_cell.lock() {
                                                if pst.cs_pso_cache.len() < 1024 {
                                                    // SAFETY: AddRef copy for RAM cache.
                                                    unsafe {
                                                        ((*(*p.as_ptr()).vtbl)
                                                            .base
                                                            .base
                                                            .base
                                                            .base
                                                            .add_ref)(p.as_ptr() as *mut _);
                                                        if let Some(p2) =
                                                            ComPtr::from_raw(p.as_ptr())
                                                        {
                                                            pst.cs_pso_cache
                                                                .entry(cs_key)
                                                                .or_insert(p2);
                                                        }
                                                    }
                                                }
                                            }
                                            cs_pso = Some(p);
                                        }
                                    } else {
                                        if !raw_cs.is_null() {
                                            // SAFETY: `LoadComputePipeline` may return an owning
                                            // COM ref even on failure.
                                            unsafe {
                                                drop(ComPtr::from_raw(
                                                    raw_cs as *mut ID3D12PipelineState,
                                                ));
                                            }
                                        }
                                        let eff_hr = if hr < 0 { hr } else { E_FAIL };
                                        // SAFETY: `dev` is live.
                                        unsafe {
                                            log_driver_pso_failure(
                                                "cs_fast",
                                                "pipeline_lib",
                                                eff_hr,
                                                dev,
                                                Some(entry.layout_hash),
                                            );
                                        }
                                        // SAFETY: `dev` is live.
                                        if unsafe { is_device_removed_hr(dev, eff_hr) } {
                                            write_failure_json(
                                                &format!("unknown_{:016x}", entry.ms_hash64),
                                                "pipeline_lib",
                                                eff_hr,
                                                "device_removed",
                                                &format!("{:016x}", entry.layout_hash),
                                            );
                                            zero_parse_abort_hr = eff_hr;
                                        }
                                    }
                                }

                                // 2. GfxFast (direct LoadPipeline; keep emu_base_stream for DeferredFallback)
                                if zero_parse_abort_hr == 0
                                    && cs_pso.is_some()
                                    && !is_pso_variant_failed(
                                        dev as usize,
                                        entry.layout_hash,
                                        PsoStage::GfxFast,
                                        gfx_aux_hash_z,
                                    )
                                {
                                    let mut gfx_buf = emu_base_stream.clone();
                                    if !ps_gfx.is_empty() {
                                        gfx_buf.append_subobj(
                                            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PS,
                                            D3D12ShaderBytecode {
                                                p_shader_bytecode: ps_gfx.as_ptr() as *const c_void,
                                                bytecode_length: ps_gfx.len(),
                                            },
                                        );
                                    }
                                    gfx_buf.append_subobj(
                                        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_VS,
                                        D3D12ShaderBytecode {
                                            p_shader_bytecode: fast_vs.as_ptr() as *const c_void,
                                            bytecode_length: fast_vs.len(),
                                        },
                                    );
                                    gfx_buf.append_subobj(
                                        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PRIMITIVE_TOPOLOGY,
                                        D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
                                    );
                                    let kptr = format_pipeline_key_w(
                                        entry.layout_hash,
                                        PsoStage::GfxFast as u32,
                                        entry.bundle_crc32,
                                        gfx_aux_hash_z,
                                        &mut key_buf,
                                    );
                                    let ld = gfx_buf.as_mut_stream_desc();
                                    let mut raw_gfx: *mut c_void = ptr::null_mut();
                                    // SAFETY: `lib`, `kptr`, and `ld` are valid.
                                    let hr = unsafe {
                                        ((*(*lib.as_ptr()).vtbl).load_pipeline)(
                                            lib.as_ptr(),
                                            kptr,
                                            &ld,
                                            &IID_ID3D12_PIPELINE_STATE,
                                            &mut raw_gfx,
                                        )
                                    };
                                    if hr >= 0 && !raw_gfx.is_null() {
                                        // SAFETY: `LoadPipeline` succeeded.
                                        gfx_pso = unsafe {
                                            ComPtr::from_raw(raw_gfx as *mut ID3D12PipelineState)
                                        };
                                    } else {
                                        if !raw_gfx.is_null() {
                                            // SAFETY: `LoadPipeline` may return an owning COM
                                            // ref even on failure.
                                            unsafe {
                                                drop(ComPtr::from_raw(
                                                    raw_gfx as *mut ID3D12PipelineState,
                                                ));
                                            }
                                        }
                                        let eff_hr = if hr < 0 { hr } else { E_FAIL };
                                        // SAFETY: `dev` is live.
                                        unsafe {
                                            log_driver_pso_failure(
                                                "gfx_fast",
                                                "pipeline_lib",
                                                eff_hr,
                                                dev,
                                                Some(entry.layout_hash),
                                            );
                                        }
                                        log_pso_failure_detail(
                                            PsoStage::GfxFast,
                                            entry.layout_hash,
                                            &gfx_buf,
                                            ps_gfx.len(),
                                            orig_rs_flags,
                                            gfx_rs_flags,
                                            dev,
                                            gfx_aux_hash_z,
                                        );
                                        // SAFETY: `dev` is live.
                                        if unsafe { is_device_removed_hr(dev, eff_hr) } {
                                            write_failure_json(
                                                &format!("unknown_{:016x}", entry.ms_hash64),
                                                "pipeline_lib",
                                                eff_hr,
                                                "device_removed",
                                                &format!("{:016x}", entry.layout_hash),
                                            );
                                            zero_parse_abort_hr = eff_hr;
                                        }
                                    }
                                }

                                // 3. Tier-0 GfxTier0 (non-fatal; fast remains available on miss).
                                if zero_parse_abort_hr == 0
                                    && cs_pso.is_some()
                                    && !is_pso_variant_failed(
                                        dev as usize,
                                        entry.layout_hash,
                                        PsoStage::GfxTier0,
                                        gfx_aux_hash_z,
                                    )
                                {
                                    if let Some(t0_vs) = tier0_blob {
                                        if !has_as && !entry.has_flag(mi_flags::IS_LINE) {
                                        let mut t0_buf = emu_base_stream.clone();
                                        if !ps_gfx.is_empty() {
                                            t0_buf.append_subobj(
                                                D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PS,
                                                D3D12ShaderBytecode {
                                                    p_shader_bytecode: ps_gfx.as_ptr()
                                                        as *const c_void,
                                                    bytecode_length: ps_gfx.len(),
                                                },
                                            );
                                        }
                                        t0_buf.append_subobj(
                                            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_VS,
                                            D3D12ShaderBytecode {
                                                p_shader_bytecode: t0_vs.as_ptr() as *const c_void,
                                                bytecode_length: t0_vs.len(),
                                            },
                                        );
                                        t0_buf.append_subobj(
                                            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PRIMITIVE_TOPOLOGY,
                                            D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
                                        );
                                        let kptr = format_pipeline_key_w(
                                            entry.layout_hash,
                                            PsoStage::GfxTier0 as u32,
                                            entry.bundle_crc32,
                                            gfx_aux_hash_z,
                                            &mut key_buf,
                                        );
                                        let ld = t0_buf.as_mut_stream_desc();
                                        let mut raw_t0: *mut c_void = ptr::null_mut();
                                        // SAFETY: `lib`, `kptr`, and `ld` are valid.
                                        let hr = unsafe {
                                            ((*(*lib.as_ptr()).vtbl).load_pipeline)(
                                                lib.as_ptr(),
                                                kptr,
                                                &ld,
                                                &IID_ID3D12_PIPELINE_STATE,
                                                &mut raw_t0,
                                            )
                                        };
                                        if hr >= 0 && !raw_t0.is_null() {
                                            // SAFETY: `LoadPipeline` succeeded.
                                            tier0_pso = unsafe {
                                                ComPtr::from_raw(
                                                    raw_t0 as *mut ID3D12PipelineState,
                                                )
                                            };
                                        } else {
                                            if !raw_t0.is_null() {
                                                // SAFETY: `LoadPipeline` may return an owning
                                                // COM ref even on failure.
                                                unsafe {
                                                    drop(ComPtr::from_raw(
                                                        raw_t0 as *mut ID3D12PipelineState,
                                                    ));
                                                }
                                            }
                                            let eff_hr = if hr < 0 { hr } else { E_FAIL };
                                            // SAFETY: `dev` is live.
                                            unsafe {
                                                log_driver_pso_failure(
                                                    "gfx_tier0",
                                                    "pipeline_lib",
                                                    eff_hr,
                                                    dev,
                                                    Some(entry.layout_hash),
                                                );
                                            }
                                            // SAFETY: `dev` is live.
                                            if unsafe { is_device_removed_hr(dev, eff_hr) } {
                                                write_failure_json(
                                                    &format!(
                                                        "unknown_{:016x}",
                                                        entry.ms_hash64
                                                    ),
                                                    "pipeline_lib",
                                                    eff_hr,
                                                    "device_removed",
                                                    &format!("{:016x}", entry.layout_hash),
                                                );
                                                zero_parse_abort_hr = eff_hr;
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        }
                        prof.pipe_lib_us += elapsed_us(t_pl, prof.mark());
                        if zero_parse_abort_hr != 0 {
                            prof.emit();
                            return zero_parse_abort_hr;
                        }

                        if let (Some(cs), Some(gfx)) = (cs_pso, gfx_pso) {
                            let t_si = prof.mark();
                            let t_def = prof.mark();
                            let deferred_fallback = if entry.has_flag(mi_flags::FALLBACK_AVAILABLE) {
                                // SAFETY: Retain `dev2` and `compute_rs` for lazy fallback materialization.
                                unsafe {
                                    let d_unk = dev2 as *mut mh_d3d12_raw::vtables::IUnknown;
                                    ((*(*d_unk).vtbl).add_ref)(d_unk);
                                    ((*(*compute_rs).vtbl).base.base.base.add_ref)(
                                        compute_rs as *mut _,
                                    );
                                }
                                Some(DeferredFallback {
                                    attempted: false,
                                    lazy_load_from_disk: true,
                                    dev: dev2,
                                    compute_rs,
                                    base_stream: emu_base_stream,
                                    ps_bytes: ps_gfx.to_vec(),
                                    cs_bytes: Vec::new(),
                                    vs_bytes: Vec::new(),
                                    layout_hash: entry.layout_hash,
                                    bundle_crc: entry.bundle_crc32,
                                    packed_attr: entry.has_flag(mi_flags::FALLBACK_PACKED_ATTR),
                                    max_prims: entry.fb_max_prims,
                                    max_verts: entry.fb_max_verts,
                                    vertex_bytes: entry.fb_vertex_bytes,
                                    max_groups: entry.fb_max_groups,
                                    idx_region: entry.fb_idx_region,
                                    gfx_aux_hash: gfx_aux_hash_z,
                                    pod_safe: true,
                                    is_line: false,
                                    orig_rs_flags,
                                    gfx_rs_flags,
                                })
                            } else {
                                None
                            };

                            let emu = Box::leak(Box::new(Mutex::new(EmuPso {
                                layout_hash: entry.layout_hash,
                                mesh_group_id: entry.mesh_group_id,
                                ms_hash64: entry.ms_hash64,
                                root_sig_hash64,
                                has_entry: true,
                                entry_index_size: u32::from(entry.entry_index_size),
                                entry_uvi_size: u32::from(entry.entry_uvi_size),
                                rejected: false,
                                auto_fast: false,
                                has_as: false,
                                is_line: false,
                                game_rs: game_rs_ptr as usize,
                                gfx_rs,
                                compute_rs,
                                rs_params,
                                rs_param_sig_info,
                                emu_uav,
                                emu_srv,
                                emu_args_gfx,
                                emu_args_compute,
                                emu_off_gfx,
                                emu_off_compute,
                                off_is_cbv,
                                gfx_param_map,
                                compute_param_map,
                                gfx_cbv_shrink,
                                extra_stand_pso: None,
                                as_cs_pso: None,
                                fast: VariantInfo {
                                    available: true,
                                    cs: Some(cs),
                                    gfx: Some(gfx),
                                    max_prims: entry.fast_max_prims,
                                    max_verts: 0,
                                    vertex_bytes: 0,
                                    max_groups: entry.fast_max_groups,
                                    idx_region: entry.fast_idx_region,
                                    compacted: entry.has_flag(mi_flags::FAST_COMPACTED),
                                    index_r16: entry.has_flag(mi_flags::FAST_INDEX_R16),
                                },
                                fallback: VariantInfo::default(),
                                deferred_fallback,
                                tier0: match tier0_pso {
                                    Some(p) => Tier0Info {
                                        available: true,
                                        gfx: Some(p),
                                        max_prims: entry.fast_max_prims,
                                    },
                                    None => Tier0Info::default(),
                                },
                                ms_dxbc_for_topo: if topo_cache_enabled() {
                                    Some(ms_bytes.to_vec())
                                } else {
                                    None
                                },
                                topo_deps: None,
                            })));
                            // SAFETY: `dev`/`compute_rs`/`gfx_rs` are live COM objects and
                            // `ops` holds unhooked originals; `emu` is address-stable (leaked).
                            let handle = unsafe {
                                acquire_standin_handle(
                                    emu,
                                    dev,
                                    compute_rs,
                                    gfx_rs,
                                    riid_supported,
                                    false,
                                    Some(fast_cs),
                                    ops,
                                )
                            };
                            prof.standin_us += elapsed_us(t_si, prof.mark());
                            let Some(handle) = handle else {
                                let lh = entry.layout_hash;
                                write_failure_json(
                                    &format!("unknown_{:016x}", entry.ms_hash64),
                                    "stand_in",
                                    E_FAIL,
                                    "stand_in_failed",
                                    &format!("{lh:016x}"),
                                );
                                prof.emit();
                                return E_FAIL;
                            };
                            // SAFETY: `out` validated non-null at entry.
                            unsafe {
                                *out = handle;
                            }
                            let lh = entry.layout_hash;
                            if capture_enabled() {
                                capture_log(
                                    "info",
                                    &format!(
                                        "emu: pipeline_lib hit stage=0 layout={lh:016x}{}",
                                        if cs_from_ram_dedup { " ram_dedup=1" } else { "" }
                                    ),
                                );
                                capture_log(
                                    "info",
                                    &format!("emu: pipeline_lib hit stage=2 layout={lh:016x}"),
                                );
                                capture_log(
                                    "info",
                                    &format!("emu: meta_index hit layout={lh:016x}"),
                                );
                            }
                            capture_pso(
                                lh,
                                entry.ms_hash64,
                                entry.ps_hash64,
                                entry.as_hash64,
                                root_sig_hash64,
                                false,
                                false,
                                true,
                            );
                            prof.path = "zero_parse";
                            prof.deferred_us += elapsed_us(t_def, prof.mark());
                            prof.emit();
                            return 0; // S_OK
                        }
                    }
                }
            }
        }
    }

    // -----------------------------------------------------------------------
    // Full path (cold / miss / fallback / AS+MS / capture)
    // -----------------------------------------------------------------------
    let t_hash = prof.mark();
    let ms_hash64 = sha256_u64(ms_bytes);
    let ps_hash64 = if ps_bytes.is_empty() { 0 } else { sha256_u64(ps_bytes) };
    let as_hash64 = if as_bytes.is_empty() { 0 } else { sha256_u64(as_bytes) };
    prof.hash_us += elapsed_us(t_hash, prof.mark());
    queue_shader_sidecar(ms_hash64, "ms.dxil", ms_bytes);
    if !ps_bytes.is_empty() {
        queue_shader_sidecar(ps_hash64, "ps.dxil", ps_bytes);
    }
    if !as_bytes.is_empty() {
        queue_shader_sidecar(as_hash64, "as.dxil", as_bytes);
    }

    let t_meta = prof.mark();
    // Extract MS metadata (pure Rust from DXBC)
    let ms_meta = extract_ms_meta_from_dxbc(ms_bytes).unwrap_or(MsMeta {
        output_topology: 3,
        ..Default::default()
    });
    let meta_ok = ms_meta.parsed;
    let sfi_needs_lower16 = shader_needs_native16(ms_bytes);
    let ms_needs_lower16 = if meta_ok {
        ms_meta.needs_lower16
    } else {
        sfi_needs_lower16
    };
    prof.dxil_meta_us += elapsed_us(t_meta, prof.mark());

    let layout_key = LayoutKey {
        layout_version: 1,
        convert_abi: CONVERT_ABI_CURRENT,
        dxil_ms_hash: ms_hash64,
        dxil_ps_hash: ps_hash64,
        dxil_as_hash: as_hash64,
        root_sig_hash: root_sig_hash64,
        numthreads_x: ms_meta.numthreads_x,
        numthreads_y: ms_meta.numthreads_y,
        numthreads_z: ms_meta.numthreads_z,
        shader_max_verts: ms_meta.shader_max_verts,
        shader_max_prims: ms_meta.shader_max_prims,
        output_topology: if meta_ok { ms_meta.output_topology } else { 3 },
        policy: if ms_needs_lower16 {
            LAYOUT_POLICY_NEEDS_LOWER16
        } else {
            0
        },
    };
    let layout_hash = compute_layout_hash(&layout_key).unwrap_or(0);
    let layout_hex = format!("{layout_hash:016x}");

    let t_bio0 = prof.mark();
    let _ = cached_bundle_exists(&get_paths().cache_root, layout_hash);
    prof.bundle_io_us += elapsed_us(t_bio0, prof.mark());

    // Registry lookup
    let reg = global_registry();
    let res = reg.map(|r| r.resolve(layout_hash)).unwrap_or_default();
    let entry = res.entry;
    let mgid = entry.map(|e| e.identity.mesh_group_id).unwrap_or(0);
    let entry_flags = entry.map(|e| e.classify.flags).unwrap_or(0);
    let mut meta_mismatch = false;
    if let (Some(e), true) = (entry, meta_ok) {
        let g = &e.geometry;
        if g.numthreads_x != ms_meta.numthreads_x
            || g.numthreads_y != ms_meta.numthreads_y
            || g.numthreads_z != ms_meta.numthreads_z
            || g.shader_max_verts != ms_meta.shader_max_verts
            || g.shader_max_prims != ms_meta.shader_max_prims
            || g.output_topology != ms_meta.output_topology
        {
            meta_mismatch = true;
        }
    }

    // The game-visible PSO handle is selected at the end, once the emulated
    // fast/fallback/tier0/as_cs PSOs exist (never the synthetic COM by default).
    let is_line = meta_ok && ms_meta.output_topology == 2;
    let t_standin = prof.mark();

    // 3. Load or translate DXIL bundle
    let allow_fast_conv = meta_ok && !has_as && ms_meta.output_topology == 3;
    let auto_fast_eligible = auto_fast_enabled()
        && !res.found
        && res.reason_mask == ResolveReasonBits::NOT_FOUND
        && allow_fast_conv
        && rs_ready
        && !meta_mismatch
        && !res.rejected;
    let trust_asset_finite = entry
        .map(|e| {
            meta_ok
                && !has_as
                && !meta_mismatch
                && rs_ready
                && res.found
                && res.use_fast_path
                && !res.rejected
                && e.classify.classification == MregClassification::StaticFastPath as u32
                && (e.classify.flags & MregFlags::ASSET_VERIFIED) != 0
                && !is_fallback_required(e.classify.flags)
        })
        .unwrap_or(false);

    let t_bio1 = prof.mark();
    let conv = convert_or_load_bundle(&ConvertBundleRequest {
        ms_bytes,
        ps_bytes,
        as_bytes,
        ms_meta,
        layout_hash,
        mesh_group_id: mgid,
        ms_hash64,
        ps_hash64,
        as_hash64,
        root_sig_hash64,
        allow_fast: allow_fast_conv,
        force_fallback: !allow_fast_conv,
        trust_asset_finite,
        packed_attr: packed_attr_enabled(),
    });
    // Reuse a real CS blob when a dummy compute PSO is needed for the game-visible handle.
    let dummy_cs_hint: Vec<u8> = if !conv.fast_cs.is_empty() {
        conv.fast_cs.clone()
    } else {
        conv.fallback_cs.clone()
    };
    prof.bundle_io_us += elapsed_us(t_bio1, prof.mark());

    if !conv.ok {
        if capture_enabled() {
            capture_log(
                "error",
                &format!(
                    "ConvertMeshShader ok=0 reason={} layout={layout_hex} has_as={has_as} is_line={is_line}",
                    conv.reason
                ),
            );
        }
        write_failure_json(
            &format!("unknown_{ms_hash64:016x}"),
            "dxil_converter",
            E_FAIL,
            &conv.reason,
            &layout_hex,
        );
    } else if capture_enabled() {
        capture_log(
            "info",
            &format!(
                "ConvertMeshShader ok=1 layout={layout_hex} has_as={has_as} is_line={is_line}"
            ),
        );
    }

    let meta_abi_ok = conv.ok
        && conv.meta.magic == K_META_MAGIC
        && conv.meta.version == K_META_VERSION
        && conv.meta.header_size == K_META_HEADER_SIZE as u16
        && conv.meta.convert_abi == CONVERT_ABI_CURRENT
        && conv.meta.layout_hash == layout_hash
        && (conv.artifact_crc32 == 0 || conv.artifact_crc32 == conv.meta.bundle_crc32);

    // 4. Validate FAST and FALLBACK
    let mut fast_valid = false;
    let mut fallback_valid = false;
    if conv.ok && !res.rejected {
        let mut f = FastCheckInput {
            resolve_found: res.found,
            resolve_use_fast_path: res.use_fast_path,
            resolve_rejected: res.rejected,
            resolve_effective_classification: res.effective_classification as u32,
            entry_present: entry.is_some(),
            convert_ok: meta_abi_ok,
            stream_has_as: has_as,
            convert_abi_current: CONVERT_ABI_CURRENT,
            convert_abi: conv.meta.convert_abi,
            computed_layout_hash: layout_hash,
            computed_ms_hash: ms_hash64,
            computed_ps_hash: ps_hash64,
            computed_as_hash: as_hash64,
            computed_root_sig_hash: root_sig_hash64,
            meta_parsed: meta_ok,
            parsed_num_threads_x: u32::from(ms_meta.numthreads_x),
            parsed_num_threads_y: u32::from(ms_meta.numthreads_y),
            parsed_num_threads_z: u32::from(ms_meta.numthreads_z),
            parsed_max_verts: u32::from(ms_meta.shader_max_verts),
            parsed_max_prims: u32::from(ms_meta.shader_max_prims),
            parsed_output_topology: u32::from(ms_meta.output_topology),
            meta_magic: conv.meta.magic,
            meta_version: conv.meta.version,
            meta_header_size: conv.meta.header_size,
            meta_convert_abi: conv.meta.convert_abi,
            meta_layout_hash: conv.meta.layout_hash,
            meta_bundle_crc32: conv.meta.bundle_crc32,
            artifact_crc32: conv.artifact_crc32,
            fast_available: (conv.meta.fast.flags & VARIANT_FLAG_AVAILABLE) != 0,
            fast_index_only: (conv.meta.fast.flags & VARIANT_FLAG_INDEX_ONLY) != 0,
            fast_max_verts: conv.meta.fast.max_verts,
            fast_max_prims: conv.meta.fast.max_prims,
            fast_vertex_bytes: conv.meta.fast.vertex_bytes,
            fast_max_groups: conv.meta.fast.max_groups,
            fast_idx_region: conv.meta.fast.idx_region,
            fast_num_threads_x: conv.meta.fast.numthreads_x,
            fast_num_threads_y: conv.meta.fast.numthreads_y,
            fast_num_threads_z: conv.meta.fast.numthreads_z,
            fast_cs_size: conv.meta.fast.cs_size,
            fast_vs_size: conv.meta.fast.vs_size,
            actual_cs_size: conv.fast_cs.len() as u32,
            actual_vs_size: conv.fast_vs.len() as u32,
            fast_index_size: conv.meta.fast.index_size,
            fast_index_r16: (conv.meta.fast.flags & VARIANT_FLAG_INDEX_R16) != 0,
            fast_compacted: (conv.meta.fast.flags & VARIANT_FLAG_COMPACTED) != 0,
            fast_draw_args_offset: conv.meta.fast.draw_args_offset,
            fast_trash_offset: conv.meta.fast.trash_offset,
            fast_flags: conv.meta.fast.flags,
            fast_nan_free_fast: (conv.meta.fast.flags & VARIANT_FLAG_NAN_FREE_FAST) != 0,
            fast_nan_sanitized: (conv.meta.fast.flags & VARIANT_FLAG_NAN_SANITIZED) != 0,
            trust_asset_finite,
            ..Default::default()
        };
        if let Some(e) = entry {
            f.entry_classification = e.classify.classification;
            f.entry_flags = e.classify.flags;
            f.entry_convert_abi = e.classify.convert_abi;
            f.entry_mesh_group_id = e.identity.mesh_group_id;
            f.entry_layout_hash = e.identity.layout_hash;
            f.entry_ms_hash = e.identity.dxil_ms_hash;
            f.entry_ps_hash = e.identity.dxil_ps_hash;
            f.entry_as_hash = e.identity.dxil_as_hash;
            f.entry_root_sig_hash = e.identity.root_sig_hash;
            f.entry_vertex_stride = e.geometry.vertex_stride;
            f.entry_artifact_crc32 = e.name_artifact.artifact_crc32;
            f.entry_max_verts = e.geometry.shader_max_verts;
            f.entry_max_prims = e.geometry.shader_max_prims;
            f.entry_num_threads_x = e.geometry.numthreads_x;
            f.entry_num_threads_y = e.geometry.numthreads_y;
            f.entry_num_threads_z = e.geometry.numthreads_z;
            f.entry_output_topology = e.geometry.output_topology;
        }
        if res.found {
            fast_valid = validate_fast_variant(&f) == FastReject::None && !has_as;
        } else if auto_fast_eligible {
            fast_valid = validate_auto_fast_variant(&f) == FastReject::None && !has_as;
        }

        let fb = FallbackCheckInput {
            convert_ok: meta_abi_ok,
            meta_magic: conv.meta.magic,
            meta_version: conv.meta.version,
            meta_header_size: conv.meta.header_size,
            meta_convert_abi: conv.meta.convert_abi,
            convert_abi_current: CONVERT_ABI_CURRENT,
            meta_layout_hash: conv.meta.layout_hash,
            computed_layout_hash: layout_hash,
            fallback_available: (conv.meta.fallback.flags & VARIANT_FLAG_AVAILABLE) != 0,
            fallback_max_verts: conv.meta.fallback.max_verts,
            fallback_max_prims: conv.meta.fallback.max_prims,
            fallback_vertex_bytes: conv.meta.fallback.vertex_bytes,
            fallback_max_groups: conv.meta.fallback.max_groups,
            fallback_idx_region: conv.meta.fallback.idx_region,
            fallback_num_threads_x: conv.meta.fallback.numthreads_x,
            fallback_num_threads_y: conv.meta.fallback.numthreads_y,
            fallback_num_threads_z: conv.meta.fallback.numthreads_z,
            fallback_cs_size: conv.meta.fallback.cs_size,
            fallback_vs_size: conv.meta.fallback.vs_size,
            actual_cs_size: conv.fallback_cs.len() as u32,
            actual_vs_size: conv.fallback_vs.len() as u32,
            meta_parsed: meta_ok,
            parsed_max_verts: u32::from(ms_meta.shader_max_verts),
            parsed_max_prims: u32::from(ms_meta.shader_max_prims),
            parsed_num_threads_x: u32::from(ms_meta.numthreads_x),
            parsed_num_threads_y: u32::from(ms_meta.numthreads_y),
            parsed_num_threads_z: u32::from(ms_meta.numthreads_z),
            parsed_output_topology: u32::from(ms_meta.output_topology),
            entry_vertex_stride: entry.map(|e| e.geometry.vertex_stride).unwrap_or(0),
            scratch_cap: K_SCRATCH_CAP,
            fallback_index_size: conv.meta.fallback.index_size,
            fallback_index_r16: (conv.meta.fallback.flags & VARIANT_FLAG_INDEX_R16) != 0,
            fallback_compacted: (conv.meta.fallback.flags & VARIANT_FLAG_COMPACTED) != 0,
            fallback_flags: conv.meta.fallback.flags,
            fallback_draw_args_offset: conv.meta.fallback.draw_args_offset,
            fallback_trash_offset: conv.meta.fallback.trash_offset,
        };
        fallback_valid = validate_fallback_variant(&fb) == FastReject::None;
    }

    // 5. Lower PS 16-bit if needed, sanitize barycentrics if unsupported,
    //    persist gfx_state.bin, compute aux hash
    let t_ps16 = prof.mark();
    let native16 = get_device_native16(dev);
    let ps_lowered = lower_ps_if_needed(ps_bytes, native16);
    let ps_base: &[u8] = ps_lowered.as_deref().unwrap_or(ps_bytes);
    let ps_sanitized_final = if ps_lowered.is_some() {
        sanitize_ps_for_device(dev, ps_base)
    } else {
        ps_sanitized_early.clone()
    };
    let ps_used: &[u8] = ps_sanitized_final.as_deref().unwrap_or(ps_base);
    prof.dxil_meta_us += elapsed_us(t_ps16, prof.mark());
    let t_bio2 = prof.mark();
    if conv.ok && !conv.bundle_dir.as_os_str().is_empty() && pod_safe {
        write_gfx_state_sidecar_if_missing(&conv.bundle_dir, pod_stream.as_bytes());
    }
    prof.bundle_io_us += elapsed_us(t_bio2, prof.mark());
    let t_h2 = prof.mark();
    let gfx_aux_hash = if pod_safe {
        let base = compute_gfx_aux_hash(pod_stream.as_bytes(), ps_used);
        if ps_sanitized_final.is_some() {
            base ^ SANITIZED_PS_AUX_MIX
        } else {
            base
        }
    } else {
        0
    };
    prof.hash_us += elapsed_us(t_h2, prof.mark());
    let pso_crc = if conv.meta.bundle_crc32 != 0 {
        conv.meta.bundle_crc32
    } else {
        conv.artifact_crc32
    };

    // 6. Create emulated PSOs
    let mut fast_var = VariantInfo::default();
    let mut fb_var = VariantInfo::default();
    let mut tier0_info = Tier0Info::default();
    let mut as_cs_pso = None;
    let mut deferred_fallback = None;
    let mut auto_fast = false;

    if fast_valid && rs_ready && !res.rejected {
        let t_pl = prof.mark();
        // SAFETY: `dev`, `compute_rs`, and `ops` are valid.
        let cs_res = unsafe {
            create_cs_pso(
                dev,
                compute_rs,
                &conv.fast_cs,
                ops,
                layout_hash,
                pso_crc,
                PsoStage::CsFast,
                0,
            )
        };
        if let Err(hr) = &cs_res {
            // SAFETY: `dev` is live.
            if unsafe { is_device_removed_hr(dev, *hr) } {
                prof.pipe_lib_us += elapsed_us(t_pl, prof.mark());
                prof.emit();
                return *hr;
            }
        }
        // SAFETY: `dev2`, `emu_base_stream`, bytecode slices, and `ops` are valid.
        let gfx_res = unsafe {
            create_gfx_pso(
                dev2,
                &emu_base_stream,
                ps_used,
                &conv.fast_vs,
                ops,
                layout_hash,
                pso_crc,
                PsoStage::GfxFast,
                gfx_aux_hash,
                pod_safe,
                false,
                orig_rs_flags,
                gfx_rs_flags,
            )
        };
        if let Err(hr) = &gfx_res {
            // SAFETY: `dev` is live.
            if unsafe { is_device_removed_hr(dev, *hr) } {
                prof.pipe_lib_us += elapsed_us(t_pl, prof.mark());
                prof.emit();
                return *hr;
            }
        }
        prof.pipe_lib_us += elapsed_us(t_pl, prof.mark());
        if let (Ok(cs), Ok(gfx)) = (cs_res, gfx_res) {
            fast_var = VariantInfo {
                available: true,
                cs: Some(cs),
                gfx: Some(gfx),
                max_prims: conv.meta.fast.max_prims,
                max_verts: 0,
                vertex_bytes: 0,
                max_groups: conv.meta.fast.max_groups,
                idx_region: conv.meta.fast.idx_region,
                compacted: (conv.meta.fast.flags & VARIANT_FLAG_COMPACTED) != 0,
                index_r16: (conv.meta.fast.flags & VARIANT_FLAG_INDEX_R16) != 0,
            };
            auto_fast = auto_fast_eligible;
        }
    }

    // Tier-0 direct pull-VS graphics PSO (non-fatal: FAST/FALLBACK remain).
    if !has_as && !is_line && fast_var.available && !conv.tier0_vs.is_empty() {
        let t_t0 = prof.mark();
        // SAFETY: `dev2`, `emu_base_stream`, bytecode slices, and `ops` are valid.
        let tier0_res = unsafe {
            create_gfx_pso(
                dev2,
                &emu_base_stream,
                ps_used,
                &conv.tier0_vs,
                ops,
                layout_hash,
                pso_crc,
                PsoStage::GfxTier0,
                gfx_aux_hash,
                pod_safe,
                false,
                orig_rs_flags,
                gfx_rs_flags,
            )
        };
        match tier0_res {
            Ok(p) => {
                tier0_info = Tier0Info {
                    available: true,
                    gfx: Some(p),
                    max_prims: fast_var.max_prims,
                };
            }
            Err(hr) => {
                // SAFETY: `dev` is live.
                if unsafe { is_device_removed_hr(dev, hr) } {
                    prof.pipe_lib_us += elapsed_us(t_t0, prof.mark());
                    prof.emit();
                    return hr;
                }
            }
        }
        prof.pipe_lib_us += elapsed_us(t_t0, prof.mark());
    }

    if fallback_valid && rs_ready && !res.rejected && has_as && !conv.as_cs.is_empty() {
        // SAFETY: `dev` and `compute_rs` are valid.
        match unsafe {
            create_cs_pso(
                dev,
                compute_rs,
                &conv.as_cs,
                ops,
                layout_hash,
                pso_crc,
                PsoStage::AsCs,
                0,
            )
        } {
            Ok(p) => as_cs_pso = Some(p),
            Err(hr) => {
                write_failure_json(
                    &format!("unknown_{as_hash64:016x}"),
                    "emu_as_cs",
                    hr,
                    "emu_as_cs_failed",
                    &layout_hex,
                );
                // SAFETY: `dev` is live.
                if unsafe { is_device_removed_hr(dev, hr) } {
                    prof.emit();
                    return hr;
                }
                fallback_valid = false;
            }
        }
    }

    let t_def = prof.mark();
    if fallback_valid && rs_ready && !res.rejected {
        if fast_var.available {
            // Retain device2 & compute_rs refs for lazy fallback creation.
            // SAFETY: Both pointers are live COM objects (`ID3D12Device2` inherits `IUnknown`).
            unsafe {
                let d_unk = dev2 as *mut mh_d3d12_raw::vtables::IUnknown;
                ((*(*d_unk).vtbl).add_ref)(d_unk);
                ((*(*compute_rs).vtbl).base.base.base.add_ref)(compute_rs as *mut _);
            }
            deferred_fallback = Some(DeferredFallback {
                attempted: false,
                lazy_load_from_disk: false,
                dev: dev2,
                compute_rs,
                base_stream: emu_base_stream,
                ps_bytes: ps_used.to_vec(),
                cs_bytes: conv.fallback_cs,
                vs_bytes: conv.fallback_vs,
                layout_hash,
                bundle_crc: pso_crc,
                packed_attr: (conv.meta.fallback.flags & VARIANT_FLAG_PACKED_ATTR) != 0,
                max_prims: conv.meta.fallback.max_prims,
                max_verts: conv.meta.fallback.max_verts,
                vertex_bytes: conv.meta.fallback.vertex_bytes,
                max_groups: conv.meta.fallback.max_groups,
                idx_region: conv.meta.fallback.idx_region,
                gfx_aux_hash,
                pod_safe,
                is_line,
                orig_rs_flags,
                gfx_rs_flags,
            });
        } else {
            let t_fb = prof.mark();
            // SAFETY: `dev`, `compute_rs`, and `ops` are valid.
            let cs_res = unsafe {
                create_cs_pso(
                    dev,
                    compute_rs,
                    &conv.fallback_cs,
                    ops,
                    layout_hash,
                    pso_crc,
                    PsoStage::CsFallback,
                    0,
                )
            };
            if let Err(hr) = &cs_res {
                // SAFETY: `dev` is live.
                if unsafe { is_device_removed_hr(dev, *hr) } {
                    prof.pipe_lib_us += elapsed_us(t_fb, prof.mark());
                    prof.emit();
                    return *hr;
                }
            }
            // SAFETY: `dev2`, `emu_base_stream`, bytecode slices, and `ops` are valid.
            let gfx_res = unsafe {
                create_gfx_pso(
                    dev2,
                    &emu_base_stream,
                    ps_used,
                    &conv.fallback_vs,
                    ops,
                    layout_hash,
                    pso_crc,
                    PsoStage::GfxFallback,
                    gfx_aux_hash,
                    pod_safe,
                    is_line,
                    orig_rs_flags,
                    gfx_rs_flags,
                )
            };
            if let Err(hr) = &gfx_res {
                // SAFETY: `dev` is live.
                if unsafe { is_device_removed_hr(dev, *hr) } {
                    prof.pipe_lib_us += elapsed_us(t_fb, prof.mark());
                    prof.emit();
                    return *hr;
                }
            }
            if let (Ok(cs), Ok(gfx)) = (cs_res, gfx_res) {
                fb_var = VariantInfo {
                    available: true,
                    cs: Some(cs),
                    gfx: Some(gfx),
                    max_prims: conv.meta.fallback.max_prims,
                    max_verts: conv.meta.fallback.max_verts,
                    vertex_bytes: conv.meta.fallback.vertex_bytes,
                    max_groups: conv.meta.fallback.max_groups,
                    idx_region: conv.meta.fallback.idx_region,
                    compacted: false,
                    index_r16: false,
                };
            }
        }
    }

    let _ = entry_flags;
    let _ = MregOutputTopology::Triangle;

    let emu = Box::leak(Box::new(Mutex::new(EmuPso {
        layout_hash,
        mesh_group_id: mgid,
        ms_hash64,
        root_sig_hash64,
        has_entry: entry.is_some(),
        entry_index_size: entry.map(|e| u32::from(e.geometry.index_size)).unwrap_or(0),
        entry_uvi_size: entry
            .map(|e| u32::from(e.geometry.unique_vertex_index_size))
            .unwrap_or(0),
        rejected: res.rejected,
        auto_fast,
        has_as,
        is_line,
        game_rs: game_rs_ptr as usize,
        gfx_rs,
        compute_rs,
        rs_params,
        rs_param_sig_info,
        emu_uav,
        emu_srv,
        emu_args_gfx,
        emu_args_compute,
        emu_off_gfx,
        emu_off_compute,
        off_is_cbv,
        gfx_param_map,
        compute_param_map,
        gfx_cbv_shrink,
        extra_stand_pso: None,
        as_cs_pso,
        fast: fast_var,
        fallback: fb_var,
        deferred_fallback,
        tier0: tier0_info,
        ms_dxbc_for_topo: if topo_cache_enabled() && !has_as && !is_line {
            Some(ms_bytes.to_vec())
        } else {
            None
        },
        topo_deps: None,
    })));

    // Select the real game-visible handle now that all variant PSOs exist.
    // Prefer an emulated variant / dummy compute PSO; if that is impossible
    // (for example 64-DWORD all-ALL root signature with aux variants disabled,
    // null compute_rs, or unsupported RIID), degrade to the original-stream
    // null-VS real PSO built with the caller's own root signature and RIID.
    let acquired = if riid_supported {
        // SAFETY: `dev`/`compute_rs`/`gfx_rs` are live COM objects (or null when
        // emulation is unavailable) and `ops` holds unhooked originals.
        unsafe {
            acquire_standin_handle(
                emu,
                dev,
                compute_rs,
                gfx_rs,
                riid_supported,
                is_line,
                Some(dummy_cs_hint.as_slice()),
                ops,
            )
        }
    } else {
        None
    };
    if let Some(handle) = acquired {
        // SAFETY: `out` validated non-null at entry.
        unsafe {
            *out = handle;
        }
    } else {
        // SAFETY: `dev2`, `riid`, and `out` are valid per CreatePipelineState;
        // `sv` is the live caller stream and `create_gfx` is the unhooked original.
        match unsafe {
            try_create_stream_fallback(emu, dev2, sv, riid, out, is_line, create_gfx)
        } {
            Ok(()) => {}
            Err(hr) => {
                prof.standin_us += elapsed_us(t_standin, prof.mark());
                write_failure_json(
                    &format!("unknown_{ms_hash64:016x}"),
                    "stand_in",
                    hr,
                    "stand_in_failed",
                    &layout_hex,
                );
                prof.emit();
                return hr;
            }
        }
    }
    prof.standin_us += elapsed_us(t_standin, prof.mark());

    capture_pso(
        layout_hash,
        ms_hash64,
        ps_hash64,
        as_hash64,
        root_sig_hash64,
        has_as,
        is_line,
        conv.ok,
    );
    prof.deferred_us += elapsed_us(t_def, prof.mark());
    prof.emit();
    0
}

// ---------------------------------------------------------------------------
// Variant selection helper
// ---------------------------------------------------------------------------
struct VariantSelection {
    choice: VariantChoice,
}

fn evaluate_variant_selection(s: &ClState, e: &EmuPso) -> VariantSelection {
    // Hot path: only index-config evidence (root constants b1 space0 in {2,4})
    // and the PSO identity are needed; no DispatchPattern allocation/hash.
    let valid_group_match = (e.has_entry && e.mesh_group_id != 0) || e.auto_fast;

    let mut index_evidence = false;
    let mut inferred_index_size = 0u32;
    let lim = e.rs_params.len().min(s.gfx.args.len());
    for i in 0..lim {
        let p = &e.rs_params[i];
        if p.typ == D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS
            && p.space == 0
            && p.shader_register == 1
            && p.num_dwords >= 1
        {
            if let RootArg::Consts(ref vals) = s.gfx.args[i] {
                if let Some(&v) = vals.first() {
                    if v == 2 || v == 4 {
                        inferred_index_size = v;
                        index_evidence = true;
                        break;
                    }
                }
            }
        }
    }
    let index_mismatch = index_evidence
        && e.has_entry
        && (e.entry_index_size != inferred_index_size || e.entry_uvi_size != inferred_index_size);

    VariantSelection {
        choice: choose_variant_for_pso(
            valid_group_match,
            index_evidence,
            index_mismatch,
            e.auto_fast,
            e.fast.available,
            e.fallback.available,
        ),
    }
}

// ---------------------------------------------------------------------------
// Barrier Fusion batch flusher (CS_1..CS_N -> 1 barrier -> VS_1..VS_N)
// ---------------------------------------------------------------------------
// SAFETY: `cl` is live, the owning device locks (`record_mu`/`inner`) are held, and `ops` are unhooked originals.
unsafe fn flush_pending_dispatches_locked(
    cl: *mut ID3D12GraphicsCommandList,
    s: &mut ClState,
    d: &mut EmuDevice,
    ops: &EmuClOps,
) {
    if s.pending_dispatches.is_empty() {
        set_has_pending_dispatches(s, false);
        return;
    }
    let (
        Some(resource_barrier),
        Some(set_pso),
        Some(set_cmp_rs),
        Some(set_gfx_rs),
        Some(set_cmp_uav),
        Some(set_cmp_srv),
        Some(_set_cmp_consts),
        Some(set_gfx_srv),
        Some(_set_gfx_consts),
        Some(set_ib),
        Some(set_topo),
        Some(dispatch),
        Some(draw_indexed),
        Some(exec_indirect),
    ) = (
        ops.resource_barrier,
        ops.set_pipeline_state,
        ops.set_compute_rs,
        ops.set_graphics_rs,
        ops.set_compute_uav,
        ops.set_compute_srv,
        ops.set_compute_consts,
        ops.set_graphics_srv,
        ops.set_graphics_consts,
        ops.ia_set_index_buffer,
        ops.ia_set_primitive_topology,
        ops.dispatch,
        ops.draw_indexed_instanced,
        ops.execute_indirect,
    )
    else {
        s.clear_pending_dispatches();
        return;
    };
    let Some(scratch_res) = d.scratch.as_ref().map(|r| r.as_ptr() as *mut c_void) else {
        s.clear_pending_dispatches();
        return;
    };
    let draw_sig_ptr = d
        .draw_indexed_sig
        .as_ref()
        .map(|p| p.as_ptr() as *mut c_void)
        .unwrap_or(ptr::null_mut());

    // Take ownership of the queue (preserving Vec capacity across flushes).
    let mut batch = core::mem::take(&mut s.pending_dispatches);
    s.pending_allocs.clear();
    s.pending_last_state_ver = 0;
    set_has_pending_dispatches(s, false);
    if batch.iter().any(|it| it.off_is_cbv)
        && (ops.set_compute_cbv.is_none() || ops.set_graphics_cbv.is_none())
    {
        batch.clear();
        s.pending_dispatches = batch;
        return;
    }
    if batch.iter().any(|it| !it.gfx_cbv_shrink.is_empty())
        && ops.set_graphics_cbv.is_none()
    {
        batch.clear();
        s.pending_dispatches = batch;
        return;
    }

    // Emulation is about to emit both compute and graphics state; each stage
    // is marked dirty below only when its commands are actually emitted.
    set_emu_active(s, true);
    // Delta-binding caches (reused across the batch; cleared on RS change).
    let args_still_valid_pre =
        s.emu_active && s.emu_bound_gfx_rs != 0 && s.emu_bound_args_ver == s.state_ver;
    let mut last_gfx_args = if args_still_valid_pre {
        core::mem::take(&mut s.emu_bound_gfx_args)
    } else {
        s.emu_bound_gfx_args.clear();
        Vec::new()
    };
    let mut last_cmp_args = if args_still_valid_pre {
        core::mem::take(&mut s.emu_bound_cmp_args)
    } else {
        s.emu_bound_cmp_args.clear();
        Vec::new()
    };

    // Zero-alloc fast paths for homogeneous batches (common case).
    let uniform_bs = batch.len() <= 1 || batch.iter().skip(1).all(|it| it.gfx_args_override.is_none());
    let active_bs: Vec<usize> = if uniform_bs {
        Vec::new()
    } else {
        let mut v = Vec::with_capacity(batch.len());
        let mut cur_bs = 0usize;
        for (i, item) in batch.iter().enumerate() {
            if item.gfx_args_override.is_some() {
                cur_bs = i;
            }
            v.push(cur_bs);
        }
        v
    };

    let any_game_uav = batch.iter().any(|it| it.has_game_uav);
    let key_of = |it: &PendingDispatch| -> (u64, usize) {
        (
            if it.mesh_group_id != 0 {
                it.mesh_group_id
            } else {
                it.layout_hash
            },
            it.cs_pso,
        )
    };
    let first_key = key_of(&batch[0]);
    let mixed_keys = !any_game_uav && batch.len() > 1 && batch.iter().skip(1).any(|it| key_of(it) != first_key);
    let cs_order: Vec<usize> = if mixed_keys {
        let cs_keys: Vec<(u64, usize)> = batch.iter().map(key_of).collect();
        plan_cs_emission_order(&cs_keys, false)
    } else {
        Vec::new()
    };

    // SAFETY: `cl` is live; `ops` are unhooked originals; all scratch slots are provably disjoint.
    unsafe {
        // 1. Single barrier into UNORDERED_ACCESS before the entire compute batch.
        // Every emulated sequence starts from the per-CL K_SCRATCH_READ state.
        let mut scratch_state = s.emu_scratch_state;
        if scratch_state != D3D12_RESOURCE_STATE_UNORDERED_ACCESS {
            let tb = make_transition(
                scratch_res,
                scratch_state,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            );
            resource_barrier(cl, 1, &tb);
            scratch_state = D3D12_RESOURCE_STATE_UNORDERED_ACCESS;
        } else {
            let ub = make_uav_barrier(scratch_res);
            resource_barrier(cl, 1, &ub);
        }
        s.emu_scratch_state = scratch_state;

        // Opt-in GPU timestamp profiling slot (`MESH_HYBRID_PROFILE_GPU=1`).
        let prof_pair = if profile_gpu_enabled() {
            if let (Some(cb), Some(eq), Some(rq)) =
                (ops.create_buffer, ops.end_query, ops.resolve_query_data)
            {
                let dev_ptr = d.dev.as_ptr();
                if d.profiler.ensure_init(dev_ptr, cb) {
                    if let (Some(slot), Some(h), Some(rb)) = (
                        d.profiler.alloc_slot(),
                        d.profiler.heap.as_ref().map(|x| x.as_ptr()),
                        d.profiler.readback.as_ref().map(|x| x.as_ptr()),
                    ) {
                        Some((slot, h, rb, eq, rq))
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };

        // 2. Compute phase: CS_1, CS_2, ..., CS_N
        if let Some((ps, h, _, eq, _)) = prof_pair {
            eq(cl, h, D3D12_QUERY_TYPE_TIMESTAMP, ps * PROF_TIMESTAMPS_PER_SAMPLE);
        }
        let emu_was_flushed = s.emu_active && s.emu_bound_gfx_rs != 0;
        let args_still_valid = emu_was_flushed && s.emu_bound_args_ver == s.state_ver;
        let mut bound_cmp_rs = if emu_was_flushed {
            s.emu_bound_compute_rs
        } else {
            0
        };
        let mut bound_cmp_pso = 0usize;
        let mut bound_cmp_args_ver = if args_still_valid {
            s.emu_bound_args_ver
        } else {
            0
        };
        let mut bound_cmp_off_valid = false;
        let mut bound_cmp_off = [0u32; 6];
        let mut bound_cmp_uav: (u32, u64) = (u32::MAX, 0);
        let mut bound_cmp_srv: (u32, u64) = (u32::MAX, 0);
        for i in 0..batch.len() {
            let idx = cs_order.get(i).copied().unwrap_or(i);
            let it = &batch[idx];
            if bound_cmp_rs != it.compute_rs {
                set_cmp_rs(cl, it.compute_rs as *mut c_void);
                s.compute_state_dirty = true;
                trace_rs_event(cl, "emu_cs_rs", false, it.compute_rs as *mut c_void);
                bound_cmp_rs = it.compute_rs;
                bound_cmp_args_ver = 0;
                bound_cmp_off_valid = false;
                bound_cmp_uav = (u32::MAX, 0);
                bound_cmp_srv = (u32::MAX, 0);
                last_cmp_args.clear();
            }
            if bound_cmp_args_ver != it.state_ver {
                let bs_idx = if uniform_bs { 0 } else { active_bs[idx] };
                if let Some(ref bs) = batch[bs_idx].gfx_args_override {
                    bind_root_args_tracked(
                        cl,
                        ops,
                        bs,
                        false,
                        Some(&*it.compute_param_map),
                        &mut last_cmp_args,
                    );
                    bound_cmp_args_ver = it.state_ver;
                }
            }
            if bound_cmp_pso != it.cs_pso {
                set_pso(cl, it.cs_pso as *mut c_void);
                bound_cmp_pso = it.cs_pso;
            }
            let uav_bind = (it.emu_uav, it.scratch_slot_va);
            if bound_cmp_uav != uav_bind {
                set_cmp_uav(cl, it.emu_uav, it.scratch_slot_va);
                bound_cmp_uav = uav_bind;
            }
            let srv_bind = (it.emu_args_compute, it.dims_va);
            if bound_cmp_srv != srv_bind {
                set_cmp_srv(cl, it.emu_args_compute, it.dims_va);
                bound_cmp_srv = srv_bind;
            }
            let off = [it.ox, it.oy, it.oz, it.nx, it.ny, it.nz];
            if !bound_cmp_off_valid || bound_cmp_off != off {
                let _ = bind_compute_off(
                    cl,
                    ops,
                    it.emu_off_compute,
                    &off,
                    it.off_va,
                    it.off_is_cbv,
                );
                bound_cmp_off_valid = true;
                bound_cmp_off = off;
            }
            s.compute_state_dirty = true;
            dispatch(cl, it.nx, it.ny, it.nz);
        }
        s.emu_bound_compute_rs = bound_cmp_rs;

        // 3. ONE SINGLE transition barrier between all CS dispatches and all VS draws!
        if let Some((ps, h, _, eq, _)) = prof_pair {
            eq(cl, h, D3D12_QUERY_TYPE_TIMESTAMP, ps * PROF_TIMESTAMPS_PER_SAMPLE + 1);
        }
        let tb_rd = make_transition(
            scratch_res,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            K_SCRATCH_READ,
        );
        resource_barrier(cl, 1, &tb_rd);
        if let Some((ps, h, _, eq, _)) = prof_pair {
            eq(cl, h, D3D12_QUERY_TYPE_TIMESTAMP, ps * PROF_TIMESTAMPS_PER_SAMPLE + 2);
        }
        s.emu_scratch_state = K_SCRATCH_READ;

        // 4. Graphics phase: VS_1, VS_2, ..., VS_N (strict submission order for pixel parity)
        let mut bound_gfx_rs = if emu_was_flushed {
            s.emu_bound_gfx_rs
        } else {
            0
        };
        let mut bound_gfx_pso = 0usize;
        let mut bound_gfx_args_ver = if args_still_valid {
            s.emu_bound_args_ver
        } else {
            0
        };
        let mut bound_topo_tri = emu_was_flushed && s.emu_bound_topo_tri;
        let mut bound_topo_valid = emu_was_flushed;
        let mut bound_gfx_off_valid = false;
        let mut bound_gfx_off = [0u32; 6];
        let mut bound_gfx_srv_va = 0u64;
        let mut bound_gfx_args_srv: (u32, u64) = (u32::MAX, 0);
        let mut bound_ib_va = 0u64;
        let mut bound_ib_size = 0u32;
        let mut bound_ib_fmt = 0u32;

        for (idx, it) in batch.iter().enumerate() {
            let rs_changed = bound_gfx_rs != it.gfx_rs;
            if rs_changed {
                set_gfx_rs(cl, it.gfx_rs as *mut c_void);
                s.graphics_state_dirty = true;
                trace_rs_event(cl, "emu_gfx_rs", true, it.gfx_rs as *mut c_void);
                bound_gfx_rs = it.gfx_rs;
                bound_gfx_args_ver = 0;
                bound_gfx_off_valid = false;
                bound_gfx_srv_va = 0;
                bound_gfx_args_srv = (u32::MAX, 0);
                last_gfx_args.clear();
            }
            if bound_gfx_args_ver != it.state_ver {
                let bs_idx = if uniform_bs { 0 } else { active_bs[idx] };
                if let Some(ref bs) = batch[bs_idx].gfx_args_override {
                    bind_gfx_root_args_shrink_tracked(
                        cl,
                        ops,
                        bs,
                        &it.gfx_param_map,
                        &it.gfx_cbv_shrink,
                        &batch[bs_idx].shrink_cb_vas,
                        &mut last_gfx_args,
                    );
                    bound_gfx_args_ver = it.state_ver;
                }
            }
            if (!it.index_only || rs_changed) && bound_gfx_srv_va != it.scratch_slot_va {
                set_gfx_srv(cl, it.emu_srv, it.scratch_slot_va);
                bound_gfx_srv_va = it.scratch_slot_va;
            }
            if bound_gfx_pso != it.gfx_pso {
                set_pso(cl, it.gfx_pso as *mut c_void);
                bound_gfx_pso = it.gfx_pso;
            }
            if it.is_line {
                if !bound_topo_valid || bound_topo_tri {
                    set_topo(cl, D3D_PRIMITIVE_TOPOLOGY_LINELIST);
                    bound_topo_tri = false;
                    bound_topo_valid = true;
                }
            } else if !bound_topo_valid || !bound_topo_tri {
                set_topo(cl, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
                bound_topo_tri = true;
                bound_topo_valid = true;
            }
            if bound_ib_va != it.scratch_slot_va
                || bound_ib_size != it.idx_region
                || bound_ib_fmt != it.ib_fmt
            {
                let ibv = D3D12IndexBufferView {
                    buffer_location: it.scratch_slot_va,
                    size_in_bytes: it.idx_region,
                    format: it.ib_fmt,
                };
                set_ib(cl, &ibv);
                bound_ib_va = it.scratch_slot_va;
                bound_ib_size = it.idx_region;
                bound_ib_fmt = it.ib_fmt;
            }
            let args_srv_bind = (it.emu_args_gfx, it.dims_va);
            if bound_gfx_args_srv != args_srv_bind {
                set_gfx_srv(cl, it.emu_args_gfx, it.dims_va);
                bound_gfx_args_srv = args_srv_bind;
            }
            let off = [it.ox, it.oy, it.oz, it.nx, it.ny, it.nz];
            if !bound_gfx_off_valid || bound_gfx_off != off {
                let _ = bind_graphics_off(
                    cl,
                    ops,
                    it.emu_off_gfx,
                    &off,
                    it.off_va,
                    it.off_is_cbv,
                );
                bound_gfx_off_valid = true;
                bound_gfx_off = off;
            }
            let groups = u64::from(it.nx) * u64::from(it.ny) * u64::from(it.nz);
            s.graphics_state_dirty = true;
            if it.compacted && !draw_sig_ptr.is_null() {
                exec_indirect(
                    cl,
                    draw_sig_ptr,
                    groups as u32,
                    scratch_res,
                    it.slot_alloc.base_offset + u64::from(K_DRAW_ARGS_OFFSET),
                    ptr::null_mut(),
                    0,
                );
            } else {
                let vpp = if it.is_line { 2u64 } else { 3u64 };
                let draw_count = groups * u64::from(it.max_prims) * vpp;
                draw_indexed(cl, draw_count as u32, 1, 0, 0, 0);
            }
        }

        s.emu_bound_gfx_rs = bound_gfx_rs;
        s.emu_bound_gfx_pso = bound_gfx_pso;
        s.emu_bound_args_ver = bound_gfx_args_ver;
        s.emu_bound_gfx_args = last_gfx_args;
        s.emu_bound_cmp_args = last_cmp_args;
        s.emu_bound_topo_tri = bound_topo_tri;
        s.emu_bound_off_valid = bound_gfx_off_valid;
        s.emu_bound_off = bound_gfx_off;
        s.emu_bound_scratch_va = bound_ib_va;
        s.emu_bound_ib_size = bound_ib_size;
        s.emu_bound_ib_fmt = bound_ib_fmt;

        if let Some((ps, h, rb, eq, rq)) = prof_pair {
            let base_q = ps * PROF_TIMESTAMPS_PER_SAMPLE;
            eq(cl, h, D3D12_QUERY_TYPE_TIMESTAMP, base_q + 3);
            rq(
                cl,
                h,
                D3D12_QUERY_TYPE_TIMESTAMP,
                base_q,
                PROF_TIMESTAMPS_PER_SAMPLE,
                rb,
                u64::from(base_q) * 8,
            );
            let it0 = &batch[0];
            s.prof_samples.push((ps, it0.nx, it0.ny, it0.nz, true));
        }
    }
    if capture_enabled() {
        capture_log(
            "info",
            &format!(
                "emu: barrier_fusion flush batch={} barriers=1",
                batch.len()
            ),
        );
    }
    batch.clear();
    s.pending_dispatches = batch;
}

/// Flushes any deferred Barrier Fusion dispatches on `cl` without restoring game state.
///
/// # Safety
/// `cl` must be a live `ID3D12GraphicsCommandList*` and `ops` must be unhooked originals.
// SAFETY: Caller guarantees `cl` is live and `ops` are unhooked originals.
pub unsafe fn flush_pending_dispatches(cl: *mut ID3D12GraphicsCommandList, ops: &EmuClOps) {
    if cl.is_null() || !any_pending_dispatches() {
        return;
    }
    let Some(arc) = find_cl_state(cl as usize) else {
        return;
    };
    let Ok(mut s) = arc.lock() else {
        return;
    };
    if s.pending_dispatches.is_empty() {
        set_has_pending_dispatches(&mut s, false);
        return;
    }
    let ds = if s.emu_device_slot != 0 {
        // SAFETY: `emu_device_slot` is a leaked `&'static EmuDeviceSlot`.
        Some(unsafe { &*(s.emu_device_slot as *const EmuDeviceSlot) })
    } else {
        find_emu_device(s.emu_device)
    };
    let Some(ds) = ds else {
        s.clear_pending_dispatches();
        return;
    };
    let Ok(_rec_guard) = ds.record_mu.lock() else {
        return;
    };
    let Ok(mut d) = ds.inner.lock() else {
        return;
    };
    // SAFETY: `cl` is live; device locks serializing scratch ring state are held.
    unsafe { flush_pending_dispatches_locked(cl, &mut s, &mut d, ops) };
}

// ---------------------------------------------------------------------------
// Lazy restore, CL reset, ExecuteCommandLists
// ---------------------------------------------------------------------------
/// Restores game pipeline state on `cl` if an emulated dispatch left it dirty.
///
/// # Safety
/// `cl` must be a valid live `ID3D12GraphicsCommandList*` and `ops` must be unhooked originals.
// SAFETY: Caller guarantees `cl` is live and `ops` are unhooked originals.
pub unsafe fn flush_emu_state_if_active(cl: *mut ID3D12GraphicsCommandList, ops: &EmuClOps) {
    if cl.is_null() || (!any_emu_active() && !any_pending_dispatches()) {
        return;
    }
    let Some(arc) = find_cl_state(cl as usize) else {
        return;
    };
    let Ok(mut s) = arc.lock() else {
        return;
    };
    if !s.pending_dispatches.is_empty() {
        let ds = if s.emu_device_slot != 0 {
            // SAFETY: `emu_device_slot` is a leaked `&'static EmuDeviceSlot`.
            Some(unsafe { &*(s.emu_device_slot as *const EmuDeviceSlot) })
        } else {
            find_emu_device(s.emu_device)
        };
        if let Some(ds) = ds {
            if let Ok(_rec_guard) = ds.record_mu.lock() {
                if let Ok(mut d) = ds.inner.lock() {
                    // SAFETY: `cl` is live and device locks are held.
                    unsafe { flush_pending_dispatches_locked(cl, &mut s, &mut d, ops) };
                }
            }
        } else {
            s.clear_pending_dispatches();
        }
    }
    if !s.emu_active {
        return;
    }
    let (Some(set_pso), Some(set_gfx_rs), Some(set_ib), Some(set_topo), Some(set_cmp_rs)) = (
        ops.set_pipeline_state,
        ops.set_graphics_rs,
        ops.ia_set_index_buffer,
        ops.ia_set_primitive_topology,
        ops.set_compute_rs,
    ) else {
        return;
    };
    // SAFETY: `cl` is live and `ops` are unhooked originals.
    unsafe {
        if s.pso != 0 && !is_emu_pso(s.pso as *mut c_void) {
            set_pso(cl, s.pso as *mut c_void);
        }
        if s.gfx.rs != 0 {
            set_gfx_rs(cl, s.gfx.rs as *mut c_void);
            bind_root_args(cl, ops, &s.gfx, true, None);
        } else {
            set_gfx_rs(cl, ptr::null_mut());
        }
        if s.has_ib {
            set_ib(cl, &s.ib);
        } else {
            set_ib(cl, ptr::null());
        }
        set_topo(cl, s.topo);
        if s.cmp.rs != 0 {
            set_cmp_rs(cl, s.cmp.rs as *mut c_void);
            bind_root_args(cl, ops, &s.cmp, false, None);
        } else {
            set_cmp_rs(cl, ptr::null_mut());
        }
    }
    s.emu_dirty_reset();
}

/// Restores the host compute pipeline state when emulation left the compute
/// root signature / bindings / PSO dirty.
///
/// Designed for `mh-proxy` wrappers around `SetComputeRoot*` (and any compute
/// reuse that did not call `SetComputeRootSignature` first): it re-binds the
/// tracked host compute root signature and its arguments (plus the host PSO when
/// non-emulated), then clears the compute dirty flag. When no host root
/// signature was tracked (`s.cmp.rs == 0`) it explicitly unbinds the emulated
/// compute root signature with `SetComputeRootSignature(null)` so the driver
/// never retains a truncated emulation/compactor table.
///
/// # Safety
/// `cl` must be null or a valid live `ID3D12GraphicsCommandList*` and `ops`
/// must hold unhooked originals.
// SAFETY: Caller guarantees `cl` is live and `ops` are unhooked originals.
pub unsafe fn restore_host_compute_state_if_dirty(
    cl: *mut ID3D12GraphicsCommandList,
    ops: &EmuClOps,
) {
    if cl.is_null() {
        return;
    }
    let Some(arc) = find_cl_state(cl as usize) else {
        return;
    };
    let Ok(mut s) = arc.lock() else {
        return;
    };
    if !s.compute_state_dirty {
        return;
    }
    let Some(set_cmp_rs) = ops.set_compute_rs else {
        // Cannot restore without the compute root signature setter: leave the
        // dirty flag so a later call with complete ops can still recover.
        return;
    };
    if trace_roots_enabled() {
        trace_roots_event(
            "restore_compute",
            &format!(
                "cl=0x{:x} cmp_rs=0x{:x} pso=0x{:x} pso_emu={} gfx_dirty={} pending={}",
                cl as usize,
                s.cmp.rs,
                s.pso,
                is_emu_pso(s.pso as *mut c_void),
                u8::from(s.graphics_state_dirty),
                s.pending_dispatches.len()
            ),
        );
    }
    // SAFETY: `cl` is live and `ops` are unhooked originals per caller contract.
    unsafe {
        if let Some(set_pso) = ops.set_pipeline_state {
            if s.pso != 0 && !is_emu_pso(s.pso as *mut c_void) {
                set_pso(cl, s.pso as *mut c_void);
            }
        }
        if s.cmp.rs != 0 {
            set_cmp_rs(cl, s.cmp.rs as *mut c_void);
            bind_root_args(cl, ops, &s.cmp, false, None);
        } else {
            set_cmp_rs(cl, ptr::null_mut());
        }
    }
    s.compute_state_dirty = false;
    s.emu_invalidate_all_bindings();
    if !s.graphics_state_dirty && !s.compute_state_dirty && s.pending_dispatches.is_empty() {
        set_emu_active(&mut s, false);
    }
}

/// Restores the host graphics pipeline state (PSO, root signature + bindings,
/// index buffer and primitive topology) when emulation left graphics state
/// dirty.
///
/// # Safety
/// `cl` must be null or a valid live `ID3D12GraphicsCommandList*` and `ops`
/// must hold unhooked originals.
// SAFETY: Caller guarantees `cl` is live and `ops` are unhooked originals.
pub unsafe fn restore_host_graphics_state_if_dirty(
    cl: *mut ID3D12GraphicsCommandList,
    ops: &EmuClOps,
) {
    if cl.is_null() {
        return;
    }
    let Some(arc) = find_cl_state(cl as usize) else {
        return;
    };
    let Ok(mut s) = arc.lock() else {
        return;
    };
    if !s.graphics_state_dirty {
        return;
    }
    let (Some(set_gfx_rs), Some(set_ib), Some(set_topo)) = (
        ops.set_graphics_rs,
        ops.ia_set_index_buffer,
        ops.ia_set_primitive_topology,
    ) else {
        return;
    };
    if trace_roots_enabled() {
        trace_roots_event(
            "restore_graphics",
            &format!(
                "cl=0x{:x} gfx_rs=0x{:x} pso=0x{:x} pso_emu={} topo={} has_ib={} cmp_dirty={} pending={}",
                cl as usize,
                s.gfx.rs,
                s.pso,
                is_emu_pso(s.pso as *mut c_void),
                s.topo,
                u8::from(s.has_ib),
                u8::from(s.compute_state_dirty),
                s.pending_dispatches.len()
            ),
        );
    }
    // SAFETY: `cl` is live and `ops` are unhooked originals per caller contract.
    unsafe {
        if let Some(set_pso) = ops.set_pipeline_state {
            if s.pso != 0 && !is_emu_pso(s.pso as *mut c_void) {
                set_pso(cl, s.pso as *mut c_void);
            }
        }
        if s.gfx.rs != 0 {
            set_gfx_rs(cl, s.gfx.rs as *mut c_void);
            bind_root_args(cl, ops, &s.gfx, true, None);
        } else {
            set_gfx_rs(cl, ptr::null_mut());
        }
        if s.has_ib {
            set_ib(cl, &s.ib);
        } else {
            set_ib(cl, ptr::null());
        }
        set_topo(cl, s.topo);
    }
    s.graphics_state_dirty = false;
    s.emu_invalidate_all_bindings();
    if !s.graphics_state_dirty && !s.compute_state_dirty && s.pending_dispatches.is_empty() {
        set_emu_active(&mut s, false);
    }
}

/// Prepares the command list for a host `SetComputeRootSignature` call when the
/// emulation left compute state dirty: restores only the host PSO (when it is
/// not an emulated stand-in), clears emulation tracking for the compute root
/// signature and drops `emu_active` when nothing else is dirty.
///
/// Must be called by the proxy **before** [`crate::track::on_cmd_set_root_signature`]
/// and before forwarding the new `SetComputeRootSignature`.
///
/// # Safety
/// `cl` must be null or a valid live `ID3D12GraphicsCommandList*` and `ops`
/// must hold unhooked originals.
// SAFETY: Caller guarantees `cl` is live and `ops` are unhooked originals.
pub unsafe fn prepare_new_compute_root_signature(
    cl: *mut ID3D12GraphicsCommandList,
    ops: &EmuClOps,
) {
    if cl.is_null() {
        return;
    }
    let Some(arc) = find_cl_state(cl as usize) else {
        return;
    };
    let Ok(mut s) = arc.lock() else {
        return;
    };
    if !s.compute_state_dirty {
        return;
    }
    if trace_roots_enabled() {
        trace_roots_event(
            "prepare_new_cs_rs",
            &format!(
                "cl=0x{:x} pso=0x{:x} pso_emu={} gfx_dirty={} pending={}",
                cl as usize,
                s.pso,
                is_emu_pso(s.pso as *mut c_void),
                u8::from(s.graphics_state_dirty),
                s.pending_dispatches.len()
            ),
        );
    }
    if let Some(set_pso) = ops.set_pipeline_state {
        if s.pso != 0 && !is_emu_pso(s.pso as *mut c_void) {
            // SAFETY: `cl` is live and `set_pso` is an unhooked original.
            unsafe { set_pso(cl, s.pso as *mut c_void) };
        }
    }
    s.compute_state_dirty = false;
    s.emu_invalidate_all_bindings();
    if !s.graphics_state_dirty && !s.compute_state_dirty && s.pending_dispatches.is_empty() {
        set_emu_active(&mut s, false);
    }
}

/// Prepares the command list for a host `SetGraphicsRootSignature` call when
/// the emulation left graphics state dirty: restores only the host PSO (when
/// not emulated), index buffer and primitive topology; the host is about to
/// bind a new graphics root signature so no old root bindings are replayed.
///
/// Must be called by the proxy **before** [`crate::track::on_cmd_set_root_signature`]
/// with `graphics = true` and before forwarding the new `SetGraphicsRootSignature`.
///
/// # Safety
/// `cl` must be null or a valid live `ID3D12GraphicsCommandList*` and `ops`
/// must hold unhooked originals.
// SAFETY: Caller guarantees `cl` is live and `ops` are unhooked originals.
pub unsafe fn prepare_new_graphics_root_signature(
    cl: *mut ID3D12GraphicsCommandList,
    ops: &EmuClOps,
) {
    if cl.is_null() {
        return;
    }
    let Some(arc) = find_cl_state(cl as usize) else {
        return;
    };
    let Ok(mut s) = arc.lock() else {
        return;
    };
    if !s.graphics_state_dirty {
        return;
    }
    let (Some(set_ib), Some(set_topo)) = (
        ops.ia_set_index_buffer,
        ops.ia_set_primitive_topology,
    ) else {
        return;
    };
    if trace_roots_enabled() {
        trace_roots_event(
            "prepare_new_gfx_rs",
            &format!(
                "cl=0x{:x} pso=0x{:x} pso_emu={} topo={} has_ib={} cmp_dirty={} pending={}",
                cl as usize,
                s.pso,
                is_emu_pso(s.pso as *mut c_void),
                s.topo,
                u8::from(s.has_ib),
                u8::from(s.compute_state_dirty),
                s.pending_dispatches.len()
            ),
        );
    }
    if let Some(set_pso) = ops.set_pipeline_state {
        if s.pso != 0 && !is_emu_pso(s.pso as *mut c_void) {
            // SAFETY: `cl` is live and `set_pso` is an unhooked original.
            unsafe { set_pso(cl, s.pso as *mut c_void) };
        }
    }
    // SAFETY: `cl` is live and the ops are unhooked originals.
    unsafe {
        if s.has_ib {
            set_ib(cl, &s.ib);
        } else {
            set_ib(cl, ptr::null());
        }
        set_topo(cl, s.topo);
    }
    s.graphics_state_dirty = false;
    s.emu_invalidate_all_bindings();
    if !s.graphics_state_dirty && !s.compute_state_dirty && s.pending_dispatches.is_empty() {
        set_emu_active(&mut s, false);
    }
}

fn cleanup_emu_cl_unsubmitted(cl: *mut c_void) {
    let Some(arc) = find_cl_state(cl as usize) else {
        return;
    };
    let Ok(mut s) = arc.lock() else {
        return;
    };
    s.emu_dirty_reset();
    s.prof_samples.clear();
    s.clear_pending_dispatches();
    let has_topo_rb = !s.topo_rb_slots.is_empty();
    let has_upload = !s.emu_upload_slots.is_empty();
    let has_scratch = s.emu_scratch_fast_slot != SCRATCH_NO_SLOT
        || !s.emu_scratch_fallback_bases.is_empty()
        || s.emu_scratch_as_owned
        || s.emu_scratch_has_owner;
    let has_topo_keys = !s.topo_created.is_empty() || !s.topo_used.is_empty();
    if has_topo_rb || has_upload || has_scratch || has_topo_keys {
        if let Some(slot) = find_emu_device(s.emu_device) {
            if let Ok(_rl) = slot.record_mu.lock() {
                if let Ok(mut d) = slot.inner.lock() {
                    let d = &mut *d;
                    if profile_gpu_enabled() {
                        if let Some(fence) = d.fence.as_ref() {
                            // SAFETY: `fence` is live.
                            let completed = unsafe {
                                ((*(*fence.as_ptr()).vtbl).get_completed_value)(fence.as_ptr())
                            };
                            let freq = d.profiler.freq;
                            // SAFETY: device `inner` lock is held.
                            unsafe { d.profiler.harvest(completed, freq) };
                        }
                    }
                    if has_topo_keys {
                        // A CL that created TopologyCache entries but was reset/
                        // destroyed without submission must not leave them
                        // cacheable: a later CL could hit them and draw with an
                        // IB/state that never reached the GPU. Force-retire
                        // created keys and cancel this CL's pending uses (one
                        // cancel per recorded use occurrence).
                        // Only the exact entry instances (ids) created/used
                        // by this CL are touched; a newer active entry with
                        // the same key created by another CL under a
                        // different id is never affected.
                        for (_, id) in &s.topo_created {
                            d.topo_cache.force_retire_id(*id, "cl_unsubmitted");
                            let n = s.topo_used_count(*id).max(1);
                            d.topo_cache.cancel_pending_use(*id, n);
                        }
                        for (_, id) in &s.topo_used {
                            if !s.topo_created_set.contains(id) {
                                let n = s.topo_used_count(*id).max(1);
                                d.topo_cache.cancel_pending_use(*id, n);
                            }
                        }
                        let completed_topo = d.completed_topo_fence();
                        d.topo_cache.drain_released(completed_topo);
                    }
                    if has_topo_rb {
                        // Readback slots reserved by this CL but never submitted:
                        // free only if the token still matches and not submitted.
                        for &(rb_slot, token) in &s.topo_rb_slots {
                            let _ = d
                                .topo_compactor
                                .rb_slots
                                .discard_unsubmitted(rb_slot, token);
                        }
                    }
                    if has_scratch {
                        // CL reset/destroyed without (or after) submission:
                        // release owners that were never submitted immediately;
                        // already-submitted owners stay until their fence drains.
                        release_scratch_owners_unsubmitted(d, s.id);
                        d.drain_scratch_owners();
                    }
                    if has_upload {
                        let mut unexecuted = false;
                        {
                            let u = &mut d.upload_ring;
                            for r in &s.emu_upload_slots {
                                if release_reserved_upload_slot(
                                    r.slot,
                                    r.reserva_id,
                                    &mut u.slot_pending,
                                    &mut u.slot_reserva_id,
                                ) {
                                    unexecuted = true;
                                }
                            }
                        }
                        if unexecuted {
                            if s.emu_touched_norm {
                                d.norm_state = d.committed_norm_state;
                            }
                            if s.emu_touched_draw_rec {
                                d.draw_rec_state = d.committed_draw_rec_state;
                            }
                        }
                    }
                }
            }
        } else if has_topo_keys {
            // No device slot (never reached one / already gone): nothing to
            // unlock in the store; lists are cleared by `emu_upload_reset`.
        }
    }
    s.emu_upload_reset();
}

pub fn on_cl_reset(cl: *mut c_void) {
    cleanup_emu_cl_unsubmitted(cl);
}

pub fn on_cl_destroyed(cl: *mut c_void) {
    cleanup_emu_cl_unsubmitted(cl);
    crate::track::on_cmd_destroyed(cl as usize);
}

/// Fail-safe cleanup for a TopologyCache submission whose dedicated fence
/// could not be sealed (Signal failure, missing dedicated fence, or
/// multi-queue disable): the command lists were still forwarded to the queue,
/// so GPU resources may be in use and cannot be dropped/recycled safely.
/// Seal every pending use and readback slot against an unreachable fence
/// (`u64::MAX`) so `pending_uses` never dangles and no retired value or
/// readback slot is ever reused/destroyed while the GPU may reference it.
fn fail_topo_submission(
    d: &mut EmuDevice,
    uses: &[(u64, u32)],
    slots: &[TopoRbHandle],
) {
    d.topo_cache.seal_submission(uses, u64::MAX);
    for h in slots {
        let _ = d
            .topo_compactor
            .rb_slots
            .mark_submitted(h.slot, h.token, u64::MAX);
    }
    let completed = d.completed_topo_fence();
    d.topo_cache.drain_released(completed);
}

/// Assigns the next upload/scratch submission fence value and seals all
/// per-CL metadata under the held device `inner` lock. Shared by the common
/// (below-cap) path and the post-pacing path so both behave identically.
#[allow(clippy::too_many_arguments)]
fn assign_submission_fence_locked(
    d: &mut EmuDevice,
    collected_slots: &[UploadSlotRef],
    collected_scratch_cls: &[(u64, u64)],
    touched_norm: Option<D3D12ResourceStates>,
    touched_draw_rec: Option<D3D12ResourceStates>,
    collected_prof: &mut [(u32, u32, u32, u32, bool)],
) -> (u64, *mut ID3D12Fence) {
    let disabled = d.multi_queue_disabled.load(Ordering::Acquire);
    let mut sv = 0u64;
    if !disabled {
        {
            let u = &mut d.upload_ring;
            u.fence_next = u.fence_next.wrapping_add(1).max(1);
            sv = u.fence_next;
            for r in collected_slots {
                assign_upload_slot_execution(
                    r.slot,
                    r.reserva_id,
                    sv,
                    &mut u.slot_pending,
                    &u.slot_reserva_id,
                );
            }
        }
        let mut sealed = 0u32;
        for &(cl_id, gen) in collected_scratch_cls {
            if sv != 0 {
                for o in &mut d.scratch_owners {
                    if scratch_owner_should_seal(o.owner_cl, o.gen, o.fence, cl_id, gen) {
                        o.fence = sv;
                        sealed = sealed.saturating_add(1);
                    }
                }
            }
        }
        d.scratch_submitted_owners = d
            .scratch_submitted_owners
            .saturating_add(sealed);
        if let Some(st) = touched_norm {
            d.committed_norm_state = st;
        }
        if let Some(st) = touched_draw_rec {
            d.committed_draw_rec_state = st;
        }
        if profile_gpu_enabled() && !collected_prof.is_empty() {
            let pending_sv = if sv != 0 { sv } else { 0 };
            if pending_sv != 0 {
                for &(ps, nx, ny, nz, fused) in collected_prof.iter() {
                    d.profiler
                        .pending
                        .push((ps, pending_sv, nx, ny, nz, fused));
                }
            }
        }
    }
    let fp = d
        .fence
        .as_ref()
        .map(|f| f.as_ptr())
        .unwrap_or(ptr::null_mut());
    (sv, fp)
}

/// Wraps `ID3D12CommandQueue::ExecuteCommandLists` to signal the upload ring fence,
/// seal TopologyCache per-entry uses on the dedicated topo fence, and enforce
/// single-queue fail-safe.
///
/// # Safety
/// Arguments match `ID3D12CommandQueue::ExecuteCommandLists`.
// SAFETY: Caller guarantees `queue`/`lists` satisfy the `ExecuteCommandLists` contract above.
pub unsafe fn handle_execute_command_lists(
    queue: *mut ID3D12CommandQueue,
    num_lists: u32,
    lists: *const *mut ID3D12CommandList,
    orig: PfnQueueExecuteCommandLists,
) {
    let mut collected_slots: Vec<UploadSlotRef> = Vec::new();
    let mut collected_prof: Vec<(u32, u32, u32, u32, bool)> = Vec::new();
    let mut collected_topo: Vec<TopoRbHandle> = Vec::new();
    let mut collected_topo_uses: Vec<(u64, u32)> = Vec::new();
    let mut collected_states: Vec<Arc<Mutex<ClState>>> = Vec::new();
    let mut collected_scratch_cls: Vec<(u64, u64)> = Vec::new();
    let mut touched_norm = None;
    let mut touched_draw_rec = None;
    let mut dev_slot: Option<&'static EmuDeviceSlot> = None;

    if !queue.is_null() && !lists.is_null() && num_lists > 0 {
        // SAFETY: Caller guarantees `lists` has `num_lists` readable entries.
        let list_slice = unsafe { core::slice::from_raw_parts(lists, num_lists as usize) };
        for &cl in list_slice {
            let Some(arc) = find_cl_state(cl as usize) else {
                continue;
            };
            let Ok(s) = arc.lock() else {
                continue;
            };
            let has_topo_keys = !s.topo_used.is_empty() || !s.topo_created.is_empty();
            let has_scratch = s.emu_scratch_fast_slot != SCRATCH_NO_SLOT
                || !s.emu_scratch_fallback_bases.is_empty()
                || s.emu_scratch_as_owned
                || s.emu_scratch_has_owner;
            if s.emu_upload_slots.is_empty()
                && s.topo_rb_slots.is_empty()
                && !has_topo_keys
                && !has_scratch
            {
                continue;
            }
            if dev_slot.is_none() {
                dev_slot = find_emu_device(s.emu_device);
            }
            if let Some(ds) = dev_slot {
                if let Ok(d) = ds.inner.lock() {
                    if s.emu_device != d.key {
                        continue;
                    }
                }
            }
            collected_slots.extend_from_slice(&s.emu_upload_slots);
            if !s.topo_rb_slots.is_empty() {
                collected_topo.reserve(s.topo_rb_slots.len());
                for &(slot, token) in &s.topo_rb_slots {
                    collected_topo.push(TopoRbHandle { slot, token });
                }
            }
            if has_topo_keys {
                collected_topo_uses.reserve(s.topo_used.len());
                for &(_key, id) in &s.topo_used {
                    let n = s.topo_used_count(id).max(1);
                    collected_topo_uses.push((id, n));
                }
            }
            if profile_gpu_enabled() && !s.prof_samples.is_empty() {
                collected_prof.extend_from_slice(&s.prof_samples);
            }
            if has_scratch {
                collected_scratch_cls.push((s.id, s.emu_scratch_gen));
            }
            if s.emu_touched_norm {
                touched_norm = Some(s.emu_norm_state_after);
            }
            if s.emu_touched_draw_rec {
                touched_draw_rec = Some(s.emu_draw_rec_state_after);
            }
            collected_states.push(Arc::clone(&arc));
        }
    }

    let Some(ds) = dev_slot else {
        // SAFETY: No emulated CLs in this batch; forward directly.
        unsafe { orig(queue, num_lists, lists) };
        return;
    };
    if collected_slots.is_empty()
        && collected_topo.is_empty()
        && collected_topo_uses.is_empty()
        && collected_scratch_cls.is_empty()
    {
        // SAFETY: No upload/topo/scratch state to track; forward directly.
        unsafe { orig(queue, num_lists, lists) };
        return;
    }

    let need_topo = !collected_topo.is_empty() || !collected_topo_uses.is_empty();
    // Serialize the whole submission sequence (fence assignment -> real
    // ExecuteCommandLists -> upload/topo Signal) so concurrent threads can
    // never complete a higher upload fence value before an earlier command
    // list has actually executed, which would let slots be recycled too early.
    let Ok(_submit_guard) = ds.submit_mu.lock() else {
        // SAFETY: Lock poisoned; still forward original execution.
        unsafe { orig(queue, num_lists, lists) };
        return;
    };

    // In-flight submission pacing (only emulated mesh-hybrid submissions that
    // passed the early-returns above, and only while multi-queue is enabled).
    // Below the cap this stays one inner-lock pass (single fence read) with no
    // event creation or SetEventOnCompletion. At the cap, `inner` is released
    // during the bounded wait and reacquired to assign/seal the new fence value.
    let mut pace_wait: Option<(u64, *mut ID3D12Fence, HANDLE)> = None;
    let mut assignment: Option<(u64, *mut ID3D12Fence)> = None;
    {
        let Ok(mut d) = ds.inner.lock() else {
            // SAFETY: Lock poisoned; still forward original execution.
            unsafe { orig(queue, num_lists, lists) };
            return;
        };
        let d = &mut *d;
        let mut disabled = d.multi_queue_disabled.load(Ordering::Acquire);
        if !disabled {
            let qaddr = queue as usize;
            match d
                .first_queue
                .compare_exchange(0, qaddr, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => {}
                Err(existing) if existing == qaddr => {}
                Err(_) => {
                    d.multi_queue_disabled.store(true, Ordering::Release);
                    disabled = true;
                }
            }
        }
        if !disabled {
            if let Some(f) = d.fence.as_ref() {
                let fptr = f.as_ptr();
                let fence_next = d.upload_ring.fence_next;
                // SAFETY: `f` is live and owned by `d`.
                let completed = unsafe { ((*(*fptr).vtbl).get_completed_value)(fptr) };
                let inflight = fence_next.saturating_sub(completed);
                let _ = MAX_OBSERVED_INFLIGHT.fetch_max(inflight, Ordering::Relaxed);
                let cap = crate::logic::max_inflight_submissions();
                if let Some(target) =
                    crate::logic::inflight_wait_target(fence_next, completed, cap)
                {
                    INFLIGHT_WAIT_COUNT.fetch_add(1, Ordering::Relaxed);
                    // SAFETY: `d` is locked; event is owned by `d`.
                    let ev = unsafe { ensure_pacing_event(d) };
                    pace_wait = Some((target, fptr, ev));
                }
            }
        }
        if pace_wait.is_none() {
            assignment = Some(assign_submission_fence_locked(
                d,
                &collected_slots,
                &collected_scratch_cls,
                touched_norm,
                touched_draw_rec,
                &mut collected_prof,
            ));
        }
    }
    if let Some((target, fptr, ev)) = pace_wait {
        let deadline = Instant::now() + Duration::from_millis(PACING_WAIT_BUDGET_MS);
        // SAFETY: `fptr` is live and owned by the device; `ev` is valid or null.
        let done = unsafe { wait_pacing_fence(fptr, ev, target, deadline) };
        if !done {
            log_pacing_warn(&format!(
                "emu: pacing MESH_HYBRID_MAX_INFLIGHT wait agotado/fallo target={target}; se continua fail-safe"
            ));
        }
        let Ok(mut d) = ds.inner.lock() else {
            // SAFETY: Lock poisoned; still forward original execution.
            unsafe { orig(queue, num_lists, lists) };
            return;
        };
        let d = &mut *d;
        assignment = Some(assign_submission_fence_locked(
            d,
            &collected_slots,
            &collected_scratch_cls,
            touched_norm,
            touched_draw_rec,
            &mut collected_prof,
        ));
    }
    let (signal_val, fence_ptr) = assignment.unwrap_or((0, ptr::null_mut()));

    // SAFETY: Execute the real command lists on the queue. `_submit_guard`
    // keeps concurrent submissions strictly ordered; `inner` is not held here
    // so a recording thread waiting on the fence can observe progress.
    unsafe { orig(queue, num_lists, lists) };
    if signal_val != 0 && !fence_ptr.is_null() {
        // SAFETY: `queue` and `fence_ptr` are valid live COM objects.
        unsafe {
            let shr = ((*(*queue).vtbl).signal)(queue, fence_ptr as *mut c_void, signal_val);
            if shr < 0 && capture_enabled() {
                capture_log(
                    "warn",
                    &format!(
                        "emu: Signal de fence upload fallo hr=0x{:08x} value={}",
                        shr as u32, signal_val
                    ),
                );
            }
        }
    }

    let mut clear_topo_lists = !need_topo;
    if need_topo {
        if let Ok(mut d) = ds.inner.lock() {
            let d = &mut *d;
            let fail_safe = d.multi_queue_disabled.load(Ordering::Acquire)
                || signal_val == 0
                || fence_ptr.is_null();
            if fail_safe {
                fail_topo_submission(d, &collected_topo_uses, &collected_topo);
                clear_topo_lists = true;
            } else if let Some(tf_ptr) = d
                .topo_fence
                .as_ref()
                .map(|f| f.as_ptr() as *mut c_void)
            {
                // Dedicated TopologyCache fence (monotonic, never 0).
                let prev = d.topo_fence_next.fetch_add(1, Ordering::AcqRel);
                let mut topo_val = prev.wrapping_add(1);
                if topo_val == 0 {
                    topo_val = d
                        .topo_fence_next
                        .fetch_add(1, Ordering::AcqRel)
                        .wrapping_add(1);
                }
                let thr = if queue.is_null() {
                    E_FAIL
                } else {
                    // SAFETY: `queue` and `tf_ptr` are valid live COM objects.
                    unsafe { ((*(*queue).vtbl).signal)(queue, tf_ptr, topo_val) }
                };
                if thr >= 0 {
                    d.topo_cache.seal_submission(&collected_topo_uses, topo_val);
                    for h in &collected_topo {
                        let _ = d
                            .topo_compactor
                            .rb_slots
                            .mark_submitted(h.slot, h.token, topo_val);
                    }
                    let completed = d.completed_topo_fence();
                    d.topo_cache.drain_released(completed);
                } else {
                    if capture_enabled() {
                        capture_log(
                            "warn",
                            &format!(
                                "emu: Signal de fence de TopologyCache fallo hr=0x{:08x}",
                                thr as u32
                            ),
                        );
                    }
                    fail_topo_submission(d, &collected_topo_uses, &collected_topo);
                }
                clear_topo_lists = true;
            } else {
                // No dedicated fence: fail-safe cancel/discard.
                fail_topo_submission(d, &collected_topo_uses, &collected_topo);
                clear_topo_lists = true;
            }
        }
    }

    drop(_submit_guard);
    if profile_gpu_enabled() && signal_val != 0 && !fence_ptr.is_null() {
        // Opt-in profiling only: wait for this submission so timestamps are printed
        // before short-lived benchmark harnesses exit.
        let f = fence_ptr;
        let deadline = Instant::now() + std::time::Duration::from_secs(2);
        loop {
            // SAFETY: `f` is live and owned by `EmuDevice`.
            let done = unsafe { ((*(*f).vtbl).get_completed_value)(f) };
            if done >= signal_val || Instant::now() >= deadline {
                break;
            }
            std::thread::yield_now();
        }
        if let Ok(mut d) = ds.inner.lock() {
            // SAFETY: `f` and `queue` are live.
            let done = unsafe { ((*(*f).vtbl).get_completed_value)(f) };
            let mut freq = d.profiler.freq;
            if freq == 0 && !queue.is_null() {
                // SAFETY: `queue` is live.
                let _ = unsafe { ((*(*queue).vtbl).get_timestamp_frequency)(queue, &mut freq) };
            }
            // SAFETY: `d` lock is held.
            unsafe { d.profiler.harvest(done, freq) };
        }
    }
    if clear_topo_lists {
        for arc in &collected_states {
            if let Ok(mut st) = arc.lock() {
                st.clear_topo_keys();
                st.topo_rb_slots.clear();
            }
        }
    }
}

// ---------------------------------------------------------------------------
// DispatchMesh emulation
// ---------------------------------------------------------------------------

/// Marks the emulation state for a pure Tier-0 Indexed `TopologyCache` HIT.
/// This path binds only graphics state (aux gfx RS, PSO, IB, topology, root
/// args) and never touches compute state, so `compute_state_dirty` must stay
/// false and compute host state must never be restored on its behalf.
#[inline]
fn mark_tier0_indexed_hit(s: &mut ClState) {
    set_emu_active(s, true);
    s.graphics_state_dirty = true;
}

/// Delta-binding plan for one Tier-0 Indexed hit chunk. Reusing the recorded
/// emulation bindings on consecutive hits keeps every toggle false (no gfx RS
/// re-bind between DispatchMesh calls without a real state change).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Tier0HitBindingPlan {
    need_gfx_rs: bool,
    need_args: bool,
    need_ib: bool,
    need_off: bool,
}

fn plan_tier0_hit_bindings(
    s: &ClState,
    gfx_rs: usize,
    ib_va: u64,
    ib_size: u32,
    ib_fmt: u32,
    off: [u32; 6],
) -> Tier0HitBindingPlan {
    let need_gfx_rs = !s.emu_active || s.emu_bound_gfx_rs != gfx_rs;
    let need_args = need_gfx_rs || s.emu_bound_args_ver != s.state_ver;
    let need_ib = !s.emu_active
        || s.emu_bound_scratch_va != ib_va
        || s.emu_bound_ib_size != ib_size
        || s.emu_bound_ib_fmt != ib_fmt;
    let need_off = need_gfx_rs || !s.emu_bound_off_valid || s.emu_bound_off != off;
    Tier0HitBindingPlan {
        need_gfx_rs,
        need_args,
        need_ib,
        need_off,
    }
}
// SAFETY: Caller guarantees `cl6` is a live `ID3D12GraphicsCommandList6*`.
unsafe fn get_device_from_cl(cl6: *mut ID3D12GraphicsCommandList6) -> *mut ID3D12Device {
    let mut raw: *mut c_void = ptr::null_mut();
    // SAFETY: `cl6` inherits `ID3D12DeviceChild` (slot 7 = `GetDevice`).
    let hr = unsafe {
        ((*(*cl6).vtbl).base.base.base.base.base.base.base.base.get_device)(
            cl6 as *mut c_void,
            &IID_ID3D12_DEVICE,
            &mut raw,
        )
    };
    if hr >= 0 {
        raw as *mut ID3D12Device
    } else {
        ptr::null_mut()
    }
}

/// Emulates `ID3D12GraphicsCommandList6::DispatchMesh`. Returns `true` if drawn.
///
/// # Safety
/// `self_` must be a live `ID3D12GraphicsCommandList6*` and `ops` must be unhooked originals.
// SAFETY: Caller guarantees `self_` is live and `ops` are unhooked originals.
pub unsafe fn handle_dispatch_mesh(
    self_: *mut ID3D12GraphicsCommandList6,
    x: u32,
    y: u32,
    z: u32,
    ops: &EmuClOps,
) -> bool {
    if self_.is_null() {
        return false;
    }
    let Some(cl_arc) = get_cl_state(self_ as usize) else {
        return false;
    };
    let Ok(mut s) = cl_arc.lock() else {
        return false;
    };
    let pso_cell = if s.emu_pso_cell != 0
        && s.emu_pso_key == s.pso
        && s.emu_pso_gen == pso_map_generation()
    {
        // SAFETY: cached pointer came from a leaked `'static Mutex<EmuPso>` and
        // the generation/key still match the global PSO registry.
        unsafe { &*(s.emu_pso_cell as *const Mutex<EmuPso>) }
    } else {
        let Some(c) = find_emu_pso(s.pso) else {
            return false;
        };
        s.emu_pso_key = s.pso;
        s.emu_pso_cell = c as *const Mutex<EmuPso> as usize;
        s.emu_pso_gen = pso_map_generation();
        c
    };
    let (
        Some(resource_barrier),
        Some(set_pso),
        Some(set_cmp_rs),
        Some(set_gfx_rs),
        Some(set_cmp_uav),
        Some(set_cmp_srv),
        Some(set_cmp_consts),
        Some(set_gfx_srv),
        Some(_set_gfx_consts),
        Some(set_ib),
        Some(set_topo),
        Some(dispatch),
        Some(draw_indexed),
        Some(exec_indirect),
        Some(copy_buf),
    ) = (
        ops.resource_barrier,
        ops.set_pipeline_state,
        ops.set_compute_rs,
        ops.set_graphics_rs,
        ops.set_compute_uav,
        ops.set_compute_srv,
        ops.set_compute_consts,
        ops.set_graphics_srv,
        ops.set_graphics_consts,
        ops.ia_set_index_buffer,
        ops.ia_set_primitive_topology,
        ops.dispatch,
        ops.draw_indexed_instanced,
        ops.execute_indirect,
        ops.copy_buffer_region,
    )
    else {
        return false;
    };

    let dev_ops = EmuDeviceOps {
        create_compute_pso: ops.create_compute_pso,
        create_gfx_pso: ops.create_gfx_pso,
        create_buffer: ops.create_buffer,
        create_root_signature: ops.create_root_signature,
        create_command_signature: ops.create_command_signature,
    };
    // Get device for scratch/upload ring (cached on ClState after first dispatch).
    let ds: &'static EmuDeviceSlot = if s.emu_device_slot != 0 {
        // SAFETY: `emu_device_slot` is a leaked `&'static EmuDeviceSlot` stored for this CL's device.
        unsafe { &*(s.emu_device_slot as *const EmuDeviceSlot) }
    } else {
        // SAFETY: `self_` is a live command list.
        let raw_dev = unsafe { get_device_from_cl(self_) };
        if raw_dev.is_null() {
            return false;
        }
        // SAFETY: Wrap `raw_dev` so it is released on drop.
        let dev_guard = unsafe { ComPtr::from_raw(raw_dev) }.unwrap();
        // SAFETY: `dev_guard` is live.
        let Some(slot) = (unsafe { get_or_create_emu_device(dev_guard.as_ptr(), &dev_ops) }) else {
            return false;
        };
        s.emu_device_slot = slot as *const EmuDeviceSlot as usize;
        slot
    };
    let Ok(_rec_guard) = ds.record_mu.lock() else {
        return false;
    };
    let Ok(mut d) = ds.inner.lock() else {
        return false;
    };
    if d.multi_queue_disabled.load(Ordering::Acquire) {
        return false;
    }
    // Associate the CL with its device before any path can reserve upload
    // slots or create TopologyCache state, so ExecuteCommandLists/cleanup can
    // always seal or release them (including the Tier-0 direct path).
    s.emu_device = d.key;

    let Ok(mut e) = pso_cell.lock() else {
        return false;
    };
    if e.rejected || s.gfx.rs != e.game_rs {
        return false;
    }
    if e.emu_uav < 0
        || e.emu_srv < 0
        || e.emu_args_gfx < 0
        || e.emu_args_compute < 0
        || e.emu_off_gfx < 0
        || e.emu_off_compute < 0
        || e.compute_rs.is_null()
        || e.gfx_rs.is_null()
    {
        return false;
    }
    if e.off_is_cbv && (ops.set_compute_cbv.is_none() || ops.set_graphics_cbv.is_none()) {
        return false;
    }
    if !e.gfx_cbv_shrink.is_empty() && ops.set_graphics_cbv.is_none() {
        return false;
    }

    let mut sel = evaluate_variant_selection(&s, &e);
    if (sel.choice != VariantChoice::Fast || !e.fast.available)
        && !e.fallback.available
        && e.deferred_fallback.is_some()
    {
        // SAFETY: `rec_guard` serializes device access.
        if unsafe { ensure_fallback_variant(&mut e, &dev_ops) } {
            sel = evaluate_variant_selection(&s, &e);
        }
    }

    // -----------------------------------------------------------------------
    // Tier-0 direct pull-VS path: single DrawInstanced, no compute/scratch.
    // Emitted before reserving upload slots or scratch ring space.
    // -----------------------------------------------------------------------
    if e.tier0.available
        && e.tier0.gfx.is_some()
        && !e.has_as
        && !e.is_line
        && tier0_enabled()
    {
        if let (Some(draw_instanced), Some(tier0_gfx)) = (ops.draw_instanced, e.tier0.gfx.as_ref())
        {
            let Some(draw_verts) = e.tier0.max_prims.checked_mul(3) else {
                return false;
            };
            if draw_verts == 0 {
                return false;
            }
            let (cx, cy, cz) = compute_chunk_dims(x, y, z, TIER0_MAX_GROUPS);
            if cx == 0 || cy == 0 || cz == 0 {
                return false;
            }
            let chunk_groups = u64::from(cx)
                .checked_mul(u64::from(cy))
                .and_then(|xy| xy.checked_mul(u64::from(cz)));
            if chunk_groups.is_none_or(|g| g == 0 || g > u64::from(u32::MAX)) {
                return false;
            }
            let cl = self_ as *mut ID3D12GraphicsCommandList;
            let tier0_ptr = tier0_gfx.as_ptr() as usize;
            let off_is_cbv = e.off_is_cbv;
            let mut slot_base = 0usize;
            let mut slots_ok = true;
            if off_is_cbv {
                let fx = u64::from(x).div_ceil(u64::from(cx));
                let fy = u64::from(y).div_ceil(u64::from(cy));
                let fz = u64::from(z).div_ceil(u64::from(cz));
                let total_chunks = fx.saturating_mul(fy).saturating_mul(fz);
                if total_chunks == 0 || total_chunks > u64::from(UPLOAD_SLOTS) {
                    slots_ok = false;
                } else {
                    slot_base = s.emu_upload_slots.len();
                    // SAFETY: device locks are held and `d.fence` is live if present.
                    let accepted = unsafe { reserve_upload_slots(&mut d, &mut s, total_chunks, ops) };
                    if accepted < total_chunks {
                        {
                            let u_mut = &mut d.upload_ring;
                            for r in &s.emu_upload_slots[slot_base..] {
                                let _ = release_reserved_upload_slot(
                                    r.slot,
                                    r.reserva_id,
                                    &mut u_mut.slot_pending,
                                    &mut u_mut.slot_reserva_id,
                                );
                            }
                        }
                        s.emu_upload_slots.truncate(slot_base);
                        slots_ok = false;
                    }
                }
            }
            if slots_ok {
            let mut emit_ok = true;
            let mut tier0_chunk_idx = 0usize;
            let mut tier0_shrink_vas: Option<Vec<(u32, u64)>> = None;
            let mut oz = 0u32;
            'tier0_outer: while oz < z {
                let mut oy = 0u32;
                while oy < y {
                    let mut ox = 0u32;
                    while ox < x {
                        let nx = cx.min(x - ox);
                        let ny = cy.min(y - oy);
                        let nz = cz.min(z - oz);
                        let Some(groups64) = u64::from(nx)
                            .checked_mul(u64::from(ny))
                            .and_then(|xy| xy.checked_mul(u64::from(nz)))
                        else {
                            emit_ok = false;
                            break 'tier0_outer;
                        };
                        if groups64 == 0 || groups64 > u64::from(u32::MAX) {
                            emit_ok = false;
                            break 'tier0_outer;
                        }
                        let groups = groups64 as u32;

                        if !s.pending_dispatches.is_empty() {
                            // SAFETY: `cl` is live and device locks are held.
                            unsafe { flush_pending_dispatches_locked(cl, &mut s, &mut d, ops) };
                        }

                        let need_rs_args = !s.emu_active
                            || s.emu_bound_gfx_rs != e.gfx_rs as usize
                            || s.emu_bound_args_ver != s.state_ver;
                        if need_rs_args
                            && !e.gfx_cbv_shrink.is_empty()
                            && tier0_shrink_vas.is_none()
                        {
                            let snap = s.gfx.clone();
                            // SAFETY: device locks are held and `ops` are unhooked originals.
                            match unsafe {
                                upload_shrink_cb_plan(
                                    &mut d,
                                    &mut s,
                                    ops,
                                    &snap,
                                    &e.gfx_param_map,
                                    &e.gfx_cbv_shrink,
                                )
                            } {
                                Some(v) => tier0_shrink_vas = Some(v),
                                None => {
                                    emit_ok = false;
                                    break 'tier0_outer;
                                }
                            }
                        }
                        let new_off = [ox, oy, oz, nx, ny, nz];
                        let mut off_va = 0u64;
                        if off_is_cbv {
                            let slot_id = s.emu_upload_slots[slot_base + tier0_chunk_idx].slot;
                            tier0_chunk_idx += 1;
                            // SAFETY: upload ring slot maps `UPLOAD_SLOT_U32S` u32s.
                            unsafe {
                                let base = upload_slot_ptr(&d, slot_id);
                                if !base.is_null() {
                                    for (j, v) in new_off.iter().enumerate() {
                                        *base.add(j) = *v;
                                    }
                                    let dims = base.add(UPLOAD_DIMS_U32_OFFSET);
                                    *dims.add(0) = nx;
                                    *dims.add(1) = ny;
                                    *dims.add(2) = nz;
                                    *dims.add(3) = 0;
                                    *dims.add(4) = pack_fast_udiv_magic(nx);
                                    *dims.add(5) = pack_fast_udiv_magic(ny);
                                    *dims.add(6) = 0;
                                    *dims.add(7) = 0;
                                }
                            }
                            off_va = upload_slot_va(&d, slot_id);
                        }
                        set_emu_active(&mut s, true);
                        // Tier-0 pull-VS only touches graphics state: no compute
                        // root signature/bindings or CS are used.
                        s.graphics_state_dirty = true;
                        // SAFETY: `cl` is live and all `ops` are unhooked originals.
                        unsafe {
                            if need_rs_args {
                                set_gfx_rs(cl, e.gfx_rs as *mut c_void);
                                trace_rs_event(cl, "emu_gfx_rs", true, e.gfx_rs as *mut c_void);
                                let mut last_args = core::mem::take(&mut s.emu_bound_gfx_args);
                                bind_gfx_root_args_shrink_tracked(
                                    cl,
                                    ops,
                                    &s.gfx,
                                    &e.gfx_param_map,
                                    &e.gfx_cbv_shrink,
                                    tier0_shrink_vas.as_deref().unwrap_or(&[]),
                                    &mut last_args,
                                );
                                s.emu_bound_gfx_args = last_args;
                                s.emu_bound_gfx_rs = e.gfx_rs as usize;
                                s.emu_bound_args_ver = s.state_ver;
                                s.emu_bound_off_valid = false;
                            }
                            if !s.emu_bound_topo_tri {
                                set_topo(cl, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
                                s.emu_bound_topo_tri = true;
                            }
                            if s.emu_bound_gfx_pso != tier0_ptr {
                                set_pso(cl, tier0_gfx.as_ptr() as *mut c_void);
                                s.emu_bound_gfx_pso = tier0_ptr;
                            }
                            if !s.emu_bound_off_valid || s.emu_bound_off != new_off {
                                let _ = bind_graphics_off(
                                    cl,
                                    ops,
                                    e.emu_off_gfx as u32,
                                    &new_off,
                                    off_va,
                                    off_is_cbv,
                                );
                                s.emu_bound_off_valid = true;
                                s.emu_bound_off = new_off;
                            }
                            // Tier-0 does not touch scratch/SRV/IB state.
                            s.emu_bound_scratch_va = 0;
                            s.emu_bound_ib_size = 0;
                            s.emu_bound_ib_fmt = 0;
                            draw_instanced(cl, draw_verts, groups, 0, 0);
                        }
                        ox += cx;
                    }
                    oy += cy;
                }
                oz += cz;
            }
            if !emit_ok {
                return false;
            }
            if capture_enabled() {
                capture_log(
                    "info",
                    "DispatchMesh emulado variant=TIER0 has_as=false is_line=false fused=0 tier0=1",
                );
            }
            return true;
            } // slots_ok
        }
    }

    // -----------------------------------------------------------------------
    // Tier-0 Indexed (`TopologyCache`): persistent compacted R16_UINT IB in VRAM.
    // On HIT: zero CS, zero barriers, zero upload ring slot; dirty-tracked
    // `DrawIndexedInstanced(live_count, 1, 0, 0, 0)`.
    // On MISS (Frame 1): run FAST CS (+ deterministic 3-pass compactor when
    // `const_prim_count != max_prims`) into a persistent DEFAULT buffer.
    // -----------------------------------------------------------------------
    if sel.choice == VariantChoice::Fast
        && e.fast.available
        && !e.has_as
        && !e.is_line
        && !e.fast.compacted
        && e.fast.index_r16
        && e.fast.max_groups > 0
        && e.fast.max_prims > 0
        && topo_cache_enabled()
        && s.enhanced_barriers_seen
    {
        log_topo_skipped_enhanced_barriers();
    }
    if sel.choice == VariantChoice::Fast
        && e.fast.available
        && !e.has_as
        && !e.is_line
        && !e.fast.compacted
        && e.fast.index_r16
        && e.fast.max_groups > 0
        && e.fast.max_prims > 0
        && topo_cache_enabled()
        && !s.enhanced_barriers_seen
    {
        if e.topo_deps.is_none() {
            let deps = if let Some(ms_bytes) = e.ms_dxbc_for_topo.take() {
                match mh_dxil::analyze_static_topology_eligibility_from_dxbc(&ms_bytes) {
                    Ok(info) => resolve_topo_deps(&info, &e.rs_params),
                    Err(_) => TopoDeps::default(),
                }
            } else {
                TopoDeps::default()
            };
            e.topo_deps = Some(deps);
        }
        if let Some(ref deps) = e.topo_deps {
            if deps.eligible {
                let pso_key = if e.mesh_group_id != 0 {
                    e.mesh_group_id
                } else {
                    e.layout_hash
                };
                // Dynamic-PSO detector: after repeated all-miss dispatches
                // with varying topology signatures, bypass TopologyCache
                // completely (no build_key/is_upload_va/plan/contains_active/
                // compactor/alloc) and fall through to the generic FAST path.
                let deps_key_opt = if d.topo_cache.topo_dynamic_should_skip(pso_key) {
                    note_topo_dynamic_skip();
                    None
                } else {
                    let scratch = &mut d.topo_tracked_vas_scratch;
                    build_topo_deps_key_into(deps, &s.gfx, is_upload_heap_va, scratch)
                };
                if let Some(deps_hash) = deps_key_opt {
                    let (Some(v_cs), Some(v_gfx)) = (e.fast.cs.as_ref(), e.fast.gfx.as_ref()) else {
                        return false;
                    };
                    let (cx, cy, cz) = compute_chunk_dims(x, y, z, e.fast.max_groups);
                    if cx > 0 && cy > 0 && cz > 0 {
                        // Drain retired entries whose per-entry last-use fence
                        // completed and sync global invalidations.
                        d.refresh_topo_retire();
                        // Strict VRAM admission gate with a zero-cost 100%-hit
                        // fast path:
                        // - Phase 1 checks whether every chunk is an active,
                        //   table-independent entry. If so, no `plan_topo_miss`,
                        //   `required_bytes` or `can_admit_batch` runs here; each
                        //   chunk is planned once in the emission loop below.
                        // - Phase 2 (only when a miss/stale table dep is
                        //   possible) sums new bytes only for chunks that will
                        //   allocate (inactive or table-dependent active); stable
                        //   active hits allocate nothing and only count as
                        //   `touched` so the batch cannot evict them. Plans for
                        //   non-stable chunks are cached and reused by emission
                        //   so `plan_topo_miss` runs at most once per chunk.
                        // If active+pending cannot admit the batch within the
                        // TopologyCache budget (pending never reclaimable, only
                        // completed non-touched entries evictable), fall back to
                        // the non-cached dynamic FAST path instead of retaining
                        // an over-budget value via `hold_retired`.
                        let need_compact = !deps.no_degenerates;
                        let mut all_stable_hits = true;
                        let mut bz = 0u32;
                        'hit_probe: while bz < z && all_stable_hits {
                            let mut by = 0u32;
                            while by < y && all_stable_hits {
                                let mut bx = 0u32;
                                while bx < x {
                                    let bnx = cx.min(x - bx);
                                    let bny = cy.min(y - by);
                                    let bnz = cz.min(z - bz);
                                    let bkey = TopologyCacheKey {
                                        pso_key,
                                        ox: bx,
                                        oy: by,
                                        oz: bz,
                                        nx: bnx,
                                        ny: bny,
                                        nz: bnz,
                                        deps_hash,
                                    };
                                    if !d.topo_cache.active_is_table_independent(&bkey) {
                                        all_stable_hits = false;
                                        break 'hit_probe;
                                    }
                                    bx += cx;
                                }
                                by += cy;
                            }
                            bz += cz;
                        }
                        let mut pre_plans: Vec<Option<TopoMissPlan>> = Vec::new();
                        let mut pre_any_active = false;
                        let mut budget_plan_ok = true;
                        let mut required_bytes = 0u64;
                        let budget_ok = if all_stable_hits {
                            true
                        } else {
                            let fx = u64::from(x).div_ceil(u64::from(cx));
                            let fy = u64::from(y).div_ceil(u64::from(cy));
                            let fz = u64::from(z).div_ceil(u64::from(cz));
                            let total_chunks =
                                fx.saturating_mul(fy).saturating_mul(fz);
                            if total_chunks > MAX_TOPO_BATCH_CHUNKS {
                                // Bounded early reject: never resize per-chunk
                                // plan storage from unbounded dispatch dims
                                // before the FAST dynamic fallback handles it.
                                budget_plan_ok = false;
                                false
                            } else {
                                pre_plans.resize(total_chunks as usize, None);
                                let mut touched: Vec<TopologyCacheKey> = Vec::new();
                                let mut chunk_i = 0usize;
                                let mut pbz = 0u32;
                                'budget_plan: while pbz < z {
                                    let mut pby = 0u32;
                                    while pby < y {
                                        let mut pbx = 0u32;
                                        while pbx < x {
                                            let bnx = cx.min(x - pbx);
                                            let bny = cy.min(y - pby);
                                            let bnz = cz.min(z - pbz);
                                            let bkey = TopologyCacheKey {
                                                pso_key,
                                                ox: pbx,
                                                oy: pby,
                                                oz: pbz,
                                                nx: bnx,
                                                ny: bny,
                                                nz: bnz,
                                                deps_hash,
                                            };
                                            if let Some(has_table) =
                                                d.topo_cache.active_has_table_dep(&bkey)
                                            {
                                                pre_any_active = true;
                                                touched.push(bkey);
                                                if !has_table {
                                                    // Stable hit: no new resources;
                                                    // planned once during emission.
                                                    chunk_i += 1;
                                                    pbx += cx;
                                                    continue;
                                                }
                                            }
                                            d.topo_plan_calls =
                                                d.topo_plan_calls.saturating_add(1);
                                            let Some(bplan) = plan_topo_miss(
                                                bnx,
                                                bny,
                                                bnz,
                                                e.fast.max_prims,
                                                deps.max_verts,
                                                e.fast.max_groups,
                                                e.fast.index_r16,
                                                need_compact,
                                            ) else {
                                                budget_plan_ok = false;
                                                break 'budget_plan;
                                            };
                                            required_bytes = required_bytes.saturating_add(
                                                bplan.alloc_bytes.saturating_add(256),
                                            );
                                            if let Some(slot) = pre_plans.get_mut(chunk_i) {
                                                *slot = Some(bplan);
                                            }
                                            chunk_i += 1;
                                            pbx += cx;
                                        }
                                        pby += cy;
                                    }
                                    pbz += cz;
                                }
                                if !budget_plan_ok {
                                    false
                                } else {
                                    d.topo_can_admit_calls =
                                        d.topo_can_admit_calls.saturating_add(1);
                                    d.topo_cache.can_admit_batch(&touched, required_bytes)
                                }
                            }
                        };
                        if !budget_plan_ok {
                            capture_log(
                                "warn",
                                &format!(
                                    "emu: TopologyCache omitido (limites/plan invalido nx={x} ny={y} nz={z} max_prims={} max_verts={} max_groups={}); fallback a FAST dinamico",
                                    e.fast.max_prims, deps.max_verts, e.fast.max_groups
                                ),
                            );
                        } else if !budget_ok && capture_enabled() {
                            capture_log(
                                "warn",
                                &format!(
                                    "emu: TopologyCache sin presupuesto VRAM (requiere={required_bytes}, activo+pendiente={}); fallback a FAST dinamico",
                                    d.topo_cache.total_bytes()
                                ),
                            );
                        }
                        if budget_ok {
                        let cl = self_ as *mut ID3D12GraphicsCommandList;
                        let draw_sig_ptr = d
                            .draw_indexed_sig
                            .as_ref()
                            .map(|p| p.as_ptr() as *mut c_void)
                            .unwrap_or(ptr::null_mut());
                        let v_gfx_ptr = v_gfx.as_ptr() as usize;
                        let v_cs_ptr = v_cs.as_ptr() as usize;
                        let mut handled_all = true;
                        let mut emitted_any = false;
                        let mut any_hit = false;
                        let mut chunk_i = 0usize;
                        let mut oz = 0u32;
                        'topo_outer: while oz < z {
                            let mut oy = 0u32;
                            while oy < y {
                                let mut ox = 0u32;
                                while ox < x {
                                    let nx = cx.min(x - ox);
                                    let ny = cy.min(y - oy);
                                    let nz = cz.min(z - oz);
                                    let plan = if let Some(p) =
                                        pre_plans.get(chunk_i).and_then(|p| *p)
                                    {
                                        p
                                    } else {
                                        d.topo_plan_calls =
                                            d.topo_plan_calls.saturating_add(1);
                                        let Some(p) = plan_topo_miss(
                                            nx,
                                            ny,
                                            nz,
                                            e.fast.max_prims,
                                            deps.max_verts,
                                            e.fast.max_groups,
                                            e.fast.index_r16,
                                            need_compact,
                                        ) else {
                                            capture_log(
                                                "warn",
                                                &format!(
                                                    "emu: TopologyCache omitido (limites/plan invalido nx={nx} ny={ny} nz={nz} max_prims={} max_verts={} max_groups={}); fallback a FAST dinamico",
                                                    e.fast.max_prims, deps.max_verts, e.fast.max_groups
                                                ),
                                            );
                                            handled_all = false;
                                            break 'topo_outer;
                                        };
                                        p
                                    };
                                    chunk_i += 1;
                                    let max_indices64 = plan.max_indices;
                                    let key = TopologyCacheKey {
                                        pso_key,
                                        ox,
                                        oy,
                                        oz,
                                        nx,
                                        ny,
                                        nz,
                                        deps_hash,
                                    };
                                    let is_hit = {
                                        let dm = &mut *d;
                                        if let Some((entry_id, entry)) =
                                            dm.topo_cache.get_mut_with_id(&key)
                                        {
                                            // Async promotion (never blocks): only if the
                                            // slot was submitted and its dedicated fence completed.
                                            if entry.resolved_index_count.is_none()
                                                && entry.pending_rb.is_some()
                                            {
                                                let completed_topo_fv = dm
                                                    .topo_fence
                                                    .as_ref()
                                                    // SAFETY: `topo_fence` is live.
                                                    .map(|f| unsafe {
                                                        ((*(*f.as_ptr()).vtbl).get_completed_value)(
                                                            f.as_ptr(),
                                                        )
                                                    })
                                                    .unwrap_or(0);
                                                let count_slice: &[u32] =
                                                    if dm.topo_compactor.count_rb_ptr.is_null() {
                                                        &[]
                                                    } else {
                                                        // SAFETY: `count_rb_ptr` points to the
                                                        // persistently mapped READBACK buffer
                                                        // with COMPACT_MAX_COUNT_SLOTS u32 slots.
                                                        unsafe {
                                                            core::slice::from_raw_parts(
                                                                dm.topo_compactor.count_rb_ptr,
                                                                COMPACT_MAX_COUNT_SLOTS as usize,
                                                            )
                                                        }
                                                    };
                                                let (promoted, stale) = try_promote_pending_rb(
                                                    entry,
                                                    &mut dm.topo_compactor.rb_slots,
                                                    count_slice,
                                                    completed_topo_fv,
                                                );
                                                if !promoted && stale {
                                                    capture_log(
                                                        "warn",
                                                        "emu: TopologyCache pendingRb obsoleto (slot reciclado/reset); se usa conteo sin compactar",
                                                    );
                                                }
                                            }
                                            let valid_entry = !entry.ib_res.as_ptr().is_null()
                                                && entry.ib_va != 0
                                                && entry.dims_va != 0
                                                && entry.off_va != 0
                                                && entry.ib_size_bytes != 0
                                                && entry.ib_fmt == DXGI_FORMAT_R16_UINT;
                                            if valid_entry {
                                                Some((
                                                    entry_id,
                                                    entry.ib_res.as_ptr() as *mut c_void,
                                                    entry.ib_va,
                                                    entry.ib_size_bytes,
                                                    entry.ib_fmt,
                                                    entry.args_offset,
                                                    entry.dims_va,
                                                    entry.off_va,
                                                    entry.resolved_index_count,
                                                ))
                                            } else {
                                                None
                                            }
                                        } else {
                                            None
                                        }
                                    };
                                    let is_hit = if let Some((
                                        hit_entry_id,
                                        _ib_res_ptr,
                                        ib_va,
                                        ib_size,
                                        ib_fmt,
                                        _args_off,
                                        dims_va,
                                        off_va,
                                        resolved,
                                    )) = is_hit
                                    {
                                        any_hit = true;
                                        if !s.pending_dispatches.is_empty() {
                                            // SAFETY: `cl` is live and device locks are held.
                                            unsafe {
                                                flush_pending_dispatches_locked(
                                                    cl, &mut s, &mut d, ops,
                                                )
                                            };
                                        }
                                        let off = [ox, oy, oz, nx, ny, nz];
                                        let bind_plan = plan_tier0_hit_bindings(
                                            &s,
                                            e.gfx_rs as usize,
                                            ib_va,
                                            ib_size,
                                            ib_fmt,
                                            off,
                                        );
                                        let Tier0HitBindingPlan {
                                            need_gfx_rs,
                                            need_args,
                                            need_ib,
                                            need_off,
                                        } = bind_plan;
                                        let shrink_vas = if need_args
                                            && !e.gfx_cbv_shrink.is_empty()
                                        {
                                            let snap = s.gfx.clone();
                                            // SAFETY: device locks are held and `ops` are unhooked originals.
                                            match unsafe {
                                                upload_shrink_cb_plan(
                                                    &mut d,
                                                    &mut s,
                                                    ops,
                                                    &snap,
                                                    &e.gfx_param_map,
                                                    &e.gfx_cbv_shrink,
                                                )
                                            } {
                                                Some(v) => v,
                                                None => {
                                                    // No upload slot for the CBV-shrunk root
                                                    // params: do not omit the draw, fall back
                                                    // to the dynamic FAST path.
                                                    handled_all = false;
                                                    break 'topo_outer;
                                                }
                                            }
                                        } else {
                                            Vec::new()
                                        };
                                        mark_tier0_indexed_hit(&mut s);
                                        let mut last_gfx_args =
                                            core::mem::take(&mut s.emu_bound_gfx_args);
                                        // SAFETY: `cl` is live; `ops` are unhooked originals; `entry.ib_res` is in INDEX_BUFFER state.
                                        unsafe {
                                            if need_gfx_rs {
                                                set_gfx_rs(cl, e.gfx_rs as *mut c_void);
                                                trace_rs_event(cl, "emu_gfx_rs", true, e.gfx_rs as *mut c_void);
                                                s.emu_bound_gfx_rs = e.gfx_rs as usize;
                                                set_gfx_srv(cl, e.emu_args_gfx as u32, dims_va);
                                                last_gfx_args.clear();
                                            } else if need_off {
                                                set_gfx_srv(cl, e.emu_args_gfx as u32, dims_va);
                                            }
                                            if need_args {
                                                bind_gfx_root_args_shrink_tracked(
                                                    cl,
                                                    ops,
                                                    &s.gfx,
                                                    &e.gfx_param_map,
                                                    &e.gfx_cbv_shrink,
                                                    &shrink_vas,
                                                    &mut last_gfx_args,
                                                );
                                                s.emu_bound_args_ver = s.state_ver;
                                            }
                                            if !s.emu_bound_topo_tri {
                                                set_topo(cl, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
                                                s.emu_bound_topo_tri = true;
                                            }
                                            if s.emu_bound_gfx_pso != v_gfx_ptr {
                                                set_pso(cl, v_gfx_ptr as *mut c_void);
                                                s.emu_bound_gfx_pso = v_gfx_ptr;
                                            }
                                            if need_ib {
                                                let ibv = D3D12IndexBufferView {
                                                    buffer_location: ib_va,
                                                    size_in_bytes: ib_size,
                                                    format: ib_fmt,
                                                };
                                                set_ib(cl, &ibv);
                                                s.emu_bound_scratch_va = ib_va;
                                                s.emu_bound_ib_size = ib_size;
                                                s.emu_bound_ib_fmt = ib_fmt;
                                            }
                                            if need_off {
                                                let _ = bind_graphics_off(
                                                    cl,
                                                    ops,
                                                    e.emu_off_gfx as u32,
                                                    &off,
                                                    off_va,
                                                    e.off_is_cbv,
                                                );
                                                s.emu_bound_off_valid = true;
                                                s.emu_bound_off = off;
                                            }
                                            // Use direct DrawIndexedInstanced even while async `live_cnt`
                                            // readback is in flight: `cs_count` zero-clears `[0..max_indices)`,
                                            // so tail slots `[live_cnt..max_indices)` are (0,0,0) degenerates.
                                            // This avoids `ExecuteIndirect(1)` command-processor stalls.
                                            let max_idx_u32 = plan.max_indices as u32;
                                            let (draw_cnt, clamped) =
                                                sanitize_resolved_index_count(resolved, max_idx_u32);
                                            if clamped {
                                                log_topo_resolved_clamped(
                                                    resolved.unwrap_or(0),
                                                    max_idx_u32,
                                                );
                                            }
                                            draw_indexed(cl, draw_cnt, 1, 0, 0, 0);
                                            emitted_any = true;
                                        }
                                        s.emu_bound_gfx_args = last_gfx_args;
                                        s.note_topo_used(key, hit_entry_id);
                                        d.topo_cache.mark_used(hit_entry_id);
                                        // Ensure ExecuteCommandLists can locate
                                        // this CL's device even on pure hits
                                        // (no upload slots / no miss).
                                        s.emu_device = d.key;
                                        if capture_enabled() {
                                            let seq = TOPO_CACHE_SEQ
                                                .fetch_add(1, Ordering::Relaxed)
                                                .wrapping_add(1);
                                            capture_log(
                                                "info",
                                                &format!(
                                                    "DispatchMesh emulado variant=FAST topo_cache=hit compact={} count={:?} seq={}",
                                                    !deps.no_degenerates, resolved, seq
                                                ),
                                            );
                                        }
                                        true
                                    } else {
                                        false
                                    };

                                    if !is_hit {
                                        // Cache MISS (Frame 1): build persistent IB + 32 B dims buffer.
                                        let Some(create_buf) = ops.create_buffer else {
                                            handled_all = false;
                                            break 'topo_outer;
                                        };
                                        // SAFETY: `ds.inner` lock guards `d`, and `ops` are the unhooked originals.
                                        if need_compact && !unsafe { ensure_topo_compactor(&mut d, ops) } {
                                            handled_all = false;
                                            break 'topo_outer;
                                        }
                                        if need_compact && (d.scratch.is_none() || draw_sig_ptr.is_null()) {
                                            handled_all = false;
                                            break 'topo_outer;
                                        }
                                        let idx_bytes_aligned = plan.idx_bytes_aligned;
                                        let args_off = plan.args_off;
                                        let num_blocks = plan.num_blocks;
                                        let blocks_off = plan.blocks_off;
                                        let alloc_bytes = plan.alloc_bytes;
                                        let max_prims64 = plan.max_prims_total;
                                        let mut raw_ib: *mut ID3D12Resource = ptr::null_mut();
                                        // SAFETY: `d.dev` is live; `create_buf` is unhooked original.
                                        let hr_ib = unsafe {
                                            create_buf(
                                                d.dev.as_ptr(),
                                                D3D12_HEAP_TYPE_DEFAULT,
                                                alloc_bytes,
                                                D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                                                D3D12_RESOURCE_STATE_COMMON,
                                                &mut raw_ib,
                                            )
                                        };
                                        if hr_ib < 0 || raw_ib.is_null() {
                                            handled_all = false;
                                            break 'topo_outer;
                                        }
                                        // SAFETY: Newly created COM buffer owned by `ComPtr`.
                                        let ib_res = unsafe { ComPtr::from_raw(raw_ib) }.unwrap();
                                        // SAFETY: Valid buffer resource.
                                        let ib_va = unsafe {
                                            ((*(*ib_res.as_ptr()).vtbl).get_gpu_virtual_address)(
                                                ib_res.as_ptr(),
                                            )
                                        };
                                        if ib_va == 0 {
                                            handled_all = false;
                                            break 'topo_outer;
                                        }
                                        // 256-byte UPLOAD buffer: off `[ox,oy,oz,nx,ny,nz]` at +0
                                        // (compact-mode CBV) and dims at +128.
                                        let mut raw_dims: *mut ID3D12Resource = ptr::null_mut();
                                        // SAFETY: `d.dev` is live.
                                        let hr_dm = unsafe {
                                            create_buf(
                                                d.dev.as_ptr(),
                                                D3D12_HEAP_TYPE_UPLOAD,
                                                256,
                                                D3D12_RESOURCE_FLAG_NONE,
                                                D3D12_RESOURCE_STATE_GENERIC_READ,
                                                &mut raw_dims,
                                            )
                                        };
                                        if hr_dm < 0 || raw_dims.is_null() {
                                            handled_all = false;
                                            break 'topo_outer;
                                        }
                                        // SAFETY: Newly created COM upload buffer.
                                        let dims_res = unsafe { ComPtr::from_raw(raw_dims) }.unwrap();
                                        let mut mapped: *mut c_void = ptr::null_mut();
                                        let zr = D3D12Range { begin: 0, end: 0 };
                                        // SAFETY: `dims_res` is a live UPLOAD buffer of 256 B.
                                        let hr_m = unsafe {
                                            ((*(*dims_res.as_ptr()).vtbl).map)(
                                                dims_res.as_ptr(),
                                                0,
                                                &zr,
                                                &mut mapped,
                                            )
                                        };
                                        if hr_m < 0 || mapped.is_null() {
                                            handled_all = false;
                                            break 'topo_outer;
                                        }
                                        let off = [ox, oy, oz, nx, ny, nz];
                                        // SAFETY: `mapped` holds 256 writable bytes (64 u32s).
                                        unsafe {
                                            let p = mapped as *mut u32;
                                            for (j, v) in off.iter().enumerate() {
                                                *p.add(j) = *v;
                                            }
                                            let dims = p.add(UPLOAD_DIMS_U32_OFFSET);
                                            *dims.add(0) = nx;
                                            *dims.add(1) = ny;
                                            *dims.add(2) = nz;
                                            *dims.add(3) = 0;
                                            *dims.add(4) = pack_fast_udiv_magic(nx);
                                            *dims.add(5) = pack_fast_udiv_magic(ny);
                                            *dims.add(6) = 0;
                                            *dims.add(7) = 0;
                                            ((*(*dims_res.as_ptr()).vtbl).unmap)(
                                                dims_res.as_ptr(),
                                                0,
                                                ptr::null(),
                                            );
                                        }
                                        // SAFETY: Valid buffer resource.
                                        let base_va = unsafe {
                                            ((*(*dims_res.as_ptr()).vtbl).get_gpu_virtual_address)(
                                                dims_res.as_ptr(),
                                            )
                                        };
                                        if base_va == 0 {
                                            handled_all = false;
                                            break 'topo_outer;
                                        }
                                        let dims_va = base_va + UPLOAD_DIMS_OFFSET;
                                        let off_va = base_va;

                                        if !s.pending_dispatches.is_empty() {
                                            // SAFETY: `cl` is live and device locks are held.
                                            unsafe {
                                                flush_pending_dispatches_locked(
                                                    cl, &mut s, &mut d, ops,
                                                )
                                            };
                                        }
                                        s.emu_device = d.key;
                                        let ib_res_ptr = ib_res.as_ptr() as *mut c_void;
                                        let mut resolved_cnt: Option<u32> = None;
                                        let mut pending_rb: Option<TopoRbHandle> = None;
                                        let scratch_base_off_miss = if need_compact {
                                            let used_idx_miss = (plan
                                                .max_indices
                                                .saturating_mul(2)
                                                .saturating_add(255))
                                                & !255;
                                            // SAFETY: device locks are held.
                                            let Some(alloc) = (unsafe {
                                                alloc_cl_scratch_item(
                                                    &mut d,
                                                    &mut s,
                                                    true,
                                                    used_idx_miss.max(256),
                                                    u64::from(e.fast.idx_region),
                                                    0,
                                                    e.fast.compacted,
                                                    u64::from(e.fast.vertex_bytes),
                                                )
                                            }) else {
                                                handled_all = false;
                                                break 'topo_outer;
                                            };
                                            alloc.base_offset
                                        } else {
                                            0
                                        };
                                        let shrink_vas_miss = if !e.gfx_cbv_shrink.is_empty() {
                                            let snap = s.gfx.clone();
                                            // SAFETY: device locks are held and `ops` are unhooked originals.
                                            match unsafe {
                                                upload_shrink_cb_plan(
                                                    &mut d,
                                                    &mut s,
                                                    ops,
                                                    &snap,
                                                    &e.gfx_param_map,
                                                    &e.gfx_cbv_shrink,
                                                )
                                            } {
                                                Some(v) => v,
                                                None => {
                                                    handled_all = false;
                                                    break 'topo_outer;
                                                }
                                            }
                                        } else {
                                            Vec::new()
                                        };
                                        set_emu_active(&mut s, true);
                                        s.compute_state_dirty = true;
                                        s.graphics_state_dirty = true;

                                        // SAFETY: `cl` is live; `ops` are unhooked originals; the
                                        // freshly created `ib_res` starts in COMMON and is
                                        // transitioned to UNORDERED_ACCESS before any UAV use.
                                        unsafe {
                                            let tb_ib_init = make_transition(
                                                ib_res_ptr,
                                                D3D12_RESOURCE_STATE_COMMON,
                                                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                                            );
                                            resource_barrier(cl, 1, &tb_ib_init);
                                            set_cmp_rs(cl, e.compute_rs as *mut c_void);
                                            trace_rs_event(cl, "emu_cs_rs", false, e.compute_rs as *mut c_void);
                                            bind_root_args(
                                                cl,
                                                ops,
                                                &s.gfx,
                                                false,
                                                Some(&*e.compute_param_map),
                                            );
                                            set_pso(cl, v_cs_ptr as *mut c_void);
                                            set_cmp_srv(cl, e.emu_args_compute as u32, dims_va);
                                            let _ = bind_compute_off(
                                                cl,
                                                ops,
                                                e.emu_off_compute as u32,
                                                &off,
                                                off_va,
                                                e.off_is_cbv,
                                            );
                                            if !need_compact {
                                                // Direct FAST CS into persistent IB buffer.
                                                set_cmp_uav(cl, e.emu_uav as u32, ib_va);
                                                dispatch(cl, nx, ny, nz);
                                                let tb_ib = make_transition(
                                                    ib_res_ptr,
                                                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                                                    D3D12_RESOURCE_STATE_INDEX_BUFFER
                                                        | D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT,
                                                );
                                                resource_barrier(cl, 1, &tb_ib);
                                                resolved_cnt = Some(max_indices64 as u32);
                                            } else {
                                                // Run FAST CS into `d.scratch`, then compact degenerates ONCE into `ib_res`.
                                                let scratch_res =
                                                    d.scratch.as_ref().unwrap().as_ptr()
                                                        as *mut c_void;
                                                let scratch_va =
                                                    d.scratch_va + scratch_base_off_miss;
                                                let mut scratch_state = s.emu_scratch_state;
                                                if scratch_state
                                                    != D3D12_RESOURCE_STATE_UNORDERED_ACCESS
                                                {
                                                    let tb = make_transition(
                                                        scratch_res,
                                                        scratch_state,
                                                        D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                                                    );
                                                    resource_barrier(cl, 1, &tb);
                                                    scratch_state =
                                                        D3D12_RESOURCE_STATE_UNORDERED_ACCESS;
                                                } else {
                                                    let ub = make_uav_barrier(scratch_res);
                                                    resource_barrier(cl, 1, &ub);
                                                }
                                                set_cmp_uav(cl, e.emu_uav as u32, scratch_va);
                                                dispatch(cl, nx, ny, nz);
                                                let tb_sr = make_transition(
                                                    scratch_res,
                                                    scratch_state,
                                                    D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
                                                );
                                                resource_barrier(cl, 1, &tb_sr);
                                                scratch_state =
                                                    D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE;

                                                // Deterministic 3-pass compaction (`cs_count` -> `cs_scan` -> `cs_scatter`).
                                                let comp_rs = d
                                                    .topo_compactor
                                                    .rs
                                                    .as_ref()
                                                    .unwrap()
                                                    .as_ptr()
                                                    as *mut c_void;
                                                let p_cnt = d
                                                    .topo_compactor
                                                    .pso_count
                                                    .as_ref()
                                                    .unwrap()
                                                    .as_ptr()
                                                    as *mut c_void;
                                                let p_scn = d
                                                    .topo_compactor
                                                    .pso_scan
                                                    .as_ref()
                                                    .unwrap()
                                                    .as_ptr()
                                                    as *mut c_void;
                                                let p_sct = d
                                                    .topo_compactor
                                                    .pso_scatter
                                                    .as_ref()
                                                    .unwrap()
                                                    .as_ptr()
                                                    as *mut c_void;
                                                let cfg = [
                                                    max_prims64 as u32,
                                                    num_blocks as u32,
                                                    args_off as u32,
                                                    blocks_off as u32,
                                                ];
                                                set_cmp_rs(cl, comp_rs);
                                                trace_rs_event(cl, "compactor_rs", false, comp_rs);
                                                set_cmp_consts(
                                                    cl,
                                                    0,
                                                    4,
                                                    cfg.as_ptr() as *const c_void,
                                                    0,
                                                );
                                                set_cmp_srv(cl, 1, scratch_va);
                                                set_cmp_uav(cl, 2, ib_va);

                                                set_pso(cl, p_cnt);
                                                dispatch(cl, num_blocks as u32, 1, 1);
                                                let ub1 = make_uav_barrier(ib_res_ptr);
                                                resource_barrier(cl, 1, &ub1);

                                                set_pso(cl, p_scn);
                                                dispatch(cl, 1, 1, 1);
                                                let ub2 = make_uav_barrier(ib_res_ptr);
                                                resource_barrier(cl, 1, &ub2);

                                                set_pso(cl, p_sct);
                                                dispatch(cl, num_blocks as u32, 1, 1);

                                                let tb_ib = make_transition(
                                                    ib_res_ptr,
                                                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                                                    D3D12_RESOURCE_STATE_INDEX_BUFFER
                                                        | D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT
                                                        | D3D12_RESOURCE_STATE_COPY_SOURCE,
                                                );
                                                // Every emulated sequence ends in K_SCRATCH_READ.
                                                let tb_scratch_rd = make_transition(
                                                    scratch_res,
                                                    scratch_state,
                                                    K_SCRATCH_READ,
                                                );
                                                let bars_end = [tb_ib, tb_scratch_rd];
                                                resource_barrier(cl, 2, bars_end.as_ptr());
                                                scratch_state = K_SCRATCH_READ;
                                                s.emu_scratch_state = scratch_state;

                                                // Async 4-byte readback of `live_index_count` for Frame 3..N direct draws.
                                                // Reserve a slot only if free or reclaimable
                                                // (submitted + fence complete); never reuse a slot
                                                // with an in-flight fence or one not submitted.
                                                if let Some(rb_ptr) = d
                                                    .topo_compactor
                                                    .count_rb
                                                    .as_ref()
                                                    .map(|r| r.as_ptr() as *mut c_void)
                                                {
                                                    if !d.topo_compactor.count_rb_ptr.is_null() {
                                                        let completed_topo_fv = d
                                                            .topo_fence
                                                            .as_ref()
                                                            // SAFETY: `topo_fence` is live
                                                            // (already inside the enclosing unsafe block).
                                                            .map(|f| {
                                                                ((*(*f.as_ptr()).vtbl)
                                                                    .get_completed_value)(
                                                                    f.as_ptr(),
                                                                )
                                                            })
                                                            .unwrap_or(0);
                                                        let mut rb_handle = TopoRbHandle::default();
                                                        if d.topo_compactor
                                                            .rb_slots
                                                            .reserve(completed_topo_fv, &mut rb_handle)
                                                        {
                                                            copy_buf(
                                                                cl,
                                                                rb_ptr,
                                                                u64::from(rb_handle.slot) * 4,
                                                                ib_res_ptr,
                                                                args_off,
                                                                4,
                                                            );
                                                            s.topo_rb_slots.push((
                                                                rb_handle.slot,
                                                                rb_handle.token,
                                                            ));
                                                            pending_rb = Some(rb_handle);
                                                        } else {
                                                            capture_log(
                                                                "warn",
                                                                "emu: TopologyCache sin slots de readback reservables; se usa conteo sin compactar",
                                                            );
                                                        }
                                                    }
                                                }
                                            }

                                            // Graphics draw on MISS frame.
                                            set_gfx_rs(cl, e.gfx_rs as *mut c_void);
                                            trace_rs_event(cl, "emu_gfx_rs", true, e.gfx_rs as *mut c_void);
                                            bind_gfx_root_args_shrink(
                                                cl,
                                                ops,
                                                &s.gfx,
                                                &e.gfx_param_map,
                                                &e.gfx_cbv_shrink,
                                                &shrink_vas_miss,
                                            );
                                            set_gfx_srv(cl, e.emu_args_gfx as u32, dims_va);
                                            set_pso(cl, v_gfx_ptr as *mut c_void);
                                            set_topo(cl, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
                                            let ibv = D3D12IndexBufferView {
                                                buffer_location: ib_va,
                                                size_in_bytes: idx_bytes_aligned as u32,
                                                format: DXGI_FORMAT_R16_UINT,
                                            };
                                            set_ib(cl, &ibv);
                                            let _ = bind_graphics_off(
                                                cl,
                                                ops,
                                                e.emu_off_gfx as u32,
                                                &off,
                                                off_va,
                                                e.off_is_cbv,
                                            );
                                            let (draw_cnt, _clamped) = sanitize_resolved_index_count(
                                                resolved_cnt,
                                                plan.max_indices as u32,
                                            );
                                            draw_indexed(cl, draw_cnt, 1, 0, 0, 0);
                                            emitted_any = true;
                                        }
                                        s.emu_bound_compute_rs = 0; // compactor may have overwritten compute RS
                                        s.emu_bound_cmp_args.clear();
                                        s.emu_bound_gfx_rs = e.gfx_rs as usize;
                                        s.emu_bound_gfx_args.clear();
                                        s.emu_bound_args_ver = s.state_ver;
                                        s.emu_bound_gfx_pso = v_gfx_ptr;
                                        s.emu_bound_topo_tri = true;
                                        s.emu_bound_scratch_va = ib_va;
                                        s.emu_bound_ib_size = idx_bytes_aligned as u32;
                                        s.emu_bound_ib_fmt = DXGI_FORMAT_R16_UINT;
                                        s.emu_bound_off_valid = true;
                                        s.emu_bound_off = off;

                                        let inv = current_inv_snapshot();
                                        let entry_bytes = alloc_bytes + 256;
                                        let tracked_vas = d.topo_tracked_vas_scratch.clone();
                                        let (entry_id, inserted_active) =
                                            d.topo_cache.insert_or_defer(
                                                key,
                                                TopoGpuEntry {
                                                    ib_res,
                                                    ib_va,
                                                    ib_size_bytes: idx_bytes_aligned as u32,
                                                    ib_fmt: DXGI_FORMAT_R16_UINT,
                                                    args_offset: args_off,
                                                    dims_res,
                                                    dims_va,
                                                    off_va,
                                                    resolved_index_count: resolved_cnt,
                                                    pending_rb,
                                                },
                                                tracked_vas,
                                                deps.has_table_dep,
                                                entry_bytes,
                                                inv,
                                            );
                                        // Active insert starts with pending_uses=0 and
                                        // is marked exactly once here; a deferred
                                        // (`hold_retired`) entry already carries one
                                        // unsealed pending use under its own id.
                                        if inserted_active {
                                            d.topo_cache.mark_used(entry_id);
                                        }
                                        s.note_topo_used(key, entry_id);
                                        s.note_topo_created(key, entry_id);
                                        if capture_enabled() {
                                            let seq = TOPO_CACHE_SEQ
                                                .fetch_add(1, Ordering::Relaxed)
                                                .wrapping_add(1);
                                            capture_log(
                                                "info",
                                                &format!(
                                                    "DispatchMesh emulado variant=FAST topo_cache=miss compact={} bytes={} seq={}",
                                                    need_compact, alloc_bytes, seq
                                                ),
                                            );
                                        }
                                    }
                                    ox += cx;
                                }
                                oy += cy;
                            }
                            oz += cz;
                        }
                        let dynamic_sig = TopoDynamicSig {
                            deps_hash,
                            x,
                            y,
                            z,
                            cx,
                            cy,
                            cz,
                        };
                        if any_hit || all_stable_hits {
                            d.topo_cache.topo_dynamic_record_hit(pso_key);
                        } else if emitted_any {
                            d.topo_cache
                                .topo_dynamic_record_all_miss(pso_key, dynamic_sig);
                        }
                        if handled_all {
                            return true;
                        }
                        if emitted_any {
                            // Late failure after emitting >= 1 chunk: do NOT fall
                            // through to the generic path (avoids a second partial draw).
                            if capture_enabled() {
                                capture_log(
                                    "warn",
                                    "emu: DispatchMesh Tier-0 Indexed fallo parcial tras emitir chunks; sin fallback (evita doble draw)",
                                );
                            }
                            return true;
                        }
                        } else if budget_plan_ok && !pre_any_active {
                            // Budget gate rejected an all-miss batch (varying
                            // dynamic topology fills the budget): the gate will
                            // reject the same pattern again; record the miss
                            // signature so the dynamic detector can bypass the
                            // whole TopologyCache route.
                            d.topo_cache.topo_dynamic_record_all_miss(
                                pso_key,
                                TopoDynamicSig {
                                    deps_hash,
                                    x,
                                    y,
                                    z,
                                    cx,
                                    cy,
                                    cz,
                                },
                            );
                        }
                    }
                }
            }
        }
    }

    if sel.choice == VariantChoice::None {
        return false;
    }
    let v = match sel.choice {
        VariantChoice::Fast => &e.fast,
        VariantChoice::Fallback => &e.fallback,
        VariantChoice::None => unreachable!(),
    };
    if !v.available || v.max_groups == 0 || v.max_prims == 0 {
        return false;
    }
    let (Some(v_cs), Some(v_gfx)) = (v.cs.as_ref(), v.gfx.as_ref()) else {
        return false;
    };
    if d.scratch.is_none() || d.zero_blob.is_none() || d.draw_indexed_sig.is_none() {
        return false;
    }
    if e.has_as && (e.as_cs_pso.is_none() || d.dispatch_sig.is_none() || d.as_dispatch_arg_buf.is_none()) {
        return false;
    }

    let (cx, cy, cz) = if e.has_as {
        (x, y, z)
    } else {
        compute_chunk_dims(x, y, z, v.max_groups)
    };
    if cx == 0 || cy == 0 || cz == 0 {
        return false;
    }
    let verts_per_prim = if e.is_line { 2u64 } else { 3u64 };
    if !v.compacted && !e.has_as {
        let max_idx = u64::from(v.max_prims) * verts_per_prim;
        if u64::from(cx)
            .checked_mul(u64::from(cy))
            .and_then(|xy| xy.checked_mul(u64::from(cz)))
            .and_then(|g| g.checked_mul(max_idx))
            .is_none_or(|c| c == 0 || c > u64::from(u32::MAX))
        {
            return false;
        }
    }

    // Reserve upload ring slots
    let fx = u64::from(x).div_ceil(u64::from(cx));
    let fy = u64::from(y).div_ceil(u64::from(cy));
    let fz = u64::from(z).div_ceil(u64::from(cz));
    let total_chunks = fx.saturating_mul(fy).saturating_mul(fz);
    let old_slot_count = s.emu_upload_slots.len();
    // SAFETY: device locks are held and `d.fence` is live if present.
    let accepted = unsafe { reserve_upload_slots(&mut d, &mut s, total_chunks, ops) };
    if accepted == 0 {
        return false;
    }
    if accepted < total_chunks {
        log_upload_slots_exhausted(total_chunks - accepted, total_chunks);
    }
    s.emu_device = d.key;

    let cl = self_ as *mut ID3D12GraphicsCommandList;
    let scratch_res = d.scratch.as_ref().unwrap().as_ptr() as *mut c_void;
    let zero_blob_ptr = d.zero_blob.as_ref().unwrap().as_ptr() as *mut c_void;
    let draw_sig_ptr = d.draw_indexed_sig.as_ref().unwrap().as_ptr() as *mut c_void;
    let disp_sig_ptr = d.dispatch_sig.as_ref().map(|p| p.as_ptr() as *mut c_void).unwrap_or(ptr::null_mut());
    let as_arg_ptr = d.as_dispatch_arg_buf.as_ref().map(|p| p.as_ptr() as *mut c_void).unwrap_or(ptr::null_mut());
    let scratch_va = d.scratch_va;

    let ib_fmt = if v.index_r16 {
        DXGI_FORMAT_R16_UINT
    } else {
        DXGI_FORMAT_R32_UINT
    };

    // Fast path: enqueue compatible non-AS dispatches into the multi-slot scratch ring
    // so `CS_1..CS_N -> 1 single barrier -> VS_1..VS_N`.
    let can_fuse = barrier_fusion_enabled() && !e.has_as && d.scratch_ring_slots > 1;
    let is_fast = sel.choice == VariantChoice::Fast;
    // Linear chunk cursor shared by the fusion and immediate paths: every chunk
    // maps to exactly one upload slot and is emitted exactly once even when the
    // fusion loop stops early (scratch ring full / slot cap).
    let mut chunk_idx = 0usize;
    let max_chunks = total_chunks as usize;
    let grid_x = fx.max(1);
    let grid_y = fy.max(1);
    let per_z = grid_x.saturating_mul(grid_y);
    let chunk_coords = |k: usize| -> (u32, u32, u32) {
        let k = k as u64;
        let iz = (k / per_z.max(1)) as u32;
        let rem = k % per_z.max(1);
        let iy = (rem / grid_x.max(1)) as u32;
        let ix = (rem % grid_x.max(1)) as u32;
        (ix * cx, iy * cy, iz * cz)
    };
    if can_fuse {
        let idx_elem_bytes = if v.index_r16 { 2u64 } else { 4u64 };
        let has_game_uav = s.gfx.args.iter().any(|a| matches!(a, RootArg::Uav(_)));
        let v_cs_ptr = v_cs.as_ptr() as usize;
        let v_gfx_ptr = v_gfx.as_ptr() as usize;
        let max_slots = accepted as usize;
        while chunk_idx < max_chunks && chunk_idx < max_slots {
            let (ox, oy, oz) = chunk_coords(chunk_idx);
            let nx = cx.min(x - ox);
            let ny = cy.min(y - oy);
            let nz = cz.min(z - oz);
            let groups = u64::from(nx) * u64::from(ny) * u64::from(nz);
            let draw_args_bytes = if v.compacted {
                groups * DRAW_INDEXED_ARG_BYTES
            } else {
                0
            };
            let used_idx_bytes =
                ((groups * u64::from(v.max_prims) * verts_per_prim * idx_elem_bytes)
                    .max(draw_args_bytes)
                    + 255)
                    & !255;
            let has_fb_vert_layout = !is_fast && v.max_verts > 0 && v.vertex_bytes > 0;
            let used_vtx_bytes = if is_fast {
                0
            } else if has_fb_vert_layout {
                groups
                    .checked_mul(u64::from(v.max_verts))
                    .and_then(|x| x.checked_mul(u64::from(v.vertex_bytes)))
                    .unwrap_or(u64::MAX)
            } else {
                // Conservative fallback when variant lacks per-vertex layout metadata.
                u64::from(v.idx_region).min(d.scratch_slot_stride)
            };
            // Per-CL isolated allocation: FAST packs inside the CL's owned
            // 2 MiB slot; FALLBACK uses dynamic non-overlapping bases in the
            // fallback zone. No overlap with other in-flight CLs.
            // SAFETY: device locks are held.
            let mut alloc = unsafe {
                alloc_cl_scratch_item(
                    &mut d,
                    &mut s,
                    is_fast,
                    used_idx_bytes,
                    u64::from(v.idx_region),
                    used_vtx_bytes,
                    v.compacted,
                    u64::from(v.vertex_bytes),
                )
            };
            if alloc.is_none() && !s.pending_dispatches.is_empty() {
                // SAFETY: `cl` is live and device locks are held.
                unsafe { flush_pending_dispatches_locked(cl, &mut s, &mut d, ops) };
                // SAFETY: device locks are held.
                alloc = unsafe {
                    alloc_cl_scratch_item(
                        &mut d,
                        &mut s,
                        is_fast,
                        used_idx_bytes,
                        u64::from(v.idx_region),
                        used_vtx_bytes,
                        v.compacted,
                        u64::from(v.vertex_bytes),
                    )
                };
            }
            // Stop fusion at this unqueued chunk; the immediate path resumes
            // from `chunk_idx` (never re-emitting already queued chunks).
            let Some(slot_alloc) = alloc else {
                break;
            };
            let slot_id = s.emu_upload_slots[old_slot_count + chunk_idx].slot;
            let chunk_off = [ox, oy, oz, nx, ny, nz];
            // SAFETY: `slot_id` is a reserved global upload slot; helper maps
            // the right block for multi-block rings.
            unsafe {
                let base = upload_slot_ptr(&d, slot_id);
                if !base.is_null() {
                    for (j, v) in chunk_off.iter().enumerate() {
                        *base.add(j) = *v;
                    }
                    let dims = base.add(UPLOAD_DIMS_U32_OFFSET);
                    *dims.add(0) = nx;
                    *dims.add(1) = ny;
                    *dims.add(2) = nz;
                    *dims.add(3) = 0;
                    *dims.add(4) = pack_fast_udiv_magic(nx);
                    *dims.add(5) = pack_fast_udiv_magic(ny);
                    *dims.add(6) = 0;
                    *dims.add(7) = 0;
                }
            }
            let slot_va = upload_slot_va(&d, slot_id);
            let dims_va = slot_va + UPLOAD_DIMS_OFFSET;
            let off_va = slot_va;
            let (gfx_args_override, shrink_cb_vas) = if s.pending_dispatches.is_empty()
                || s.pending_last_state_ver != s.state_ver
            {
                let snap = s.gfx.clone();
                // SAFETY: device locks are held and `ops` are unhooked originals.
                let vas = if e.gfx_cbv_shrink.is_empty() {
                    Vec::new()
                } else {
                    match unsafe {
                        upload_shrink_cb_plan(
                            &mut d,
                            &mut s,
                            ops,
                            &snap,
                            &e.gfx_param_map,
                            &e.gfx_cbv_shrink,
                        )
                    } {
                        Some(v) => v,
                        None => break,
                    }
                };
                (Some(snap), vas)
            } else {
                (None, Vec::new())
            };
            let cur_state_ver = s.state_ver;
            s.pending_last_state_ver = cur_state_ver;
            s.pending_allocs.push(slot_alloc);
            s.pending_dispatches.push(PendingDispatch {
                mesh_group_id: e.mesh_group_id,
                layout_hash: e.layout_hash,
                compute_rs: e.compute_rs as usize,
                gfx_rs: e.gfx_rs as usize,
                cs_pso: v_cs_ptr,
                gfx_pso: v_gfx_ptr,
                emu_uav: e.emu_uav as u32,
                emu_srv: e.emu_srv as u32,
                emu_args_gfx: e.emu_args_gfx as u32,
                emu_args_compute: e.emu_args_compute as u32,
                emu_off_gfx: e.emu_off_gfx as u32,
                emu_off_compute: e.emu_off_compute as u32,
                off_is_cbv: e.off_is_cbv,
                off_va,
                gfx_param_map: Arc::clone(&e.gfx_param_map),
                compute_param_map: Arc::clone(&e.compute_param_map),
                gfx_cbv_shrink: Arc::clone(&e.gfx_cbv_shrink),
                shrink_cb_vas,
                is_line: e.is_line,
                compacted: v.compacted,
                index_only: is_fast,
                ib_fmt,
                idx_region: v.idx_region,
                max_prims: v.max_prims,
                nx,
                ny,
                nz,
                ox,
                oy,
                oz,
                dims_va,
                slot_alloc,
                scratch_slot_va: scratch_va + slot_alloc.base_offset,
                gfx_args_override,
                state_ver: cur_state_ver,
                has_game_uav,
                is_fast,
            });
            set_emu_active(&mut s, true);
            s.compute_state_dirty = true;
            s.graphics_state_dirty = true;
            set_has_pending_dispatches(&mut s, true);
            chunk_idx += 1;
        }
        if chunk_idx >= max_chunks {
            if capture_enabled() {
                capture_log(
                    "info",
                    &format!(
                        "DispatchMesh emulado variant={} has_as={} is_line={} fused=1",
                        if is_fast { "FAST" } else { "FALLBACK" },
                        e.has_as,
                        e.is_line
                    ),
                );
            }
            return true;
        }
    }

    // Immediate path (AS+MS, barrier fusion off, slot cap, or fusion stopped
    // early). Resumes at `chunk_idx` so queued chunks are not emitted twice.
    if !s.pending_dispatches.is_empty() {
        // SAFETY: `cl` is live and device locks are held.
        unsafe { flush_pending_dispatches_locked(cl, &mut s, &mut d, ops) };
    }
    // Isolate this CL's scratch ranges: AS+MS uses the exclusive base 0
    // (serialized per device); other variants allocate a FAST slot / FALLBACK
    // base owned only by this CL.
    let scratch_base_off = if e.has_as {
        if !ensure_cl_as_owner(&mut d, &mut s) {
            return false;
        }
        0u64
    } else {
        let idx_elem_bytes = if v.index_r16 { 2u64 } else { 4u64 };
        let groups_max = u64::from(cx) * u64::from(cy) * u64::from(cz);
        let draw_args_bytes = if v.compacted {
            groups_max.saturating_mul(DRAW_INDEXED_ARG_BYTES)
        } else {
            0
        };
        let used_idx_bytes = (groups_max
            .saturating_mul(u64::from(v.max_prims))
            .saturating_mul(verts_per_prim)
            .saturating_mul(idx_elem_bytes)
            .max(draw_args_bytes)
            .saturating_add(255))
            & !255;
        let used_vtx_bytes = if is_fast {
            0
        } else if v.max_verts > 0 && v.vertex_bytes > 0 {
            groups_max
                .saturating_mul(u64::from(v.max_verts))
                .saturating_mul(u64::from(v.vertex_bytes))
        } else {
            u64::from(v.idx_region).min(d.scratch_slot_stride)
        };
        // SAFETY: device locks are held.
        let Some(alloc) = (unsafe {
            alloc_cl_scratch_item(
                &mut d,
                &mut s,
                is_fast,
                used_idx_bytes.max(256),
                u64::from(v.idx_region),
                used_vtx_bytes,
                v.compacted,
                u64::from(v.vertex_bytes),
            )
        }) else {
            return false;
        };
        alloc.base_offset
    };
    let scratch_item_va = scratch_va + scratch_base_off;
    let mut scratch_state = s.emu_scratch_state;
    let need_compute_rs = !s.emu_active || s.emu_bound_compute_rs != e.compute_rs as usize;
    let need_gfx_rs = !s.emu_active || s.emu_bound_gfx_rs != e.gfx_rs as usize;
    let need_rs_or_args = need_compute_rs || need_gfx_rs || s.emu_bound_args_ver != s.state_ver;
    let need_scratch = !s.emu_active || s.emu_bound_scratch_va != scratch_item_va;
    let need_topo = !s.emu_active || !s.emu_bound_topo_tri;
    let need_ib = !s.emu_active
        || s.emu_bound_scratch_va != scratch_item_va
        || s.emu_bound_ib_size != v.idx_region
        || s.emu_bound_ib_fmt != ib_fmt;
    let shrink_vas = if need_rs_or_args && !e.gfx_cbv_shrink.is_empty() {
        let snap = s.gfx.clone();
        // SAFETY: device locks are held and `ops` are unhooked originals.
        match unsafe {
            upload_shrink_cb_plan(
                &mut d,
                &mut s,
                ops,
                &snap,
                &e.gfx_param_map,
                &e.gfx_cbv_shrink,
            )
        } {
            Some(v) => v,
            None => return false,
        }
    } else {
        Vec::new()
    };

    set_emu_active(&mut s, true);
    s.compute_state_dirty = true;
    s.graphics_state_dirty = true;
    let mut last_cmp_args = core::mem::take(&mut s.emu_bound_cmp_args);
    let mut last_gfx_args = core::mem::take(&mut s.emu_bound_gfx_args);
    // SAFETY: `cl` is live and all `ops` are unhooked originals.
    unsafe {
        if need_compute_rs {
            set_cmp_rs(cl, e.compute_rs as *mut c_void);
            trace_rs_event(cl, "emu_cs_rs", false, e.compute_rs as *mut c_void);
            s.emu_bound_compute_rs = e.compute_rs as usize;
            s.emu_bound_off_valid = false;
            last_cmp_args.clear();
        }
        if need_rs_or_args {
            bind_root_args_tracked(
                cl,
                ops,
                &s.gfx,
                false,
                Some(&*e.compute_param_map),
                &mut last_cmp_args,
            );
        }
        if need_compute_rs || need_scratch {
            set_cmp_uav(cl, e.emu_uav as u32, scratch_item_va);
        }
        if need_gfx_rs {
            set_gfx_rs(cl, e.gfx_rs as *mut c_void);
            trace_rs_event(cl, "emu_gfx_rs", true, e.gfx_rs as *mut c_void);
            s.emu_bound_gfx_rs = e.gfx_rs as usize;
            s.emu_bound_off_valid = false;
            last_gfx_args.clear();
        }
        if need_rs_or_args {
            bind_gfx_root_args_shrink_tracked(
                cl,
                ops,
                &s.gfx,
                &e.gfx_param_map,
                &e.gfx_cbv_shrink,
                &shrink_vas,
                &mut last_gfx_args,
            );
            s.emu_bound_args_ver = s.state_ver;
        }
        if need_gfx_rs || need_scratch {
            set_gfx_srv(cl, e.emu_srv as u32, scratch_item_va);
        }
        if need_scratch {
            s.emu_bound_scratch_va = scratch_item_va;
        }
        if e.is_line {
            set_topo(cl, D3D_PRIMITIVE_TOPOLOGY_LINELIST);
            s.emu_bound_topo_tri = false;
        } else if need_topo {
            set_topo(cl, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            s.emu_bound_topo_tri = true;
        }
        if need_ib {
            let ibv = D3D12IndexBufferView {
                buffer_location: scratch_item_va,
                size_in_bytes: v.idx_region,
                format: ib_fmt,
            };
            set_ib(cl, &ibv);
            s.emu_bound_ib_size = v.idx_region;
            s.emu_bound_ib_fmt = ib_fmt;
        }
    }
    s.emu_bound_cmp_args = last_cmp_args;
    s.emu_bound_gfx_args = last_gfx_args;


    let max_slots = accepted as usize;
    while chunk_idx < max_chunks && chunk_idx < max_slots {
        let (ox, oy, oz) = chunk_coords(chunk_idx);
        let nx = cx.min(x - ox);
        let ny = cy.min(y - oy);
        let nz = cz.min(z - oz);
        let slot_id = s.emu_upload_slots[old_slot_count + chunk_idx].slot;
        chunk_idx += 1;
        let chunk_off = [ox, oy, oz, nx, ny, nz];
        // SAFETY: `slot_id` is a reserved global upload slot; helper maps the
        // right block for multi-block rings.
        unsafe {
            let base = upload_slot_ptr(&d, slot_id);
            if !base.is_null() {
                for (j, v) in chunk_off.iter().enumerate() {
                    *base.add(j) = *v;
                }
                let dims = base.add(UPLOAD_DIMS_U32_OFFSET);
                *dims.add(0) = nx;
                *dims.add(1) = ny;
                *dims.add(2) = nz;
                *dims.add(3) = 0;
                *dims.add(4) = pack_fast_udiv_magic(nx);
                *dims.add(5) = pack_fast_udiv_magic(ny);
                *dims.add(6) = 0;
                *dims.add(7) = 0;
            }
        }
        let slot_va = upload_slot_va(&d, slot_id);
        let dims_va = slot_va + UPLOAD_DIMS_OFFSET;
        let off_va = slot_va;

        if e.has_as {
                    let as_pso = e.as_cs_pso.as_ref().unwrap();
                    // SAFETY: `cl` is live; barriers keep scratch and `as_arg_ptr` strictly synchronized.
                    unsafe {
                        if scratch_state != D3D12_RESOURCE_STATE_COPY_DEST {
                            let tb = make_transition(
                                scratch_res,
                                scratch_state,
                                D3D12_RESOURCE_STATE_COPY_DEST,
                            );
                            resource_barrier(cl, 1, &tb);
                            scratch_state = D3D12_RESOURCE_STATE_COPY_DEST;
                        }
                        copy_buf(
                            cl,
                            scratch_res,
                            u64::from(K_AS_HEADER_OFFSET),
                            zero_blob_ptr,
                            0,
                            32,
                        );
                        copy_buf(
                            cl,
                            scratch_res,
                            u64::from(K_DRAW_ARGS_OFFSET),
                            zero_blob_ptr,
                            0,
                            4,
                        );
                        let tb_uav = make_transition(
                            scratch_res,
                            scratch_state,
                            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                        );
                        resource_barrier(cl, 1, &tb_uav);
                        scratch_state = D3D12_RESOURCE_STATE_UNORDERED_ACCESS;

                        let as_off = if e.off_is_cbv {
                            chunk_off
                        } else {
                            [0u32; 6]
                        };
                        let need_off_as = !s.emu_bound_off_valid || s.emu_bound_off != as_off;
                        set_pso(cl, as_pso.as_ptr() as *mut c_void);
                        s.emu_bound_gfx_pso = as_pso.as_ptr() as usize;
                        set_cmp_srv(cl, e.emu_args_compute as u32, dims_va);
                        if need_off_as {
                            let _ = bind_compute_off(
                                cl,
                                ops,
                                e.emu_off_compute as u32,
                                &as_off,
                                off_va,
                                e.off_is_cbv,
                            );
                            s.emu_bound_off_valid = true;
                            s.emu_bound_off = as_off;
                        }
                        dispatch(cl, nx, ny, nz);

                        let mut bars = [make_transition(
                            scratch_res,
                            scratch_state,
                            D3D12_RESOURCE_STATE_COPY_SOURCE,
                        ); 2];
                        let mut nb = 1u32;
                        if d.as_dispatch_arg_state != D3D12_RESOURCE_STATE_COPY_DEST {
                            bars[1] = make_transition(
                                as_arg_ptr,
                                d.as_dispatch_arg_state,
                                D3D12_RESOURCE_STATE_COPY_DEST,
                            );
                            nb = 2;
                        }
                        resource_barrier(cl, nb, bars.as_ptr());
                        scratch_state = D3D12_RESOURCE_STATE_COPY_SOURCE;
                        d.as_dispatch_arg_state = D3D12_RESOURCE_STATE_COPY_DEST;

                        copy_buf(
                            cl,
                            as_arg_ptr,
                            0,
                            scratch_res,
                            u64::from(K_AS_DISPATCH_ARGS_OFFSET),
                            12,
                        );

                        let bars2 = [
                            make_transition(
                                scratch_res,
                                scratch_state,
                                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                            ),
                            make_transition(
                                as_arg_ptr,
                                D3D12_RESOURCE_STATE_COPY_DEST,
                                D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT,
                            ),
                        ];
                        resource_barrier(cl, 2, bars2.as_ptr());
                        scratch_state = D3D12_RESOURCE_STATE_UNORDERED_ACCESS;
                        d.as_dispatch_arg_state = D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT;

                        set_pso(cl, v_cs.as_ptr() as *mut c_void);
                        s.emu_bound_gfx_pso = v_cs.as_ptr() as usize;
                        set_cmp_srv(cl, e.emu_args_compute as u32, dims_va);
                        exec_indirect(
                            cl,
                            disp_sig_ptr,
                            1,
                            as_arg_ptr,
                            0,
                            ptr::null_mut(),
                            0,
                        );

                        let tb_rd = make_transition(
                            scratch_res,
                            scratch_state,
                            K_SCRATCH_READ,
                        );
                        resource_barrier(cl, 1, &tb_rd);
                        scratch_state = K_SCRATCH_READ;

                        set_pso(cl, v_gfx.as_ptr() as *mut c_void);
                        s.emu_bound_gfx_pso = v_gfx.as_ptr() as usize;
                        set_gfx_srv(cl, e.emu_args_gfx as u32, dims_va);
                        if need_off_as {
                            let _ = bind_graphics_off(
                                cl,
                                ops,
                                e.emu_off_gfx as u32,
                                &as_off,
                                off_va,
                                e.off_is_cbv,
                            );
                            s.emu_bound_off_valid = true;
                            s.emu_bound_off = as_off;
                        }
                        exec_indirect(
                            cl,
                            draw_sig_ptr,
                            1,
                            scratch_res,
                            u64::from(K_DRAW_ARGS_OFFSET),
                            ptr::null_mut(),
                            0,
                        );
                    }
                    continue;
                }

                // Non-AS MS path
                // SAFETY: `cl` is live; barriers keep scratch state consistent.
                unsafe {
                    if scratch_state != D3D12_RESOURCE_STATE_UNORDERED_ACCESS {
                        let tb = make_transition(
                            scratch_res,
                            scratch_state,
                            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                        );
                        resource_barrier(cl, 1, &tb);
                        scratch_state = D3D12_RESOURCE_STATE_UNORDERED_ACCESS;
                    } else {
                        let ub = make_uav_barrier(scratch_res);
                        resource_barrier(cl, 1, &ub);
                    }

                    let off = chunk_off;
                    let need_off = !s.emu_bound_off_valid || s.emu_bound_off != off;
                    let prof_pair = if profile_gpu_enabled() {
                        if let (Some(cb), Some(eq), Some(rq)) =
                            (ops.create_buffer, ops.end_query, ops.resolve_query_data)
                        {
                            let dev_ptr = d.dev.as_ptr();
                            if d.profiler.ensure_init(dev_ptr, cb) {
                                if let (Some(slot), Some(h), Some(rb)) = (
                                    d.profiler.alloc_slot(),
                                    d.profiler.heap.as_ref().map(|x| x.as_ptr()),
                                    d.profiler.readback.as_ref().map(|x| x.as_ptr()),
                                ) {
                                    Some((slot, h, rb, eq, rq))
                                } else {
                                    None
                                }
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    if let Some((ps, h, _, eq, _)) = prof_pair {
                        eq(cl, h, D3D12_QUERY_TYPE_TIMESTAMP, ps * PROF_TIMESTAMPS_PER_SAMPLE);
                    }
                    set_pso(cl, v_cs.as_ptr() as *mut c_void);
                    s.emu_bound_gfx_pso = v_cs.as_ptr() as usize;
                    set_cmp_srv(cl, e.emu_args_compute as u32, dims_va);
                    if need_off {
                        let _ = bind_compute_off(
                            cl,
                            ops,
                            e.emu_off_compute as u32,
                            &off,
                            off_va,
                            e.off_is_cbv,
                        );
                    }
                    dispatch(cl, nx, ny, nz);

                    if let Some((ps, h, _, eq, _)) = prof_pair {
                        eq(cl, h, D3D12_QUERY_TYPE_TIMESTAMP, ps * PROF_TIMESTAMPS_PER_SAMPLE + 1);
                    }
                    let tb_rd = make_transition(
                        scratch_res,
                        scratch_state,
                        K_SCRATCH_READ,
                    );
                    resource_barrier(cl, 1, &tb_rd);
                    if let Some((ps, h, _, eq, _)) = prof_pair {
                        eq(cl, h, D3D12_QUERY_TYPE_TIMESTAMP, ps * PROF_TIMESTAMPS_PER_SAMPLE + 2);
                    }
                    scratch_state = K_SCRATCH_READ;

                    set_pso(cl, v_gfx.as_ptr() as *mut c_void);
                    s.emu_bound_gfx_pso = v_gfx.as_ptr() as usize;
                    set_gfx_srv(cl, e.emu_args_gfx as u32, dims_va);
                    if need_off {
                        let _ = bind_graphics_off(
                            cl,
                            ops,
                            e.emu_off_gfx as u32,
                            &off,
                            off_va,
                            e.off_is_cbv,
                        );
                        s.emu_bound_off_valid = true;
                        s.emu_bound_off = off;
                    }

                    let groups = u64::from(nx) * u64::from(ny) * u64::from(nz);
                    if v.compacted {
                        exec_indirect(
                            cl,
                            draw_sig_ptr,
                            groups as u32,
                            scratch_res,
                            scratch_base_off + u64::from(K_DRAW_ARGS_OFFSET),
                            ptr::null_mut(),
                            0,
                        );
                    } else {
                        let draw_count = groups * u64::from(v.max_prims) * verts_per_prim;
                        draw_indexed(cl, draw_count as u32, 1, 0, 0, 0);
                    }
                    if let Some((ps, h, rb, eq, rq)) = prof_pair {
                        let base_q = ps * PROF_TIMESTAMPS_PER_SAMPLE;
                        eq(cl, h, D3D12_QUERY_TYPE_TIMESTAMP, base_q + 3);
                        rq(
                            cl,
                            h,
                            D3D12_QUERY_TYPE_TIMESTAMP,
                            base_q,
                            PROF_TIMESTAMPS_PER_SAMPLE,
                            rb,
                            u64::from(base_q) * 8,
                        );
                        s.prof_samples.push((ps, nx, ny, nz, false));
                    }
                }
    }
    s.emu_scratch_state = scratch_state;
    if capture_enabled() {
        capture_log(
            "info",
            &format!(
                "DispatchMesh emulado variant={} has_as={} is_line={}",
                if sel.choice == VariantChoice::Fast { "FAST" } else { "FALLBACK" },
                e.has_as,
                e.is_line
            ),
        );
    }
    true
}

// ---------------------------------------------------------------------------
// ExecuteIndirect(DISPATCH_MESH) emulation
// ---------------------------------------------------------------------------
const COUNT_PREP_HLSL: &str = r#"
cbuffer Prep : register(b0) { uint g_maxCount; uint g_base; uint g_stride; uint g_pad; };
ByteAddressBuffer g_raw : register(t0);
ByteAddressBuffer g_cnt : register(t1);
RWByteAddressBuffer g_out : register(u0);
[numthreads(64, 1, 1)]
void main(uint3 tid : SV_DispatchThreadID) {
    uint idx = g_base + tid.x;
    if (idx >= g_maxCount) return;
    uint count = min(g_cnt.Load(0), g_maxCount);
    uint dstOff = idx * g_stride;
    uint nwords = g_stride / 4;
    if (idx < count) {
        for (uint w = 0; w < nwords; ++w) {
            g_out.Store(dstOff + w * 4, g_raw.Load(dstOff + w * 4));
        }
    } else {
        for (uint w = 0; w < nwords; ++w) {
            g_out.Store(dstOff + w * 4, 0u);
        }
    }
}
"#;

// SAFETY: Caller guarantees `res` is null or a live `ID3D12Resource*`.
unsafe fn query_heap_type(res: *mut ID3D12Resource) -> Option<D3D12HeapType> {
    if res.is_null() {
        return None;
    }
    let mut hp = D3D12HeapProperties::default();
    let mut hf: D3D12HeapFlags = 0;
    // SAFETY: `res` is a live `ID3D12Resource`.
    let hr = unsafe { ((*(*res).vtbl).get_heap_properties)(res, &mut hp, &mut hf) };
    if hr >= 0 {
        Some(hp.typ)
    } else {
        None
    }
}

// SAFETY: `d` is locked and `ops.create_buffer` is an unhooked original.
unsafe fn ensure_norm_buffer(d: &mut EmuDevice, ops: &EmuClOps) -> bool {
    if d.norm_buf.is_some() {
        return true;
    }
    let Some(create_buf) = ops.create_buffer else {
        return false;
    };
    let mut raw: *mut ID3D12Resource = ptr::null_mut();
    // SAFETY: `d.dev` is live.
    let hr = unsafe {
        create_buf(
            d.dev.as_ptr(),
            D3D12_HEAP_TYPE_DEFAULT,
            INDIRECT_NORM_BYTES,
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_COMMON,
            &mut raw,
        )
    };
    if hr < 0 || raw.is_null() {
        return false;
    }
    // SAFETY: `create_buf` succeeded.
    unsafe {
        set_obj_name(raw as *mut c_void, "mesh_hybrid indirect norm");
        if let Some(r) = ComPtr::from_raw(raw) {
            d.norm_va = ((*(*r.as_ptr()).vtbl).get_gpu_virtual_address)(r.as_ptr());
            d.norm_buf = Some(r);
            d.norm_state = D3D12_RESOURCE_STATE_COMMON;
            return true;
        }
    }
    false
}

// SAFETY: `d` is locked and `ops.create_buffer` is an unhooked original.
unsafe fn ensure_draw_rec_buffer(d: &mut EmuDevice, ops: &EmuClOps) -> bool {
    if d.draw_rec_buf.is_some() {
        return true;
    }
    let Some(create_buf) = ops.create_buffer else {
        return false;
    };
    let mut raw: *mut ID3D12Resource = ptr::null_mut();
    // SAFETY: `d.dev` is live.
    let hr = unsafe {
        create_buf(
            d.dev.as_ptr(),
            D3D12_HEAP_TYPE_DEFAULT,
            INDIRECT_DRAW_REC_BYTES,
            D3D12_RESOURCE_FLAG_NONE,
            D3D12_RESOURCE_STATE_COMMON,
            &mut raw,
        )
    };
    if hr < 0 || raw.is_null() {
        return false;
    }
    // SAFETY: `create_buf` succeeded.
    unsafe {
        set_obj_name(raw as *mut c_void, "mesh_hybrid indirect draw_rec");
        if let Some(r) = ComPtr::from_raw(raw) {
            d.draw_rec_buf = Some(r);
            d.draw_rec_state = D3D12_RESOURCE_STATE_COMMON;
            return true;
        }
    }
    false
}

// SAFETY: `d` is locked and `ops` holds unhooked original device callbacks.
unsafe fn ensure_count_prepass(d: &mut EmuDevice, ops: &EmuClOps) -> bool {
    if d.count_prep_pso.is_some() && d.count_prep_rs.is_some() {
        return true;
    }
    let (Some(create_rs), Some(create_cs)) = (ops.create_root_signature, ops.create_compute_pso)
    else {
        return false;
    };
    let real = RealD3D12::load(ptr::null_mut()).ok();
    let Some(serialize) = real.and_then(|r| r.serialize_versioned_root_signature) else {
        return false;
    };
    let dxc = match DxcSession::discover() {
        Ok(s) => s,
        Err(_) => return false,
    };
    let Ok(cs_bin) = dxc.compile_hlsl(COUNT_PREP_HLSL, "cs_6_0", "main") else {
        return false;
    };

    let params = [
        D3D12RootParameter1 {
            parameter_type: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
            data: D3D12RootParameter1Union {
                constants: D3D12RootConstants {
                    shader_register: 0,
                    register_space: 0,
                    num_32bit_values: 4,
                },
            },
            shader_visibility: D3D12_SHADER_VISIBILITY_ALL,
        },
        D3D12RootParameter1 {
            parameter_type: D3D12_ROOT_PARAMETER_TYPE_SRV,
            data: D3D12RootParameter1Union {
                descriptor: D3D12RootDescriptor1 {
                    shader_register: 0,
                    register_space: 0,
                    flags: D3D12_ROOT_DESCRIPTOR_FLAG_NONE,
                },
            },
            shader_visibility: D3D12_SHADER_VISIBILITY_ALL,
        },
        D3D12RootParameter1 {
            parameter_type: D3D12_ROOT_PARAMETER_TYPE_SRV,
            data: D3D12RootParameter1Union {
                descriptor: D3D12RootDescriptor1 {
                    shader_register: 1,
                    register_space: 0,
                    flags: D3D12_ROOT_DESCRIPTOR_FLAG_NONE,
                },
            },
            shader_visibility: D3D12_SHADER_VISIBILITY_ALL,
        },
        D3D12RootParameter1 {
            parameter_type: D3D12_ROOT_PARAMETER_TYPE_UAV,
            data: D3D12RootParameter1Union {
                descriptor: D3D12RootDescriptor1 {
                    shader_register: 0,
                    register_space: 0,
                    flags: D3D12_ROOT_DESCRIPTOR_FLAG_DATA_VOLATILE,
                },
            },
            shader_visibility: D3D12_SHADER_VISIBILITY_ALL,
        },
    ];
    let vd = D3D12VersionedRootSignatureDesc {
        version: D3D_ROOT_SIGNATURE_VERSION_1_1,
        desc: D3D12VersionedRootSignatureDescUnion {
            desc_1_1: D3D12RootSignatureDesc1 {
                num_parameters: params.len() as u32,
                p_parameters: params.as_ptr(),
                num_static_samplers: 0,
                p_static_samplers: ptr::null(),
                flags: D3D12_ROOT_SIGNATURE_FLAG_NONE,
            },
        },
    };
    let mut blob_raw: *mut ID3DBlob = ptr::null_mut();
    let mut err_raw: *mut ID3DBlob = ptr::null_mut();
    // SAFETY: `vd` and `params` are valid for the synchronous call.
    let hr = unsafe { serialize(&vd as *const _ as *const c_void, &mut blob_raw, &mut err_raw) };
    // SAFETY: Owning blob pointers.
    let blob = unsafe { ComPtr::from_raw(blob_raw) };
    // SAFETY: Owning blob pointer returned by `serialize`; null is handled by `ComPtr::from_raw`.
    let _err = unsafe { ComPtr::from_raw(err_raw) };
    if hr < 0 || blob.is_none() {
        return false;
    }
    let b = blob.unwrap();
    // SAFETY: `b` is a live `ID3DBlob`.
    let (bp, bn) = unsafe {
        (
            ((*(*b.as_ptr()).vtbl).get_buffer_pointer)(b.as_ptr()),
            ((*(*b.as_ptr()).vtbl).get_buffer_size)(b.as_ptr()),
        )
    };
    let mut rs_raw: *mut c_void = ptr::null_mut();
    // SAFETY: `d.dev` is live and blob is readable.
    let hr = unsafe {
        create_rs(
            d.dev.as_ptr(),
            0,
            bp,
            bn,
            &IID_ID3D12_ROOT_SIGNATURE,
            &mut rs_raw,
        )
    };
    if hr < 0 || rs_raw.is_null() {
        return false;
    }
    // SAFETY: `create_rs` succeeded.
    let rs = unsafe { ComPtr::from_raw(rs_raw as *mut ID3D12RootSignature) }.unwrap();
    let cd = D3D12ComputePipelineStateDesc {
        p_root_signature: rs.as_ptr() as *mut c_void,
        cs: D3D12ShaderBytecode {
            p_shader_bytecode: cs_bin.as_ptr() as *const c_void,
            bytecode_length: cs_bin.len(),
        },
        node_mask: 0,
        cached_pso: D3D12CachedPipelineState {
            p_cached_blob: ptr::null(),
            cached_blob_size_in_bytes: 0,
        },
        flags: 0,
    };
    let mut pso_raw: *mut c_void = ptr::null_mut();
    // SAFETY: `d.dev` and `cd` are valid.
    let hr = unsafe { create_cs(d.dev.as_ptr(), &cd, &IID_ID3D12_PIPELINE_STATE, &mut pso_raw) };
    if hr < 0 || pso_raw.is_null() {
        return false;
    }
    // SAFETY: `create_cs` succeeded.
    let pso = unsafe { ComPtr::from_raw(pso_raw as *mut ID3D12PipelineState) }.unwrap();
    d.count_prep_rs = Some(rs);
    d.count_prep_pso = Some(pso);
    true
}

// SAFETY: `d` is locked and `ops` holds unhooked original device callbacks.
unsafe fn ensure_topo_compactor(d: &mut EmuDevice, ops: &EmuClOps) -> bool {
    if d.topo_compactor.tried {
        return d.topo_compactor.ok;
    }
    d.topo_compactor.tried = true;
    if d.topo_fence.is_none() {
        if capture_enabled() {
            capture_log(
                "warn",
                "emu: topo compactor sin fence propia (topoFence nula); compactacion omitida fail-safe",
            );
        }
        return false;
    }
    let (Some(create_rs), Some(create_cs), Some(create_buf)) = (
        ops.create_root_signature,
        ops.create_compute_pso,
        ops.create_buffer,
    ) else {
        return false;
    };
    let real = RealD3D12::load(ptr::null_mut()).ok();
    let Some(serialize) = real.and_then(|r| r.serialize_versioned_root_signature) else {
        return false;
    };
    let Ok(dxc) = DxcSession::discover() else {
        return false;
    };
    let (Ok(bin_cnt), Ok(bin_scn), Ok(bin_sct)) = (
        dxc.compile_hlsl(COMPACT_IB_HLSL, "cs_6_0", "cs_count"),
        dxc.compile_hlsl(COMPACT_IB_HLSL, "cs_6_0", "cs_scan"),
        dxc.compile_hlsl(COMPACT_IB_HLSL, "cs_6_0", "cs_scatter"),
    ) else {
        return false;
    };

    let params = [
        D3D12RootParameter1 {
            parameter_type: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
            data: D3D12RootParameter1Union {
                constants: D3D12RootConstants {
                    shader_register: 0,
                    register_space: 0,
                    num_32bit_values: 4,
                },
            },
            shader_visibility: D3D12_SHADER_VISIBILITY_ALL,
        },
        D3D12RootParameter1 {
            parameter_type: D3D12_ROOT_PARAMETER_TYPE_SRV,
            data: D3D12RootParameter1Union {
                descriptor: D3D12RootDescriptor1 {
                    shader_register: 0,
                    register_space: 0,
                    flags: D3D12_ROOT_DESCRIPTOR_FLAG_NONE,
                },
            },
            shader_visibility: D3D12_SHADER_VISIBILITY_ALL,
        },
        D3D12RootParameter1 {
            parameter_type: D3D12_ROOT_PARAMETER_TYPE_UAV,
            data: D3D12RootParameter1Union {
                descriptor: D3D12RootDescriptor1 {
                    shader_register: 0,
                    register_space: 0,
                    flags: D3D12_ROOT_DESCRIPTOR_FLAG_DATA_VOLATILE,
                },
            },
            shader_visibility: D3D12_SHADER_VISIBILITY_ALL,
        },
    ];
    let vd = D3D12VersionedRootSignatureDesc {
        version: D3D_ROOT_SIGNATURE_VERSION_1_1,
        desc: D3D12VersionedRootSignatureDescUnion {
            desc_1_1: D3D12RootSignatureDesc1 {
                num_parameters: params.len() as u32,
                p_parameters: params.as_ptr(),
                num_static_samplers: 0,
                p_static_samplers: ptr::null(),
                flags: D3D12_ROOT_SIGNATURE_FLAG_NONE,
            },
        },
    };
    let mut blob_raw: *mut ID3DBlob = ptr::null_mut();
    let mut err_raw: *mut ID3DBlob = ptr::null_mut();
    // SAFETY: `vd` and `params` live for the synchronous call.
    let hr = unsafe { serialize(&vd as *const _ as *const c_void, &mut blob_raw, &mut err_raw) };
    // SAFETY: Owning blob pointers returned by `serialize`.
    let blob = unsafe { ComPtr::from_raw(blob_raw) };
    // SAFETY: Same as above.
    let _err = unsafe { ComPtr::from_raw(err_raw) };
    if hr < 0 || blob.is_none() {
        return false;
    }
    let b = blob.unwrap();
    // SAFETY: `b` is live.
    let (bp, bn) = unsafe {
        (
            ((*(*b.as_ptr()).vtbl).get_buffer_pointer)(b.as_ptr()),
            ((*(*b.as_ptr()).vtbl).get_buffer_size)(b.as_ptr()),
        )
    };
    let mut rs_raw: *mut c_void = ptr::null_mut();
    // SAFETY: `d.dev` is live and blob is readable.
    let hr = unsafe {
        create_rs(
            d.dev.as_ptr(),
            0,
            bp,
            bn,
            &IID_ID3D12_ROOT_SIGNATURE,
            &mut rs_raw,
        )
    };
    if hr < 0 || rs_raw.is_null() {
        return false;
    }
    // SAFETY: `create_rs` succeeded.
    let rs = unsafe { ComPtr::from_raw(rs_raw as *mut ID3D12RootSignature) }.unwrap();

    let make_cs = |bc: &[u8]| -> Option<ComPtr<ID3D12PipelineState>> {
        let cd = D3D12ComputePipelineStateDesc {
            p_root_signature: rs.as_ptr() as *mut c_void,
            cs: D3D12ShaderBytecode {
                p_shader_bytecode: bc.as_ptr() as *const c_void,
                bytecode_length: bc.len(),
            },
            node_mask: 0,
            cached_pso: D3D12CachedPipelineState {
                p_cached_blob: ptr::null(),
                cached_blob_size_in_bytes: 0,
            },
            flags: 0,
        };
        let mut pso_raw: *mut c_void = ptr::null_mut();
        // SAFETY: `d.dev` and `cd` are valid.
        let hr = unsafe { create_cs(d.dev.as_ptr(), &cd, &IID_ID3D12_PIPELINE_STATE, &mut pso_raw) };
        if hr < 0 || pso_raw.is_null() {
            None
        } else {
            // SAFETY: `create_cs` succeeded.
            unsafe { ComPtr::from_raw(pso_raw as *mut ID3D12PipelineState) }
        }
    };

    let (Some(p_cnt), Some(p_scn), Some(p_sct)) =
        (make_cs(&bin_cnt), make_cs(&bin_scn), make_cs(&bin_sct))
    else {
        return false;
    };

    // Shared persistently mapped READBACK buffer for async live index counts.
    let rb_bytes = u64::from(COMPACT_MAX_COUNT_SLOTS) * 4;
    let mut raw_rb: *mut ID3D12Resource = ptr::null_mut();
    // SAFETY: `d.dev` is live.
    let hr_rb = unsafe {
        create_buf(
            d.dev.as_ptr(),
            D3D12_HEAP_TYPE_READBACK,
            rb_bytes,
            D3D12_RESOURCE_FLAG_NONE,
            D3D12_RESOURCE_STATE_COPY_DEST,
            &mut raw_rb,
        )
    };
    if hr_rb >= 0 && !raw_rb.is_null() {
        // SAFETY: Newly created READBACK buffer.
        if let Some(rb) = unsafe { ComPtr::from_raw(raw_rb) } {
            let mut mapped: *mut c_void = ptr::null_mut();
            let range = D3D12Range {
                begin: 0,
                end: rb_bytes as usize,
            };
            // SAFETY: `rb` is a live READBACK buffer of `rb_bytes`.
            let hr_m = unsafe { ((*(*rb.as_ptr()).vtbl).map)(rb.as_ptr(), 0, &range, &mut mapped) };
            if hr_m >= 0 && !mapped.is_null() {
                d.topo_compactor.count_rb = Some(rb);
                d.topo_compactor.count_rb_ptr = mapped as *const u32;
            }
        }
    }
    d.topo_compactor.rb_slots.reset();

    d.topo_compactor.rs = Some(rs);
    d.topo_compactor.pso_count = Some(p_cnt);
    d.topo_compactor.pso_scan = Some(p_scn);
    d.topo_compactor.pso_scatter = Some(p_sct);
    d.topo_compactor.ok = true;
    true
}

fn internal_sig_layout_fingerprint(
    layout: &CommandSignatureLayout,
    tail_type: u32,
    tail_bytes: u32,
) -> u64 {
    let mut bytes = Vec::with_capacity(32 + layout.prefix_args.len() * 24);
    bytes.extend_from_slice(&layout.byte_stride.to_le_bytes());
    bytes.extend_from_slice(&layout.prefix_bytes.to_le_bytes());
    bytes.extend_from_slice(&tail_type.to_le_bytes());
    bytes.extend_from_slice(&tail_bytes.to_le_bytes());
    bytes.extend_from_slice(&(layout.prefix_args.len() as u32).to_le_bytes());
    for p in &layout.prefix_args {
        bytes.extend_from_slice(&p.typ.to_le_bytes());
        bytes.extend_from_slice(&p.offset.to_le_bytes());
        bytes.extend_from_slice(&p.size.to_le_bytes());
        bytes.extend_from_slice(&p.root_param_index.to_le_bytes());
        bytes.extend_from_slice(&p.dest_offset_dwords.to_le_bytes());
        bytes.extend_from_slice(&p.num_dwords.to_le_bytes());
    }
    fnv1a64(&bytes)
}

/// Pure validation of `ExecuteIndirect` layout/stride/count limits.
fn validate_indirect_layout(
    layout: &CommandSignatureLayout,
    max_count: u32,
) -> Result<(), &'static str> {
    if !layout.supported {
        return Err("firma no soportada");
    }
    if layout.byte_stride < 4
        || layout.byte_stride > MAX_INDIRECT_RECORD_STRIDE
        || (layout.byte_stride & 3) != 0
    {
        return Err("stride de firma fuera de limite/alineacion");
    }
    if max_count > MAX_INDIRECT_COMMANDS {
        return Err("maxCount excede limite practico 4096");
    }
    let mesh_end = u64::from(layout.mesh_offset).saturating_add(12);
    if mesh_end > u64::from(layout.byte_stride) {
        return Err("mesh_offset fuera del record");
    }
    Ok(())
}

/// Pure validation of the active `EmuPso` state for `ExecuteIndirect`.
/// Returns false if the PSO degraded to a dummy/null-VS stand-in or has no
/// usable emulated variant.
#[allow(clippy::too_many_arguments)]
fn indirect_pso_ready(
    rejected: bool,
    cl_gfx_rs: usize,
    pso_game_rs: usize,
    compute_rs: usize,
    gfx_rs: usize,
    emu_indices: [i32; 6],
    has_fast: bool,
    has_fallback: bool,
) -> bool {
    if rejected || pso_game_rs == 0 || cl_gfx_rs != pso_game_rs {
        return false;
    }
    if compute_rs == 0 || gfx_rs == 0 {
        return false;
    }
    if emu_indices.iter().any(|&v| v < 0) {
        return false;
    }
    if !has_fast && !has_fallback {
        return false;
    }
    true
}

static INDIRECT_SKIP_LOGS: AtomicU64 = AtomicU64::new(0);
static INDIRECT_SKIP_COUNT: AtomicU64 = AtomicU64::new(0);

/// Cumulative number of `ExecuteIndirect(DISPATCH_MESH)` draws omitted by the
/// emulation engine (diagnostic/test counter; saturation regressions require
/// this delta to stay `0`).
pub fn debug_indirect_skip_count() -> u64 {
    INDIRECT_SKIP_COUNT.load(Ordering::Relaxed)
}

fn indirect_skip(why: &str) -> bool {
    INDIRECT_SKIP_COUNT.fetch_add(1, Ordering::Relaxed);
    let n = INDIRECT_SKIP_LOGS.fetch_add(1, Ordering::Relaxed);
    if capture_enabled() && (n < 64 || n.is_multiple_of(4096)) {
        capture_log(
            "warn",
            &format!("emu: ExecuteIndirect(DISPATCH_MESH) omitido ({why}); draw saltado"),
        );
    }
    false
}

// SAFETY: `d` is locked, `ops` holds unhooked originals, and `target_rs` is live or null per caller contract.
unsafe fn get_or_create_internal_sig(
    d: &mut EmuDevice,
    ops: &EmuClOps,
    game_sig: *const c_void,
    layout: &CommandSignatureLayout,
    target_rs: *mut ID3D12RootSignature,
    tail_type: u32,
    tail_bytes: u32,
) -> *mut ID3D12CommandSignature {
    // Never return an internal cached pointer when the device cannot create
    // command signatures at all (parity with C++ early capability check).
    let Some(create_sig) = ops.create_command_signature else {
        return ptr::null_mut();
    };
    // SAFETY: `d` is locked; `d.dev` is live; `create_sig` is the unhooked original.
    unsafe {
        internal_sig_cached(
            &mut d.internal_sigs,
            d.dev.as_ptr(),
            create_sig,
            game_sig,
            layout,
            target_rs,
            tail_type,
            tail_bytes,
        )
    }
}

type InternalSigMap =
    HashMap<(usize, usize, u32, u32, u64), ComPtr<ID3D12CommandSignature>>;

#[allow(clippy::too_many_arguments)]
// SAFETY: `dev` must be a live `ID3D12Device*` when a new signature needs to be created;
// `create_sig` is the unhooked original `CreateCommandSignature`.
unsafe fn internal_sig_cached(
    internal_sigs: &mut InternalSigMap,
    dev: *mut ID3D12Device,
    create_sig: FnCreateCommandSignature,
    game_sig: *const c_void,
    layout: &CommandSignatureLayout,
    target_rs: *mut ID3D12RootSignature,
    tail_type: u32,
    tail_bytes: u32,
) -> *mut ID3D12CommandSignature {
    if game_sig.is_null() || target_rs.is_null() || dev.is_null() || !layout.supported {
        return ptr::null_mut();
    }
    match (tail_type, tail_bytes) {
        (D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH, 12)
        | (D3D12_INDIRECT_ARGUMENT_TYPE_DRAW_INDEXED, 20) => {}
        _ => return ptr::null_mut(),
    }
    if layout.num_args == 0
        || layout.num_args > 64
        || layout.prefix_bytes == 0
        || layout.prefix_args.len() + 1 != layout.num_args as usize
    {
        return ptr::null_mut();
    }
    let Some(stride_u64) = u64::from(layout.prefix_bytes).checked_add(u64::from(tail_bytes)) else {
        return ptr::null_mut();
    };
    if stride_u64 == 0
        || stride_u64 > u64::from(MAX_INDIRECT_RECORD_STRIDE)
        || (stride_u64 & 3) != 0
    {
        return ptr::null_mut();
    }
    let stride = stride_u64 as u32;
    let fingerprint = internal_sig_layout_fingerprint(layout, tail_type, tail_bytes);
    let key = (game_sig as usize, target_rs as usize, tail_type, tail_bytes, fingerprint);
    if let Some(existing) = internal_sigs.get(&key) {
        return existing.as_ptr();
    }
    if internal_sigs.len() >= 4096 {
        return ptr::null_mut();
    }
    let mut descs = Vec::with_capacity(layout.prefix_args.len() + 1);
    for p in &layout.prefix_args {
        let data = match IndirectArgType::from_u32(p.typ) {
            Some(IndirectArgType::RootConstant) => D3D12IndirectArgumentDescUnion {
                constant: D3D12IndirectArgConstant {
                    root_parameter_index: p.root_param_index,
                    dest_offset_in_32bit_values: p.dest_offset_dwords,
                    num_32bit_values_to_set: p.num_dwords,
                },
            },
            Some(IndirectArgType::ConstantBufferView) => D3D12IndirectArgumentDescUnion {
                constant_buffer_view: D3D12IndirectArgRootDescriptor {
                    root_parameter_index: p.root_param_index,
                },
            },
            Some(IndirectArgType::ShaderResourceView) => D3D12IndirectArgumentDescUnion {
                shader_resource_view: D3D12IndirectArgRootDescriptor {
                    root_parameter_index: p.root_param_index,
                },
            },
            Some(IndirectArgType::UnorderedAccessView) => D3D12IndirectArgumentDescUnion {
                unordered_access_view: D3D12IndirectArgRootDescriptor {
                    root_parameter_index: p.root_param_index,
                },
            },
            _ => return ptr::null_mut(),
        };
        descs.push(D3D12IndirectArgumentDesc { typ: p.typ, data });
    }
    descs.push(D3D12IndirectArgumentDesc {
        typ: tail_type,
        data: D3D12IndirectArgumentDescUnion {
            constant_buffer_view: D3D12IndirectArgRootDescriptor {
                root_parameter_index: 0,
            },
        },
    });
    let csd = D3D12CommandSignatureDesc {
        byte_stride: stride,
        num_argument_descs: descs.len() as u32,
        p_argument_descs: descs.as_ptr(),
        node_mask: 0,
    };
    let mut raw: *mut c_void = ptr::null_mut();
    // SAFETY: `dev`, `csd`, `descs`, and `target_rs` are valid.
    let hr = unsafe {
        create_sig(
            dev,
            &csd,
            target_rs,
            &IID_ID3D12_COMMAND_SIGNATURE,
            &mut raw,
        )
    };
    if hr < 0 || raw.is_null() {
        return ptr::null_mut();
    }
    // SAFETY: `create_sig` succeeded.
    let Some(sig) = (unsafe { ComPtr::from_raw(raw as *mut ID3D12CommandSignature) }) else {
        return ptr::null_mut();
    };
    let ptr_out = sig.as_ptr();
    internal_sigs.insert(key, sig);
    ptr_out
}

/// Emulates `ExecuteIndirect` when the command signature contains `DISPATCH_MESH`.
///
/// Performs a single command-signature lookup and returns
/// [`ExecuteIndirectOutcome::NotMesh`] immediately when `sig` is not a mesh signature.
///
/// # Safety
/// All COM pointers must be valid per the D3D12 `ExecuteIndirect` contract.
#[allow(clippy::too_many_arguments)]
// SAFETY: Caller guarantees all COM pointers are valid per the `ExecuteIndirect` contract.
pub unsafe fn try_handle_execute_indirect_mesh(
    self_: *mut ID3D12GraphicsCommandList,
    sig: *mut c_void,
    max_count: u32,
    args: *mut ID3D12Resource,
    args_off: u64,
    count_buf: *mut ID3D12Resource,
    count_off: u64,
    ops_provider: impl FnOnce() -> EmuClOps,
) -> ExecuteIndirectOutcome {
    let Some(sig_info) = get_mesh_sig_info(sig) else {
        return ExecuteIndirectOutcome::NotMesh;
    };
    let ops = ops_provider();
    // SAFETY: Caller guarantees all COM pointers are valid.
    let ok = unsafe {
        handle_execute_indirect_mesh_inner(
            self_, &sig_info, sig, max_count, args, args_off, count_buf, count_off, &ops,
        )
    };
    if ok {
        ExecuteIndirectOutcome::Emulated
    } else {
        ExecuteIndirectOutcome::Failed
    }
}

/// Emulates `ExecuteIndirect` when the command signature contains `DISPATCH_MESH`.
///
/// # Safety
/// All COM pointers must be valid per the D3D12 `ExecuteIndirect` contract.
#[allow(clippy::too_many_arguments)]
// SAFETY: Caller guarantees all COM pointers are valid per the `ExecuteIndirect` contract.
pub unsafe fn handle_execute_indirect_mesh(
    self_: *mut ID3D12GraphicsCommandList,
    sig: *mut c_void,
    max_count: u32,
    args: *mut ID3D12Resource,
    args_off: u64,
    count_buf: *mut ID3D12Resource,
    count_off: u64,
    ops: &EmuClOps,
) -> bool {
    let Some(sig_info) = get_mesh_sig_info(sig) else {
        return false;
    };
    // SAFETY: Caller guarantees all COM pointers are valid.
    unsafe {
        handle_execute_indirect_mesh_inner(
            self_, &sig_info, sig, max_count, args, args_off, count_buf, count_off, ops,
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct IndirectVariantBinding {
    /// CBV root constants bound at `emu_off_compute` / `emu_off_gfx`.
    pub off: [u32; 6],
    /// VA of the CBV upload buffer for `off`.
    pub off_va: u64,
    /// SRV VA bound at `emu_args_gfx` (VS params record for FAST).
    pub gfx_args_va: u64,
}

/// Pure binding plan for one ExecuteIndirect record:
/// - FAST (`ei_is_fast`): marker CBV `[0,0,0,1,0,0]` at `marker_va` (dword3
///   non-zero lets the VS take the magic-divide path) and SRV bound to the
///   shared 32-byte params record the CS wrote at
///   `scratch_item_va + K_EMU_VS_PARAMS_OFFSET`;
/// - FALLBACK: zero CBV `[0;6]` at `zero_va` and SRV bound to the raw
///   12-byte indirect record at `mesh_vak`.
pub(crate) fn indirect_fast_binding(
    ei_is_fast: bool,
    zero_va: u64,
    marker_va: u64,
    scratch_item_va: u64,
    mesh_vak: u64,
) -> IndirectVariantBinding {
    if ei_is_fast {
        IndirectVariantBinding {
            off: [0, 0, 0, 1, 0, 0],
            off_va: marker_va,
            gfx_args_va: scratch_item_va + u64::from(K_EMU_VS_PARAMS_OFFSET),
        }
    } else {
        IndirectVariantBinding {
            off: [0; 6],
            off_va: zero_va,
            gfx_args_va: mesh_vak,
        }
    }
}

#[allow(clippy::too_many_arguments)]
// SAFETY: Caller guarantees all COM pointers are valid per the `ExecuteIndirect` contract and `ops` are unhooked originals.
unsafe fn handle_execute_indirect_mesh_inner(
    self_: *mut ID3D12GraphicsCommandList,
    sig_info: &MeshSigInfo,
    sig: *mut c_void,
    max_count: u32,
    args: *mut ID3D12Resource,
    args_off: u64,
    count_buf: *mut ID3D12Resource,
    count_off: u64,
    ops: &EmuClOps,
) -> bool {
    if self_.is_null() {
        return indirect_skip("self nulo");
    }
    if max_count == 0 {
        return true;
    }
    let layout = &sig_info.layout;
    if let Err(why) = validate_indirect_layout(layout, max_count) {
        return indirect_skip(why);
    }
    if args.is_null() {
        return indirect_skip("argument buffer nulo");
    }
    if (args_off & 3) != 0 {
        return indirect_skip("ArgumentBufferOffset no alineado a 4");
    }
    let mut args_desc = D3D12ResourceDesc::default();
    // SAFETY: `args` is live; MSVC x64 hidden out-ptr ABI.
    unsafe {
        ((*(*args).vtbl).get_desc)(args, &mut args_desc);
    }
    if args_desc.dimension != D3D12_RESOURCE_DIMENSION_BUFFER {
        return indirect_skip("argument buffer no es buffer");
    }
    if !compute_indirect_batch_range(args_off, max_count, layout.byte_stride, args_desc.width).ok {
        return indirect_skip("argument buffer rango invalido");
    }
    // SAFETY: Buffer resource yields GPU VA.
    let args_va0 = unsafe { ((*(*args).vtbl).get_gpu_virtual_address)(args) };
    if args_va0 == 0 {
        return indirect_skip("argument buffer sin GPU VA");
    }
    // SAFETY: `args` is live.
    let Some(args_heap) = (unsafe { query_heap_type(args) }) else {
        return indirect_skip("argument buffer heap desconocido");
    };
    if args_heap == D3D12_HEAP_TYPE_READBACK {
        return indirect_skip("argument buffer en readback heap");
    }

    let mut count_va0 = 0u64;
    let mut count_heap = D3D12_HEAP_TYPE_DEFAULT;
    if !count_buf.is_null() {
        if (count_off & 3) != 0 {
            return indirect_skip("CountBufferOffset no alineado a 4");
        }
        let mut cd = D3D12ResourceDesc::default();
        // SAFETY: `count_buf` is live.
        unsafe {
            ((*(*count_buf).vtbl).get_desc)(count_buf, &mut cd);
        }
        if cd.dimension != D3D12_RESOURCE_DIMENSION_BUFFER
            || count_off.checked_add(4).is_none_or(|end| end > cd.width)
        {
            return indirect_skip("count buffer rango invalido");
        }
        // SAFETY: Buffer resource yields GPU VA.
        count_va0 = unsafe { ((*(*count_buf).vtbl).get_gpu_virtual_address)(count_buf) };
        if count_va0 == 0 {
            return indirect_skip("count buffer sin GPU VA");
        }
        // SAFETY: `count_buf` is live.
        let Some(ch) = (unsafe { query_heap_type(count_buf) }) else {
            return indirect_skip("count buffer heap desconocido");
        };
        if ch == D3D12_HEAP_TYPE_READBACK {
            return indirect_skip("count buffer en readback heap");
        }
        count_heap = ch;
    }

    let (
        Some(resource_barrier),
        Some(set_pso),
        Some(set_cmp_rs),
        Some(set_gfx_rs),
        Some(set_cmp_uav),
        Some(set_cmp_srv),
        Some(set_cmp_consts),
        Some(set_gfx_srv),
        Some(_set_gfx_consts),
        Some(set_ib),
        Some(set_topo),
        Some(exec_indirect),
        Some(copy_buf),
    ) = (
        ops.resource_barrier,
        ops.set_pipeline_state,
        ops.set_compute_rs,
        ops.set_graphics_rs,
        ops.set_compute_uav,
        ops.set_compute_srv,
        ops.set_compute_consts,
        ops.set_graphics_srv,
        ops.set_graphics_consts,
        ops.ia_set_index_buffer,
        ops.ia_set_primitive_topology,
        ops.execute_indirect,
        ops.copy_buffer_region,
    )
    else {
        return indirect_skip("EmuClOps incompleto");
    };

    let Some(cl_arc) = get_cl_state(self_ as usize) else {
        return indirect_skip("sin ClState");
    };
    let Ok(mut s) = cl_arc.lock() else {
        return indirect_skip("ClState lock fallo");
    };
    let pso_cell = if s.emu_pso_cell != 0
        && s.emu_pso_key == s.pso
        && s.emu_pso_gen == pso_map_generation()
    {
        // SAFETY: cached leaked `'static Mutex<EmuPso>` with matching key/gen.
        unsafe { &*(s.emu_pso_cell as *const Mutex<EmuPso>) }
    } else {
        let Some(c) = find_emu_pso(s.pso) else {
            return indirect_skip("PSO no emulado");
        };
        s.emu_pso_key = s.pso;
        s.emu_pso_cell = c as *const Mutex<EmuPso> as usize;
        s.emu_pso_gen = pso_map_generation();
        c
    };
    let dev_ops = EmuDeviceOps {
        create_compute_pso: ops.create_compute_pso,
        create_gfx_pso: ops.create_gfx_pso,
        create_buffer: ops.create_buffer,
        create_root_signature: ops.create_root_signature,
        create_command_signature: ops.create_command_signature,
    };
    let ds: &'static EmuDeviceSlot = if s.emu_device_slot != 0 {
        // SAFETY: `emu_device_slot` is a leaked `&'static EmuDeviceSlot` stored for this CL's device.
        unsafe { &*(s.emu_device_slot as *const EmuDeviceSlot) }
    } else {
        // SAFETY: `self_` is live and `ID3D12GraphicsCommandList` inherits `ID3D12DeviceChild`.
        let raw_dev = unsafe { get_device_from_cl(self_ as *mut ID3D12GraphicsCommandList6) };
        if raw_dev.is_null() {
            return false;
        }
        // SAFETY: Release ref on drop.
        let dev_guard = unsafe { ComPtr::from_raw(raw_dev) }.unwrap();
        // SAFETY: `dev_guard` is live.
        let Some(slot) = (unsafe { get_or_create_emu_device(dev_guard.as_ptr(), &dev_ops) }) else {
            return false;
        };
        s.emu_device_slot = slot as *const EmuDeviceSlot as usize;
        slot
    };
    let Ok(_rec_guard) = ds.record_mu.lock() else {
        return false;
    };
    let Ok(mut d) = ds.inner.lock() else {
        return false;
    };
    if d.multi_queue_disabled.load(Ordering::Acquire) {
        return false;
    }
    s.emu_device = d.key;
    if !s.pending_dispatches.is_empty() {
        // SAFETY: `self_` is live and device locks are held; preserve strict order before ExecuteIndirect.
        unsafe { flush_pending_dispatches_locked(self_.cast::<ID3D12GraphicsCommandList>(), &mut s, &mut d, ops) };
    }
    let Ok(mut e) = pso_cell.lock() else {
        return indirect_skip("EmuPso lock fallo");
    };
    if !indirect_pso_ready(
        e.rejected,
        s.gfx.rs,
        e.game_rs,
        e.compute_rs as usize,
        e.gfx_rs as usize,
        [
            e.emu_uav,
            e.emu_srv,
            e.emu_args_gfx,
            e.emu_args_compute,
            e.emu_off_gfx,
            e.emu_off_compute,
        ],
        e.fast.available,
        e.fallback.available,
    ) {
        return indirect_skip("PSO degradado/sin variante o root signature no coincide");
    }
    if e.off_is_cbv && (ops.set_compute_cbv.is_none() || ops.set_graphics_cbv.is_none()) {
        return indirect_skip("off_is_cbv sin setters CBV");
    }
    if !e.gfx_cbv_shrink.is_empty() && ops.set_graphics_cbv.is_none() {
        return indirect_skip("gfx_cbv_shrink sin setter CBV");
    }
    if sig_info.root_sig != 0 && sig_info.root_sig != e.game_rs {
        return indirect_skip("root signature de firma no coincide con el PSO");
    }

    let has_prefix = layout.has_prefix_args;
    if has_prefix {
        if sig_info.root_sig == 0 || sig_info.root_sig != e.game_rs {
            return indirect_skip("firma con prefijos sin pRootSignature coincidente");
        }
        if validate_prefix_args_against_root_params(layout, &e.rs_param_sig_info) != "ok" {
            return indirect_skip("prefijos incompatibles con root signature");
        }
    }

    let mut sel = evaluate_variant_selection(&s, &e);
    if (sel.choice != VariantChoice::Fast || !e.fast.available)
        && !e.fallback.available
        && e.deferred_fallback.is_some()
    {
        // SAFETY: Serialized by `rec_guard`.
        if unsafe { ensure_fallback_variant(&mut e, &dev_ops) } {
            sel = evaluate_variant_selection(&s, &e);
        }
    }
    if sel.choice == VariantChoice::None {
        return indirect_skip("sin variante FAST/FALLBACK valida");
    }
    let use_fb_for_prefix = has_prefix && sel.choice == VariantChoice::Fast && e.fast.compacted;
    if use_fb_for_prefix && !e.fallback.available && e.deferred_fallback.is_some() {
        // SAFETY: Serialized by `rec_guard`.
        let _ = unsafe { ensure_fallback_variant(&mut e, &dev_ops) };
    }
    let v = if use_fb_for_prefix || sel.choice == VariantChoice::Fallback {
        &e.fallback
    } else {
        &e.fast
    };
    if !v.available || (use_fb_for_prefix && (v.compacted || v.index_r16)) {
        return indirect_skip("variante seleccionada invalida");
    }
    if v.cs.is_none() || v.gfx.is_none() || v.max_groups == 0 || v.max_prims == 0 {
        return indirect_skip("variante seleccionada incompleta");
    }
    if d.scratch.is_none()
        || d.scratch_va == 0
        || d.zero_blob.is_none()
        || d.zero_va == 0
        || d.indirect_marker_va == 0
        || d.dispatch_sig.is_none()
        || d.draw_indexed_sig.is_none()
    {
        return indirect_skip("recursos emu/command signatures internas no disponibles");
    }
    if e.has_as && (e.as_cs_pso.is_none() || d.as_dispatch_arg_buf.is_none()) {
        return indirect_skip("variante AS+MS incompleta");
    }

    if !count_buf.is_null() {
        if indirect_norm_range(max_count, layout.byte_stride, INDIRECT_NORM_BYTES).is_none() {
            return indirect_skip("registros exceden buffer normalizado");
        }
        // SAFETY: `d` is locked and `ops` are unhooked originals.
        if unsafe { !ensure_norm_buffer(&mut d, ops) || !ensure_count_prepass(&mut d, ops) } {
            return indirect_skip("norm buffer / count prepass no disponible");
        }
        if d.norm_buf.is_none()
            || d.norm_va == 0
            || d.count_prep_rs.is_none()
            || d.count_prep_pso.is_none()
            || ops.dispatch.is_none()
        {
            return indirect_skip("count prepass incompleto");
        }
    }
    if has_prefix {
        if u64::from(layout.prefix_bytes) + DRAW_INDEXED_ARG_BYTES > INDIRECT_DRAW_REC_BYTES {
            return indirect_skip("prefijo excede buffer draw-record");
        }
        // SAFETY: `d` is locked and `ops` are unhooked originals.
        if unsafe { !ensure_draw_rec_buffer(&mut d, ops) } {
            return indirect_skip("buffer draw-record combinado no disponible");
        }
        if d.draw_rec_buf.is_none() {
            return indirect_skip("draw_rec_buf no disponible");
        }
    }

    let cs_sig = if has_prefix {
        // SAFETY: `d` is locked and `ops` are unhooked originals.
        let p = unsafe {
            get_or_create_internal_sig(
                &mut d,
                ops,
                sig,
                layout,
                e.compute_rs,
                D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH,
                12,
            )
        };
        if p.is_null() {
            return indirect_skip("firma interna CS con prefijos no disponible");
        }
        p
    } else {
        d.dispatch_sig.as_ref().unwrap().as_ptr()
    };
    let prefix_draw_sig = if has_prefix && !v.compacted {
        // SAFETY: `d` is locked and `ops` are unhooked originals.
        let p = unsafe {
            get_or_create_internal_sig(
                &mut d,
                ops,
                sig,
                layout,
                e.gfx_rs,
                D3D12_INDIRECT_ARGUMENT_TYPE_DRAW_INDEXED,
                20,
            )
        };
        if p.is_null() {
            return indirect_skip("firma interna draw con prefijos no disponible");
        }
        p
    } else {
        ptr::null_mut()
    };

    // Reserve 1 upload ring slot for state commit / reset tracking (same
    // multi-block growth/reuse logic as `DispatchMesh`).
    // SAFETY: `self_`/`d` device locks are held and `ops` are unhooked originals.
    let reserved_slot = unsafe { reserve_one_upload_slot(&mut d, &mut s, ops) };
    if !reserved_slot {
        return indirect_skip("upload ring sin slot para estado ExecuteIndirect");
    }
    s.emu_device = d.key;

    let cl = self_;
    // GPU-side count normalization pre-pass
    if !count_buf.is_null() {
        set_emu_active(&mut s, true);
        s.compute_state_dirty = true;
        s.emu_bound_compute_rs = 0;
        s.emu_bound_args_ver = 0;
        s.emu_bound_off_valid = false;
        let norm_res = d.norm_buf.as_ref().unwrap().as_ptr() as *mut c_void;
        let same_res = count_buf == args;
        // SAFETY: `cl` is live; barriers preserve game buffer states.
        unsafe {
            if args_heap != D3D12_HEAP_TYPE_UPLOAD {
                let tb = make_transition(
                    args as *mut c_void,
                    D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT,
                    D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
                );
                resource_barrier(cl, 1, &tb);
            }
            if count_heap != D3D12_HEAP_TYPE_UPLOAD && !same_res {
                let tb = make_transition(
                    count_buf as *mut c_void,
                    D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT,
                    D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
                );
                resource_barrier(cl, 1, &tb);
            }
            s.emu_touched_norm = true;
            s.emu_norm_state_after = d.norm_state;
            if d.norm_state != D3D12_RESOURCE_STATE_UNORDERED_ACCESS {
                let tb = make_transition(
                    norm_res,
                    d.norm_state,
                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                );
                resource_barrier(cl, 1, &tb);
                d.norm_state = D3D12_RESOURCE_STATE_UNORDERED_ACCESS;
                s.emu_norm_state_after = d.norm_state;
            } else {
                let ub = make_uav_barrier(norm_res);
                resource_barrier(cl, 1, &ub);
            }
            set_cmp_rs(cl, d.count_prep_rs.as_ref().unwrap().as_ptr() as *mut c_void);
            trace_rs_event(
                cl,
                "emu_cs_rs",
                false,
                d.count_prep_rs.as_ref().unwrap().as_ptr() as *mut c_void,
            );
            set_pso(cl, d.count_prep_pso.as_ref().unwrap().as_ptr() as *mut c_void);
            s.emu_bound_gfx_pso = d.count_prep_pso.as_ref().unwrap().as_ptr() as usize;
            set_cmp_srv(cl, 1, args_va0 + args_off);
            set_cmp_srv(cl, 2, count_va0 + count_off);
            set_cmp_uav(cl, 3, d.norm_va);
            if let Some(dispatch) = ops.dispatch {
                let mut base = 0u32;
                while base < max_count {
                    let rem = max_count - base;
                    let groups =
                        count_prep_chunk_groups(rem, INDIRECT_COUNT_THREADS, INDIRECT_COUNT_MAX_GROUPS);
                    if groups == 0 {
                        break;
                    }
                    let params = [max_count, base, layout.byte_stride, 0u32];
                    set_cmp_consts(cl, 0, 4, params.as_ptr() as *const c_void, 0);
                    dispatch(cl, groups, 1, 1);
                    let step = (u64::from(groups) * u64::from(INDIRECT_COUNT_THREADS)).min(u64::from(rem)) as u32;
                    base += step;
                    if base < max_count {
                        let ub = make_uav_barrier(norm_res);
                        resource_barrier(cl, 1, &ub);
                    }
                }
            }
            let tb_done = make_transition(
                norm_res,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                K_NORM_READ_STATE,
            );
            resource_barrier(cl, 1, &tb_done);
            d.norm_state = K_NORM_READ_STATE;
            s.emu_norm_state_after = d.norm_state;

            if args_heap != D3D12_HEAP_TYPE_UPLOAD {
                let tb = make_transition(
                    args as *mut c_void,
                    D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
                    D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT,
                );
                resource_barrier(cl, 1, &tb);
            }
            if count_heap != D3D12_HEAP_TYPE_UPLOAD && !same_res {
                let tb = make_transition(
                    count_buf as *mut c_void,
                    D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
                    D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT,
                );
                resource_barrier(cl, 1, &tb);
            }
        }
    }

    // When `count_buf` is null the emulated CS/AS reads the argument buffer
    // through its root SRV (`NON_PIXEL_SHADER_RESOURCE`) while the command
    // processor consumes the same records as INDIRECT_ARGUMENT; prefix copies
    // additionally read it as COPY_SOURCE. Keep the combined state for the
    // whole emulated loop and restore INDIRECT_ARGUMENT only after the loop.
    let args_read_state = indirect_args_read_state(count_buf.is_null(), has_prefix, args_heap);

    let (src_res, src_va, src_base) = if !count_buf.is_null() {
        (
            d.norm_buf.as_ref().unwrap().as_ptr() as *mut c_void,
            d.norm_va,
            0u64,
        )
    } else {
        (args as *mut c_void, args_va0, args_off)
    };

    let scratch_res = d.scratch.as_ref().unwrap().as_ptr() as *mut c_void;
    let scratch_root_va = d.scratch_va;
    let zero_res = d.zero_blob.as_ref().unwrap().as_ptr() as *mut c_void;
    let draw_sig = d.draw_indexed_sig.as_ref().unwrap().as_ptr() as *mut c_void;
    let disp_sig = d.dispatch_sig.as_ref().unwrap().as_ptr() as *mut c_void;
    let ei_is_fast = !use_fb_for_prefix && sel.choice == VariantChoice::Fast;
    let ei_scratch_base = if e.has_as {
        if !ensure_cl_as_owner(&mut d, &mut s) {
            return indirect_skip("AS scratch exclusivo ocupado por otra CL");
        }
        0u64
    } else {
        let idx_elem_bytes = if v.index_r16 { 2u64 } else { 4u64 };
        let groups_bound = u64::from(v.max_groups).max(1);
        let draw_args_bytes = if v.compacted {
            groups_bound.saturating_mul(DRAW_INDEXED_ARG_BYTES)
        } else {
            0
        };
        let used_idx_bytes = (groups_bound
            .saturating_mul(u64::from(v.max_prims))
            .saturating_mul(if e.is_line { 2 } else { 3 })
            .saturating_mul(idx_elem_bytes)
            .max(draw_args_bytes)
            .saturating_add(255))
            & !255;
        let used_vtx_bytes = if ei_is_fast {
            0
        } else if v.max_verts > 0 && v.vertex_bytes > 0 {
            groups_bound
                .saturating_mul(u64::from(v.max_verts))
                .saturating_mul(u64::from(v.vertex_bytes))
        } else {
            0
        };
        // SAFETY: device locks are held.
        let Some(alloc) = (unsafe {
            alloc_cl_scratch_item(
                &mut d,
                &mut s,
                ei_is_fast,
                used_idx_bytes.max(256),
                u64::from(v.idx_region),
                used_vtx_bytes,
                v.compacted,
                u64::from(v.vertex_bytes),
            )
        }) else {
            return indirect_skip("scratch sin hueco para ExecuteIndirect");
        };
        alloc.base_offset
    };
    let scratch_item_va = scratch_root_va + ei_scratch_base;
    let mut scratch_state = s.emu_scratch_state;

    let ib_fmt = if v.index_r16 {
        DXGI_FORMAT_R16_UINT
    } else {
        DXGI_FORMAT_R32_UINT
    };
    let need_compute_rs = !s.emu_active || s.emu_bound_compute_rs != e.compute_rs as usize;
    let need_gfx_rs = !s.emu_active || s.emu_bound_gfx_rs != e.gfx_rs as usize;
    let need_rs_or_args = need_compute_rs || need_gfx_rs || s.emu_bound_args_ver != s.state_ver;
    let need_scratch = !s.emu_active || s.emu_bound_scratch_va != scratch_item_va;
    let need_topo = !s.emu_active || !s.emu_bound_topo_tri;
    let need_ib = !s.emu_active
        || s.emu_bound_scratch_va != scratch_item_va
        || s.emu_bound_ib_size != v.idx_region
        || s.emu_bound_ib_fmt != ib_fmt;
    let shrink_vas = if need_rs_or_args && !e.gfx_cbv_shrink.is_empty() {
        let snap = s.gfx.clone();
        // SAFETY: device locks are held and `ops` are unhooked originals.
        match unsafe {
            upload_shrink_cb_plan(
                &mut d,
                &mut s,
                ops,
                &snap,
                &e.gfx_param_map,
                &e.gfx_cbv_shrink,
            )
        } {
            Some(v) => v,
            None => return indirect_skip("upload ring sin slot para CBV shrink"),
        }
    } else {
        Vec::new()
    };

    if let Some(st) = args_read_state {
        let tb = make_transition(
            args as *mut c_void,
            D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT,
            st,
        );
        // SAFETY: `cl` and `args` are live; all fallible allocations already succeeded.
        unsafe { resource_barrier(cl, 1, &tb) };
    }

    set_emu_active(&mut s, true);
    s.compute_state_dirty = true;
    s.graphics_state_dirty = true;
    let mut last_cmp_args = core::mem::take(&mut s.emu_bound_cmp_args);
    let mut last_gfx_args = core::mem::take(&mut s.emu_bound_gfx_args);
    // SAFETY: `cl` is live and all `ops` are unhooked originals.
    unsafe {
        if need_compute_rs {
            set_cmp_rs(cl, e.compute_rs as *mut c_void);
            trace_rs_event(cl, "emu_cs_rs", false, e.compute_rs as *mut c_void);
            s.emu_bound_compute_rs = e.compute_rs as usize;
            s.emu_bound_off_valid = false;
            last_cmp_args.clear();
        }
        if need_rs_or_args {
            bind_root_args_tracked(
                cl,
                ops,
                &s.gfx,
                false,
                Some(&*e.compute_param_map),
                &mut last_cmp_args,
            );
        }
        if need_compute_rs || need_scratch {
            set_cmp_uav(cl, e.emu_uav as u32, scratch_item_va);
        }
        if need_gfx_rs {
            set_gfx_rs(cl, e.gfx_rs as *mut c_void);
            trace_rs_event(cl, "emu_gfx_rs", true, e.gfx_rs as *mut c_void);
            s.emu_bound_gfx_rs = e.gfx_rs as usize;
            s.emu_bound_off_valid = false;
            last_gfx_args.clear();
        }
        if need_rs_or_args {
            bind_gfx_root_args_shrink_tracked(
                cl,
                ops,
                &s.gfx,
                &e.gfx_param_map,
                &e.gfx_cbv_shrink,
                &shrink_vas,
                &mut last_gfx_args,
            );
            s.emu_bound_args_ver = s.state_ver;
        }
        if need_gfx_rs || need_scratch {
            set_gfx_srv(cl, e.emu_srv as u32, scratch_item_va);
        }
        if need_scratch {
            s.emu_bound_scratch_va = scratch_item_va;
        }
        if e.is_line {
            set_topo(cl, D3D_PRIMITIVE_TOPOLOGY_LINELIST);
            s.emu_bound_topo_tri = false;
        } else if need_topo {
            set_topo(cl, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            s.emu_bound_topo_tri = true;
        }
        if need_ib {
            let ibv = D3D12IndexBufferView {
                buffer_location: scratch_item_va,
                size_in_bytes: v.idx_region,
                format: ib_fmt,
            };
            set_ib(cl, &ibv);
            s.emu_bound_ib_size = v.idx_region;
            s.emu_bound_ib_fmt = ib_fmt;
        }
    }
    s.emu_bound_cmp_args = last_cmp_args;
    s.emu_bound_gfx_args = last_gfx_args;

    let zero_va = d.zero_va;
    let marker_va = d.indirect_marker_va;
    let v_cs = v.cs.as_ref().unwrap().as_ptr() as *mut c_void;
    let v_gfx = v.gfx.as_ref().unwrap().as_ptr() as *mut c_void;

    for k in 0..max_count {
        let offk = src_base + u64::from(k) * u64::from(layout.byte_stride);
        let mesh_vak = src_va + offk + u64::from(layout.mesh_offset);
        let bind = indirect_fast_binding(
            ei_is_fast,
            zero_va,
            marker_va,
            scratch_item_va,
            mesh_vak,
        );
        let off_bind = bind.off;
        let off_bind_va = bind.off_va;
        let gfx_args_vak = bind.gfx_args_va;

        // SAFETY: `cl` is live; barriers keep scratch and auxiliary buffers consistent.
        unsafe {
            if scratch_state != D3D12_RESOURCE_STATE_COPY_DEST {
                let tb = make_transition(scratch_res, scratch_state, D3D12_RESOURCE_STATE_COPY_DEST);
                resource_barrier(cl, 1, &tb);
                scratch_state = D3D12_RESOURCE_STATE_COPY_DEST;
            }
            copy_buf(
                cl,
                scratch_res,
                ei_scratch_base + u64::from(K_DRAW_ARGS_OFFSET),
                zero_res,
                0,
                4,
            );
            if e.has_as {
                copy_buf(
                    cl,
                    scratch_res,
                    ei_scratch_base + u64::from(K_AS_HEADER_OFFSET),
                    zero_res,
                    0,
                    32,
                );
            }
            if v.compacted {
                copy_buf(
                    cl,
                    scratch_res,
                    ei_scratch_base + u64::from(K_INDIRECT_COUNT_OFFSET),
                    zero_res,
                    0,
                    4,
                );
            }

            let tb_uav = make_transition(
                scratch_res,
                scratch_state,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            );
            resource_barrier(cl, 1, &tb_uav);
            scratch_state = D3D12_RESOURCE_STATE_UNORDERED_ACCESS;

            let need_zero = !s.emu_bound_off_valid || s.emu_bound_off != off_bind;
            if e.has_as {
                let as_pso = e.as_cs_pso.as_ref().unwrap().as_ptr() as *mut c_void;
                let as_arg = d.as_dispatch_arg_buf.as_ref().unwrap().as_ptr() as *mut c_void;
                set_pso(cl, as_pso);
                s.emu_bound_gfx_pso = as_pso as usize;
                set_cmp_srv(cl, e.emu_args_compute as u32, mesh_vak);
                if need_zero {
                    let _ = bind_compute_off(
                        cl,
                        ops,
                        e.emu_off_compute as u32,
                        &off_bind,
                        off_bind_va,
                        e.off_is_cbv,
                    );
                }
                exec_indirect(cl, cs_sig as *mut c_void, 1, src_res, offk, ptr::null_mut(), 0);

                let mut bars = [make_transition(
                    scratch_res,
                    scratch_state,
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                ); 2];
                let mut nb = 1u32;
                if d.as_dispatch_arg_state != D3D12_RESOURCE_STATE_COPY_DEST {
                    bars[1] = make_transition(
                        as_arg,
                        d.as_dispatch_arg_state,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                    );
                    nb = 2;
                }
                resource_barrier(cl, nb, bars.as_ptr());
                scratch_state = D3D12_RESOURCE_STATE_COPY_SOURCE;
                d.as_dispatch_arg_state = D3D12_RESOURCE_STATE_COPY_DEST;

                copy_buf(
                    cl,
                    as_arg,
                    0,
                    scratch_res,
                    ei_scratch_base + u64::from(K_AS_DISPATCH_ARGS_OFFSET),
                    12,
                );

                let bars2 = [
                    make_transition(
                        scratch_res,
                        scratch_state,
                        D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                    ),
                    make_transition(
                        as_arg,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                        D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT,
                    ),
                ];
                resource_barrier(cl, 2, bars2.as_ptr());
                scratch_state = D3D12_RESOURCE_STATE_UNORDERED_ACCESS;
                d.as_dispatch_arg_state = D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT;

                set_pso(cl, v_cs);
                s.emu_bound_gfx_pso = v_cs as usize;
                set_cmp_srv(cl, e.emu_args_compute as u32, mesh_vak);
                exec_indirect(cl, disp_sig, 1, as_arg, 0, ptr::null_mut(), 0);
            } else {
                set_pso(cl, v_cs);
                s.emu_bound_gfx_pso = v_cs as usize;
                set_cmp_srv(cl, e.emu_args_compute as u32, mesh_vak);
                if need_zero {
                    let _ = bind_compute_off(
                        cl,
                        ops,
                        e.emu_off_compute as u32,
                        &off_bind,
                        off_bind_va,
                        e.off_is_cbv,
                    );
                }
                exec_indirect(cl, cs_sig as *mut c_void, 1, src_res, offk, ptr::null_mut(), 0);
            }

            let tb_rd = make_transition(
                scratch_res,
                scratch_state,
                K_SCRATCH_READ,
            );
            resource_barrier(cl, 1, &tb_rd);
            scratch_state = K_SCRATCH_READ;

            set_pso(cl, v_gfx);
            s.emu_bound_gfx_pso = v_gfx as usize;
            set_gfx_srv(cl, e.emu_args_gfx as u32, gfx_args_vak);
            if need_zero {
                let _ = bind_graphics_off(
                    cl,
                    ops,
                    e.emu_off_gfx as u32,
                    &off_bind,
                    off_bind_va,
                    e.off_is_cbv,
                );
                s.emu_bound_off_valid = true;
                s.emu_bound_off = off_bind;
            }
            if has_prefix {
                s.emu_bound_args_ver = 0;
            }
            if v.compacted {
                exec_indirect(
                    cl,
                    draw_sig,
                    K_MAX_FAST_GROUPS,
                    scratch_res,
                    ei_scratch_base + u64::from(K_DRAW_ARGS_OFFSET),
                    scratch_res,
                    ei_scratch_base + u64::from(K_INDIRECT_COUNT_OFFSET),
                );
            } else if has_prefix {
                let draw_rec = d.draw_rec_buf.as_ref().unwrap().as_ptr() as *mut c_void;
                s.emu_touched_draw_rec = true;
                s.emu_draw_rec_state_after = d.draw_rec_state;
                if d.draw_rec_state != D3D12_RESOURCE_STATE_COPY_DEST {
                    let tb = make_transition(
                        draw_rec,
                        d.draw_rec_state,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                    );
                    resource_barrier(cl, 1, &tb);
                    d.draw_rec_state = D3D12_RESOURCE_STATE_COPY_DEST;
                    s.emu_draw_rec_state_after = d.draw_rec_state;
                }
                copy_buf(cl, draw_rec, 0, src_res, offk, u64::from(layout.prefix_bytes));
                copy_buf(
                    cl,
                    draw_rec,
                    u64::from(layout.prefix_bytes),
                    scratch_res,
                    ei_scratch_base + u64::from(K_DRAW_ARGS_OFFSET),
                    DRAW_INDEXED_ARG_BYTES,
                );
                let tb_dr = make_transition(
                    draw_rec,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT,
                );
                resource_barrier(cl, 1, &tb_dr);
                d.draw_rec_state = D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT;
                s.emu_draw_rec_state_after = d.draw_rec_state;
                exec_indirect(
                    cl,
                    prefix_draw_sig as *mut c_void,
                    1,
                    draw_rec,
                    0,
                    src_res,
                    offk + u64::from(layout.mesh_offset),
                );
            } else {
                exec_indirect(
                    cl,
                    draw_sig,
                    1,
                    scratch_res,
                    ei_scratch_base + u64::from(K_DRAW_ARGS_OFFSET),
                    src_res,
                    offk + u64::from(layout.mesh_offset),
                );
            }
        }
    }

    if let Some(st) = args_read_state {
        let tb = make_transition(
            args as *mut c_void,
            st,
            D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT,
        );
        // SAFETY: `cl` and `args` are live.
        unsafe { resource_barrier(cl, 1, &tb) };
    }

    s.emu_scratch_state = scratch_state;
    if capture_enabled() {
        capture_log(
            "info",
            &format!(
                "DispatchMesh emulado variant={} indirect=1 has_as={} is_line={}",
                if !use_fb_for_prefix && sel.choice == VariantChoice::Fast { "FAST" } else { "FALLBACK" },
                e.has_as,
                e.is_line
            ),
        );
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_emu_pso_handles_null_and_unknown_o1() {
        assert!(!is_emu_pso(ptr::null_mut()));
        assert!(!is_emu_pso(0x1234_5678usize as *mut c_void));
    }

    #[test]
    fn mesh_command_signature_registration_and_invalidation() {
        let fake_sig = 0xCAFE_BABEusize as *mut c_void;
        let arg = D3D12IndirectArgumentDesc {
            typ: mh_d3d12_raw::types::D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH_MESH,
            data: D3D12IndirectArgumentDescUnion {
                constant_buffer_view: D3D12IndirectArgRootDescriptor {
                    root_parameter_index: 0,
                },
            },
        };
        let desc = D3D12CommandSignatureDesc {
            byte_stride: 12,
            num_argument_descs: 1,
            p_argument_descs: &arg,
            node_mask: 0,
        };
        // SAFETY: `desc` and `arg` are valid stack structs.
        unsafe {
            register_command_signature(fake_sig, &desc, ptr::null_mut(), true);
            assert!(is_mesh_command_signature(fake_sig));
            let info = get_mesh_sig_info(fake_sig).unwrap();
            assert!(info.layout.supported);
            assert!(info.layout.simple);

            register_command_signature(fake_sig, ptr::null(), ptr::null_mut(), false);
            assert!(!is_mesh_command_signature(fake_sig));
        }
    }

    #[test]
    fn standin_policy_prefers_fast_gfx_then_fallback_order() {
        let candidates = vec![
            (StandInCandidate::FallbackGfx, 0x500),
            (StandInCandidate::FastGfx, 0x100),
            (StandInCandidate::FastCs, 0x200),
        ];
        assert_eq!(
            choose_standin_policy(&candidates, |_| false),
            StandinPolicyChoice::Real(StandInCandidate::FastGfx, 0x100)
        );
        assert_eq!(
            choose_standin_policy(&candidates, |addr| addr == 0x100),
            StandinPolicyChoice::Real(StandInCandidate::FastCs, 0x200)
        );
    }

    #[test]
    fn standin_policy_collision_skips_and_falls_back_to_dummy() {
        let candidates = vec![
            (StandInCandidate::FastGfx, 0x100),
            (StandInCandidate::FastCs, 0x200),
            (StandInCandidate::Tier0Gfx, 0),
        ];
        // A colliding pointer is skipped in favour of the next valid candidate.
        assert_eq!(
            choose_standin_policy(&candidates, |addr| addr == 0x100),
            StandinPolicyChoice::Real(StandInCandidate::FastCs, 0x200)
        );
        // Every real candidate collides (or is null): dummy compute PSO fallback.
        assert_eq!(
            choose_standin_policy(&candidates, |_| true),
            StandinPolicyChoice::Dummy
        );
        // Empty candidate list also falls back to dummy.
        assert_eq!(
            choose_standin_policy(&[], |_| false),
            StandinPolicyChoice::Dummy
        );
    }

    #[test]
    fn standin_policy_falls_back_to_stream_without_dummy_or_bad_riid() {
        let candidates = vec![(StandInCandidate::FastGfx, 0x100)];
        // All real candidates collide and no dummy compute PSO is available.
        assert_eq!(
            choose_standin_policy_ext(&candidates, |_| true, true, false),
            StandinPolicyChoice::FallbackStream
        );
        // No candidates and no dummy -> original-stream null-VS fallback.
        assert_eq!(
            choose_standin_policy_ext(&[], |_| false, true, false),
            StandinPolicyChoice::FallbackStream
        );
        // Dummy is still used when compute_rs/create_compute_pso are available.
        assert_eq!(
            choose_standin_policy_ext(&[], |_| false, true, true),
            StandinPolicyChoice::Dummy
        );
        assert_eq!(
            choose_standin_policy_ext(&candidates, |_| true, true, true),
            StandinPolicyChoice::Dummy
        );
        // Unsupported caller RIID forces the stream fallback even with a real candidate.
        assert_eq!(
            choose_standin_policy_ext(&candidates, |_| false, false, true),
            StandinPolicyChoice::FallbackStream
        );
        // Real candidate still wins when the RIID is supported and collision-free.
        assert_eq!(
            choose_standin_policy_ext(&candidates, |_| false, true, true),
            StandinPolicyChoice::Real(StandInCandidate::FastGfx, 0x100)
        );
    }

    #[test]
    fn synthetic_standin_env_parsing_is_strict_opt_in() {
        assert!(!parse_synthetic_standin(None));
        assert!(!parse_synthetic_standin(Some("")));
        assert!(!parse_synthetic_standin(Some("0")));
        assert!(!parse_synthetic_standin(Some("false")));
        assert!(!parse_synthetic_standin(Some("off")));
        assert!(parse_synthetic_standin(Some("1")));
        assert!(parse_synthetic_standin(Some(" true ")));
        assert!(parse_synthetic_standin(Some("YES")));
        assert!(parse_synthetic_standin(Some("on")));
    }

    // -----------------------------------------------------------------------
    // ExecuteIndirect safe-validation tests (no ops invoked on rejection)
    // -----------------------------------------------------------------------

    use mh_d3d12_raw::vtables::ID3D12ResourceVtbl;

    static INDIRECT_TEST_LOCK: Mutex<()> = Mutex::new(());
    static OPS_CALLS: AtomicUsize = AtomicUsize::new(0);
    static EXEC_CALLS: AtomicUsize = AtomicUsize::new(0);
    static CREATE_SIG_CALLS: AtomicUsize = AtomicUsize::new(0);

    fn tick_op() {
        OPS_CALLS.fetch_add(1, Ordering::SeqCst);
    }

    #[repr(C)]
    struct FakeRes {
        vtbl: *const ID3D12ResourceVtbl,
        desc: D3D12ResourceDesc,
        va: u64,
        heap: D3D12HeapType,
    }

    // SAFETY: `this` points to a `FakeRes` whose first field is `vtbl`.
    unsafe extern "system" fn fake_get_desc(
        this: *mut ID3D12Resource,
        out: *mut D3D12ResourceDesc,
    ) -> *mut D3D12ResourceDesc {
        // SAFETY: Caller passes a live `FakeRes` cast to `ID3D12Resource*`.
        let r = unsafe { &*(this as *const FakeRes) };
        if !out.is_null() {
            // SAFETY: `out` is non-null writable per COM contract.
            unsafe {
                core::ptr::write(out, r.desc);
            }
        }
        out
    }

    // SAFETY: `this` points to a `FakeRes` whose first field is `vtbl`.
    unsafe extern "system" fn fake_get_va(this: *mut ID3D12Resource) -> u64 {
        // SAFETY: Caller passes a live `FakeRes` cast to `ID3D12Resource*`.
        unsafe { (*(this as *const FakeRes)).va }
    }

    // SAFETY: `this` points to a `FakeRes`; out pointers are writable per COM contract.
    unsafe extern "system" fn fake_get_heap(
        this: *mut ID3D12Resource,
        hp: *mut D3D12HeapProperties,
        hf: *mut D3D12HeapFlags,
    ) -> HRESULT {
        // SAFETY: Caller passes a live `FakeRes` cast to `ID3D12Resource*`.
        let r = unsafe { &*(this as *const FakeRes) };
        if !hp.is_null() {
            // SAFETY: `hp` is non-null writable.
            unsafe {
                *hp = D3D12HeapProperties {
                    typ: r.heap,
                    ..Default::default()
                };
            }
        }
        if !hf.is_null() {
            // SAFETY: `hf` is non-null writable.
            unsafe { *hf = 0 };
        }
        0
    }

    fn fake_res_vtbl() -> *const ID3D12ResourceVtbl {
        static V: OnceLock<usize> = OnceLock::new();
        let p = *V.get_or_init(|| {
            // A vtable is plain function pointers. Fill every slot with a valid
            // non-null function address (never called except the 3 we set), then
            // overwrite the three slots exercised by validation.
            let n = core::mem::size_of::<ID3D12ResourceVtbl>() / core::mem::size_of::<usize>();
            let filler = fake_get_desc as *const () as usize;
            let slots = vec![filler; n];
            let mut mu = core::mem::MaybeUninit::<ID3D12ResourceVtbl>::uninit();
            // SAFETY: `mu` has exactly `n * size_of::<usize>() == size_of::<ID3D12ResourceVtbl>()`
            // bytes; `slots` holds valid non-null function-pointer bit patterns.
            let mut v = unsafe {
                core::ptr::copy_nonoverlapping(
                    slots.as_ptr() as *const u8,
                    mu.as_mut_ptr() as *mut u8,
                    n * core::mem::size_of::<usize>(),
                );
                mu.assume_init()
            };
            v.get_desc = fake_get_desc;
            v.get_gpu_virtual_address = fake_get_va;
            v.get_heap_properties = fake_get_heap;
            Box::into_raw(Box::new(v)) as usize
        });
        p as *const ID3D12ResourceVtbl
    }

    fn fake_res(desc_width: u64, va: u64, heap: D3D12HeapType) -> FakeRes {
        let desc = D3D12ResourceDesc {
            dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            width: desc_width,
            height: 1,
            depth_or_array_size: 1,
            mip_levels: 1,
            ..Default::default()
        };
        FakeRes {
            vtbl: fake_res_vtbl(),
            desc,
            va,
            heap,
        }
    }

    fn res_ptr(r: &mut FakeRes) -> *mut ID3D12Resource {
        r as *mut FakeRes as *mut ID3D12Resource
    }

    // --- counting ops stubs (all bump OPS_CALLS; execute_indirect also EXEC_CALLS)
    unsafe extern "system" fn op_barrier(
        _: *mut ID3D12GraphicsCommandList,
        _: u32,
        _: *const D3D12ResourceBarrier,
    ) {
        tick_op();
    }
    unsafe extern "system" fn op_set_pso(_: *mut ID3D12GraphicsCommandList, _: *mut c_void) {
        tick_op();
    }
    unsafe extern "system" fn op_set_rs(_: *mut ID3D12GraphicsCommandList, _: *mut c_void) {
        tick_op();
    }
    unsafe extern "system" fn op_set_table(
        _: *mut ID3D12GraphicsCommandList,
        _: u32,
        _: D3D12GpuDescriptorHandle,
    ) {
        tick_op();
    }
    unsafe extern "system" fn op_set_consts(
        _: *mut ID3D12GraphicsCommandList,
        _: u32,
        _: u32,
        _: *const c_void,
        _: u32,
    ) {
        tick_op();
    }
    unsafe extern "system" fn op_set_va(_: *mut ID3D12GraphicsCommandList, _: u32, _: u64) {
        tick_op();
    }
    unsafe extern "system" fn op_set_ib(
        _: *mut ID3D12GraphicsCommandList,
        _: *const D3D12IndexBufferView,
    ) {
        tick_op();
    }
    unsafe extern "system" fn op_set_topo(
        _: *mut ID3D12GraphicsCommandList,
        _: D3D12PrimitiveTopology,
    ) {
        tick_op();
    }
    unsafe extern "system" fn op_dispatch(_: *mut ID3D12GraphicsCommandList, _: u32, _: u32, _: u32) {
        tick_op();
    }
    unsafe extern "system" fn op_draw_indexed(
        _: *mut ID3D12GraphicsCommandList,
        _: u32,
        _: u32,
        _: u32,
        _: i32,
        _: u32,
    ) {
        tick_op();
    }
    unsafe extern "system" fn op_draw_inst(
        _: *mut ID3D12GraphicsCommandList,
        _: u32,
        _: u32,
        _: u32,
        _: u32,
    ) {
        tick_op();
    }
    unsafe extern "system" fn op_exec_indirect(
        _: *mut ID3D12GraphicsCommandList,
        _: *mut c_void,
        _: u32,
        _: *mut c_void,
        _: u64,
        _: *mut c_void,
        _: u64,
    ) {
        tick_op();
        EXEC_CALLS.fetch_add(1, Ordering::SeqCst);
    }
    unsafe extern "system" fn op_copy_buf(
        _: *mut ID3D12GraphicsCommandList,
        _: *mut c_void,
        _: u64,
        _: *mut c_void,
        _: u64,
        _: u64,
    ) {
        tick_op();
    }
    unsafe extern "system" fn op_end_query(
        _: *mut ID3D12GraphicsCommandList,
        _: *mut ID3D12QueryHeap,
        _: D3D12QueryType,
        _: u32,
    ) {
        tick_op();
    }
    unsafe extern "system" fn op_resolve_query(
        _: *mut ID3D12GraphicsCommandList,
        _: *mut ID3D12QueryHeap,
        _: D3D12QueryType,
        _: u32,
        _: u32,
        _: *mut ID3D12Resource,
        _: u64,
    ) {
        tick_op();
    }
    unsafe extern "system" fn op_create_buf(
        _: *mut ID3D12Device,
        _: D3D12HeapType,
        _: u64,
        _: D3D12ResourceFlags,
        _: D3D12ResourceStates,
        _: *mut *mut ID3D12Resource,
    ) -> HRESULT {
        tick_op();
        E_FAIL
    }
    unsafe extern "system" fn op_create_cs_pso(
        _: *mut ID3D12Device,
        _: *const D3D12ComputePipelineStateDesc,
        _: *const GUID,
        _: *mut *mut c_void,
    ) -> HRESULT {
        tick_op();
        E_FAIL
    }
    unsafe extern "system" fn op_create_gfx_pso(
        _: *mut ID3D12Device2,
        _: *const D3D12PipelineStateStreamDesc,
        _: *const GUID,
        _: *mut *mut c_void,
    ) -> HRESULT {
        tick_op();
        E_FAIL
    }
    unsafe extern "system" fn op_create_rs(
        _: *mut ID3D12Device,
        _: u32,
        _: *const c_void,
        _: usize,
        _: *const GUID,
        _: *mut *mut c_void,
    ) -> HRESULT {
        tick_op();
        E_FAIL
    }
    unsafe extern "system" fn op_create_cmd_sig(
        _: *mut ID3D12Device,
        _: *const D3D12CommandSignatureDesc,
        _: *mut ID3D12RootSignature,
        _: *const GUID,
        _: *mut *mut c_void,
    ) -> HRESULT {
        tick_op();
        E_FAIL
    }
    unsafe extern "system" fn counting_create_sig(
        _: *mut ID3D12Device,
        _: *const D3D12CommandSignatureDesc,
        _: *mut ID3D12RootSignature,
        _: *const GUID,
        _: *mut *mut c_void,
    ) -> HRESULT {
        CREATE_SIG_CALLS.fetch_add(1, Ordering::SeqCst);
        E_FAIL
    }

    fn counting_cl_ops() -> EmuClOps {
        EmuClOps {
            resource_barrier: Some(op_barrier),
            set_pipeline_state: Some(op_set_pso),
            set_compute_rs: Some(op_set_rs),
            set_graphics_rs: Some(op_set_rs),
            set_compute_table: Some(op_set_table),
            set_graphics_table: Some(op_set_table),
            set_compute_consts: Some(op_set_consts),
            set_graphics_consts: Some(op_set_consts),
            set_compute_cbv: Some(op_set_va),
            set_graphics_cbv: Some(op_set_va),
            set_compute_srv: Some(op_set_va),
            set_graphics_srv: Some(op_set_va),
            set_compute_uav: Some(op_set_va),
            set_graphics_uav: Some(op_set_va),
            ia_set_index_buffer: Some(op_set_ib),
            ia_set_primitive_topology: Some(op_set_topo),
            dispatch: Some(op_dispatch),
            draw_indexed_instanced: Some(op_draw_indexed),
            draw_instanced: Some(op_draw_inst),
            execute_indirect: Some(op_exec_indirect),
            copy_buffer_region: Some(op_copy_buf),
            end_query: Some(op_end_query),
            resolve_query_data: Some(op_resolve_query),
            create_buffer: Some(op_create_buf),
            create_command_signature: Some(op_create_cmd_sig),
            create_compute_pso: Some(op_create_cs_pso),
            create_gfx_pso: Some(op_create_gfx_pso),
            create_root_signature: Some(op_create_rs),
        }
    }

    fn simple_layout(stride: u32) -> CommandSignatureLayout {
        CommandSignatureLayout {
            supported: true,
            reason: "ok",
            byte_stride: stride,
            num_args: 1,
            mesh_arg_index: 0,
            mesh_offset: 0,
            prefix_bytes: 0,
            total_arg_bytes: 12,
            simple: stride == 12,
            has_prefix_args: false,
            prefix_args: Vec::new(),
        }
    }

    fn assert_no_ops_called() {
        assert_eq!(
            OPS_CALLS.load(Ordering::SeqCst),
            0,
            "no ops must be invoked when validation fails"
        );
        assert_eq!(EXEC_CALLS.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn execute_indirect_rejects_invalid_inputs_without_calling_ops() {
        let _g = INDIRECT_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let ops = counting_cl_ops();
        let self_ptr = 0x600D_0001usize as *mut ID3D12GraphicsCommandList;
        let sig_ptr = 0x600D_0002usize as *mut c_void;

        let call = |sig_info: &MeshSigInfo,
                    max_count: u32,
                    args: *mut ID3D12Resource,
                    args_off: u64,
                    count_buf: *mut ID3D12Resource,
                    count_off: u64|
         -> bool {
            OPS_CALLS.store(0, Ordering::SeqCst);
            EXEC_CALLS.store(0, Ordering::SeqCst);
            // SAFETY: fake inputs are only dereferenced according to their vtables.
            unsafe {
                handle_execute_indirect_mesh_inner(
                    self_ptr,
                    sig_info,
                    sig_ptr,
                    max_count,
                    args,
                    args_off,
                    count_buf,
                    count_off,
                    &ops,
                )
            }
        };

        // max_count == 0 is a pure no-op (parity with C++).
        let ok = MeshSigInfo {
            root_sig: 0,
            layout: simple_layout(12),
        };
        assert!(call(&ok, 0, ptr::null_mut(), 0, ptr::null_mut(), 0));
        assert_no_ops_called();

        // Unsupported layout.
        let mut bad = MeshSigInfo {
            root_sig: 0,
            layout: simple_layout(12),
        };
        bad.layout.supported = false;
        assert!(!call(&bad, 1, ptr::null_mut(), 0, ptr::null_mut(), 0));
        assert_no_ops_called();

        // Stride invalid (0, not multiple of 4, >512, <4).
        for stride in [0u32, 3, 5, 516, 1024] {
            let s = MeshSigInfo {
                root_sig: 0,
                layout: simple_layout(stride),
            };
            assert!(!call(&s, 1, ptr::null_mut(), 0, ptr::null_mut(), 0));
            assert_no_ops_called();
        }
        // Stride < 4 fabricated supported layout.
        let mut tiny = MeshSigInfo {
            root_sig: 0,
            layout: simple_layout(12),
        };
        tiny.layout.byte_stride = 1;
        assert!(!call(&tiny, 1, ptr::null_mut(), 0, ptr::null_mut(), 0));
        assert_no_ops_called();

        // max_count > 4096.
        assert!(!call(&ok, 4097, ptr::null_mut(), 0, ptr::null_mut(), 0));
        assert_no_ops_called();
        // max_count == 4096 with null args still rejects (no ops).
        assert!(!call(&ok, 4096, ptr::null_mut(), 0, ptr::null_mut(), 0));
        assert_no_ops_called();

        // mesh_offset outside record.
        let mut bad_off = MeshSigInfo {
            root_sig: 0,
            layout: simple_layout(12),
        };
        bad_off.layout.mesh_offset = 4;
        assert!(!call(&bad_off, 1, ptr::null_mut(), 0, ptr::null_mut(), 0));
        assert_no_ops_called();

        // args null / misaligned.
        assert!(!call(&ok, 1, ptr::null_mut(), 0, ptr::null_mut(), 0));
        assert_no_ops_called();
        let mut args = fake_res(128, 0x1_0000, D3D12_HEAP_TYPE_DEFAULT);
        let aptr = res_ptr(&mut args);
        assert!(!call(&ok, 1, aptr, 2, ptr::null_mut(), 0));
        assert_no_ops_called();

        // args out of range (width 16, max_count=2 stride=12 -> 24 > 16).
        let mut small_args = fake_res(16, 0x1_0000, D3D12_HEAP_TYPE_DEFAULT);
        let sptr = res_ptr(&mut small_args);
        assert!(!call(&ok, 2, sptr, 0, ptr::null_mut(), 0));
        assert_no_ops_called();

        // args VA == 0.
        let mut no_va_args = fake_res(128, 0, D3D12_HEAP_TYPE_DEFAULT);
        let nvp = res_ptr(&mut no_va_args);
        assert!(!call(&ok, 1, nvp, 0, ptr::null_mut(), 0));
        assert_no_ops_called();

        // args in READBACK heap.
        let mut rb_args = fake_res(128, 0x1_0000, D3D12_HEAP_TYPE_READBACK);
        let rbp = res_ptr(&mut rb_args);
        assert!(!call(&ok, 1, rbp, 0, ptr::null_mut(), 0));
        assert_no_ops_called();

        // count_buf offset not aligned to 4.
        let mut count = fake_res(32, 0x2_0000, D3D12_HEAP_TYPE_DEFAULT);
        let cptr = res_ptr(&mut count);
        assert!(!call(&ok, 1, aptr, 0, cptr, 2));
        assert_no_ops_called();
        // count_buf out of range (width 8, offset 8 -> needs 4 bytes).
        let mut count_small = fake_res(8, 0x2_0000, D3D12_HEAP_TYPE_DEFAULT);
        let csp = res_ptr(&mut count_small);
        assert!(!call(&ok, 1, aptr, 0, csp, 8));
        assert_no_ops_called();
        // count_buf offset overflow.
        assert!(!call(&ok, 1, aptr, 0, cptr, u64::MAX - 1));
        assert_no_ops_called();
        // count_buf VA == 0.
        let mut count_nova = fake_res(32, 0, D3D12_HEAP_TYPE_DEFAULT);
        let cnp = res_ptr(&mut count_nova);
        assert!(!call(&ok, 1, aptr, 0, cnp, 0));
        assert_no_ops_called();
        // count_buf READBACK.
        let mut count_rb = fake_res(32, 0x2_0000, D3D12_HEAP_TYPE_READBACK);
        let crp = res_ptr(&mut count_rb);
        assert!(!call(&ok, 1, aptr, 0, crp, 0));
        assert_no_ops_called();

        // Valid geometry but no emulated PSO on the CL -> reject, still no ops.
        assert!(!call(&ok, 1, aptr, 0, cptr, 0));
        assert_no_ops_called();
        crate::track::on_cmd_destroyed(self_ptr as usize);
    }

    #[test]
    fn execute_indirect_pso_ready_rejects_degraded_or_missing_variants() {
        let good = [0i32, 1, 2, 3, 4, 5];
        assert!(indirect_pso_ready(
            false, 0x10, 0x10, 0x20, 0x30, good, true, false
        ));
        assert!(indirect_pso_ready(
            false, 0x10, 0x10, 0x20, 0x30, good, false, true
        ));
        // Degraded dummy / null_vs PSO: neither variant available.
        assert!(!indirect_pso_ready(
            false, 0x10, 0x10, 0x20, 0x30, good, false, false
        ));
        // Rejected PSO.
        assert!(!indirect_pso_ready(
            true, 0x10, 0x10, 0x20, 0x30, good, true, true
        ));
        // Command list root signature mismatches PSO game root signature.
        assert!(!indirect_pso_ready(
            false, 0x11, 0x10, 0x20, 0x30, good, true, true
        ));
        // Null/zero root signatures.
        assert!(!indirect_pso_ready(
            false, 0x10, 0x10, 0, 0x30, good, true, true
        ));
        assert!(!indirect_pso_ready(
            false, 0x10, 0x10, 0x20, 0, good, true, true
        ));
        // Negative emu index (invalid variant metadata).
        let mut bad_idx = good;
        bad_idx[2] = -1;
        assert!(!indirect_pso_ready(
            false, 0x10, 0x10, 0x20, 0x30, bad_idx, true, true
        ));
    }

    #[test]
    fn internal_sig_validation_does_not_call_create_on_invalid_inputs() {
        let _g = INDIRECT_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let mut map: InternalSigMap = HashMap::new();
        let layout = simple_layout(12);
        let dev = ptr::dangling_mut::<ID3D12Device>();
        let rs = ptr::dangling_mut::<ID3D12RootSignature>();
        let game_sig = ptr::dangling_mut::<c_void>();
        CREATE_SIG_CALLS.store(0, Ordering::SeqCst);

        let call = |map: &mut InternalSigMap,
                    dev: *mut ID3D12Device,
                    game_sig: *const c_void,
                    layout: &CommandSignatureLayout,
                    rs: *mut ID3D12RootSignature,
                    tail_type: u32,
                    tail_bytes: u32|
         -> *mut ID3D12CommandSignature {
            // SAFETY: invalid inputs return before dereferencing dev/rs/game_sig;
            // the valid-shape case calls a stub that returns E_FAIL without deref.
            unsafe {
                internal_sig_cached(
                    map,
                    dev,
                    counting_create_sig,
                    game_sig,
                    layout,
                    rs,
                    tail_type,
                    tail_bytes,
                )
            }
        };

        // Null game sig / target rs / dev.
        assert!(call(&mut map, dev, ptr::null(), &layout, rs, D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH, 12).is_null());
        assert!(call(&mut map, dev, game_sig, &layout, ptr::null_mut(), D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH, 12).is_null());
        assert!(call(&mut map, ptr::null_mut(), game_sig, &layout, rs, D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH, 12).is_null());
        // Unsupported layout.
        let mut unsupported = layout.clone();
        unsupported.supported = false;
        assert!(call(&mut map, dev, game_sig, &unsupported, rs, D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH, 12).is_null());
        // Invalid tail type/bytes.
        assert!(call(&mut map, dev, game_sig, &layout, rs, 0u32, 20).is_null());
        assert!(call(&mut map, dev, game_sig, &layout, rs, D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH, 20).is_null());
        assert!(call(&mut map, dev, game_sig, &layout, rs, D3D12_INDIRECT_ARGUMENT_TYPE_DRAW_INDEXED, 12).is_null());
        // Prefix count/bytes mismatch.
        assert!(call(&mut map, dev, game_sig, &layout, rs, D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH, 12).is_null());
        assert_eq!(CREATE_SIG_CALLS.load(Ordering::SeqCst), 0, "invalid inputs never reach create_command_signature");

        // Valid shape with prefix args reaches create_sig once; stub returns E_FAIL -> null.
        let mut pref = layout.clone();
        pref.prefix_bytes = 4;
        pref.byte_stride = 16;
        pref.num_args = 2;
        pref.mesh_arg_index = 1;
        pref.mesh_offset = 4;
        pref.has_prefix_args = true;
        pref.prefix_args = vec![crate::logic::IndirectPrefixArg {
            typ: crate::logic::IndirectArgType::RootConstant as u32,
            offset: 0,
            size: 4,
            root_param_index: 0,
            dest_offset_dwords: 0,
            num_dwords: 1,
        }];
        assert!(call(&mut map, dev, game_sig, &pref, rs, D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH, 12).is_null());
        assert_eq!(CREATE_SIG_CALLS.load(Ordering::SeqCst), 1);
    }

    // -----------------------------------------------------------------------
    // Hotfix v0.10.7: host root signature / state restore unit tests (no GPU)
    // -----------------------------------------------------------------------

    static RESTORE_TEST_LOCK: Mutex<()> = Mutex::new(());
    static RESTORE_LOG: Mutex<Vec<String>> = Mutex::new(Vec::new());

    fn rec_push(s: String) {
        RESTORE_LOG
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(s);
    }

    fn rec_take() -> Vec<String> {
        let mut g = RESTORE_LOG.lock().unwrap_or_else(|p| p.into_inner());
        core::mem::take(&mut *g)
    }

    unsafe extern "system" fn rec_set_pso(_: *mut ID3D12GraphicsCommandList, pso: *mut c_void) {
        rec_push(format!("pso:0x{:x}", pso as usize));
    }
    unsafe extern "system" fn rec_cmp_rs(_: *mut ID3D12GraphicsCommandList, rs: *mut c_void) {
        rec_push(format!("cmp_rs:0x{:x}", rs as usize));
    }
    unsafe extern "system" fn rec_gfx_rs(_: *mut ID3D12GraphicsCommandList, rs: *mut c_void) {
        rec_push(format!("gfx_rs:0x{:x}", rs as usize));
    }
    unsafe extern "system" fn rec_cmp_table(
        _: *mut ID3D12GraphicsCommandList,
        idx: u32,
        h: D3D12GpuDescriptorHandle,
    ) {
        rec_push(format!("cmp_table:{idx}:0x{:x}", h.ptr));
    }
    unsafe extern "system" fn rec_gfx_table(
        _: *mut ID3D12GraphicsCommandList,
        idx: u32,
        h: D3D12GpuDescriptorHandle,
    ) {
        rec_push(format!("gfx_table:{idx}:0x{:x}", h.ptr));
    }
    unsafe extern "system" fn rec_cmp_consts(
        _: *mut ID3D12GraphicsCommandList,
        idx: u32,
        num: u32,
        _: *const c_void,
        _: u32,
    ) {
        rec_push(format!("cmp_consts:{idx}:{num}"));
    }
    unsafe extern "system" fn rec_gfx_consts(
        _: *mut ID3D12GraphicsCommandList,
        idx: u32,
        num: u32,
        _: *const c_void,
        _: u32,
    ) {
        rec_push(format!("gfx_consts:{idx}:{num}"));
    }
    unsafe extern "system" fn rec_cmp_cbv(
        _: *mut ID3D12GraphicsCommandList,
        idx: u32,
        va: u64,
    ) {
        rec_push(format!("cmp_cbv:{idx}:0x{va:x}"));
    }
    unsafe extern "system" fn rec_gfx_cbv(
        _: *mut ID3D12GraphicsCommandList,
        idx: u32,
        va: u64,
    ) {
        rec_push(format!("gfx_cbv:{idx}:0x{va:x}"));
    }
    unsafe extern "system" fn rec_set_ib(
        _: *mut ID3D12GraphicsCommandList,
        view: *const D3D12IndexBufferView,
    ) {
        if view.is_null() {
            rec_push("ib:null".to_string());
        } else {
            // SAFETY: non-null `view` is readable per ops contract.
            let v = unsafe { *view };
            rec_push(format!("ib:0x{:x}", v.buffer_location));
        }
    }
    unsafe extern "system" fn rec_set_topo(_: *mut ID3D12GraphicsCommandList, topo: u32) {
        rec_push(format!("topo:{topo}"));
    }

    fn recording_restore_ops() -> EmuClOps {
        EmuClOps {
            set_pipeline_state: Some(rec_set_pso),
            set_compute_rs: Some(rec_cmp_rs),
            set_graphics_rs: Some(rec_gfx_rs),
            set_compute_table: Some(rec_cmp_table),
            set_graphics_table: Some(rec_gfx_table),
            set_compute_consts: Some(rec_cmp_consts),
            set_graphics_consts: Some(rec_gfx_consts),
            set_compute_cbv: Some(rec_cmp_cbv),
            set_graphics_cbv: Some(rec_gfx_cbv),
            ia_set_index_buffer: Some(rec_set_ib),
            ia_set_primitive_topology: Some(rec_set_topo),
            ..Default::default()
        }
    }

    fn cl_ptr(addr: usize) -> *mut ID3D12GraphicsCommandList {
        addr as *mut ID3D12GraphicsCommandList
    }

    #[test]
    fn set_emu_active_does_not_implicitly_dirty_stages() {
        let mut s = ClState::new();
        assert!(!s.compute_state_dirty && !s.graphics_state_dirty);
        set_emu_active(&mut s, true);
        assert!(s.emu_active);
        // v0.10.9 contract: per-stage dirty flags are explicit; activating
        // emulation alone must not mark untouched stages dirty (TopologyCache
        // HIT marks graphics only and never compute).
        assert!(!s.compute_state_dirty);
        assert!(!s.graphics_state_dirty);
        s.mark_compute_dirty();
        assert!(s.compute_state_dirty);
        assert!(!s.graphics_state_dirty);
        s.mark_graphics_dirty();
        assert!(s.graphics_state_dirty);
        set_emu_active(&mut s, false);
        assert!(!s.emu_active);
    }

    #[test]
    fn restore_host_compute_state_order_flags_and_noop() {
        let _g = RESTORE_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let cl_addr = 0xFEED_1001usize;
        let cl = cl_ptr(cl_addr);
        let ops = recording_restore_ops();
        crate::track::on_cmd_destroyed(cl_addr);
        let _ = rec_take();

        // Not dirty -> absolute no-op.
        // SAFETY: null/valid cl + fake ops; no dirty state means no calls.
        unsafe { restore_host_compute_state_if_dirty(cl, &ops) };
        // SAFETY: null cl is explicitly accepted.
        unsafe { restore_host_compute_state_if_dirty(ptr::null_mut(), &ops) };
        assert!(rec_take().is_empty());

        crate::track::on_cmd_reset(cl_addr, 0);
        {
            let arc = crate::track::find_cl_state(cl_addr).unwrap();
            let mut s = arc.lock().unwrap();
            s.pso = 0xABCD;
            s.cmp.rs = 0x1234;
            s.cmp.args = vec![
                RootArg::Table(0x55),
                RootArg::Consts(vec![7, 8]),
                RootArg::Cbv(0x7777),
            ];
            s.emu_bound_compute_rs = 0x9999;
            s.emu_bound_off_valid = true;
            set_emu_active(&mut s, true);
            s.compute_state_dirty = true;
            s.graphics_state_dirty = false; // only compute dirty for this transition
        }
        // SAFETY: fake cl address only used as map key; ops are test stubs.
        unsafe { restore_host_compute_state_if_dirty(cl, &ops) };
        assert_eq!(
            rec_take(),
            vec![
                "pso:0xabcd",
                "cmp_rs:0x1234",
                "cmp_table:0:0x55",
                "cmp_consts:1:2",
                "cmp_cbv:2:0x7777"
            ]
        );
        {
            let arc = crate::track::find_cl_state(cl_addr).unwrap();
            let s = arc.lock().unwrap();
            assert!(!s.compute_state_dirty);
            assert_eq!(s.emu_bound_compute_rs, 0);
            assert!(!s.emu_bound_off_valid);
            assert!(!s.emu_active, "both stages clean -> emu_active drops");
        }
        // Second call is a no-op.
        // SAFETY: fake cl + test stubs; state is clean.
        unsafe { restore_host_compute_state_if_dirty(cl, &ops) };
        assert!(rec_take().is_empty());

        // Null host compute RS -> explicit unbind of emulated/compactor RS.
        {
            let arc = crate::track::find_cl_state(cl_addr).unwrap();
            let mut s = arc.lock().unwrap();
            s.pso = 0;
            s.cmp.rs = 0;
            s.compute_state_dirty = true;
            s.graphics_state_dirty = false;
            set_emu_active(&mut s, true);
            s.graphics_state_dirty = false;
        }
        // SAFETY: fake cl + test stubs.
        unsafe { restore_host_compute_state_if_dirty(cl, &ops) };
        assert_eq!(rec_take(), vec!["cmp_rs:0x0"]);

        // Missing set_compute_rs leaves dirty flag intact and touches nothing.
        {
            let arc = crate::track::find_cl_state(cl_addr).unwrap();
            let mut s = arc.lock().unwrap();
            s.compute_state_dirty = true;
        }
        let mut incomplete = recording_restore_ops();
        incomplete.set_compute_rs = None;
        // SAFETY: fake cl + test stubs; missing op returns before driver calls.
        unsafe { restore_host_compute_state_if_dirty(cl, &incomplete) };
        assert!(rec_take().is_empty());
        assert!(crate::track::find_cl_state(cl_addr)
            .unwrap()
            .lock()
            .unwrap()
            .compute_state_dirty);
        crate::track::on_cmd_destroyed(cl_addr);
    }

    #[test]
    fn restore_host_graphics_state_order_flags_and_null_ib() {
        let _g = RESTORE_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let cl_addr = 0xFEED_1002usize;
        let cl = cl_ptr(cl_addr);
        let ops = recording_restore_ops();
        crate::track::on_cmd_destroyed(cl_addr);
        let _ = rec_take();

        crate::track::on_cmd_reset(cl_addr, 0);
        {
            let arc = crate::track::find_cl_state(cl_addr).unwrap();
            let mut s = arc.lock().unwrap();
            s.pso = 0xABCD;
            s.gfx.rs = 0x4321;
            s.gfx.args = vec![
                RootArg::Table(0x66),
                RootArg::Consts(vec![1, 2, 3]),
                RootArg::Cbv(0x8888),
            ];
            s.topo = D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST;
            s.has_ib = true;
            s.ib = D3D12IndexBufferView {
                buffer_location: 0x9999,
                size_in_bytes: 12,
                format: DXGI_FORMAT_R16_UINT,
            };
            s.emu_bound_gfx_rs = 0xAAAA;
            s.emu_bound_args_ver = 7;
            s.emu_bound_off_valid = true;
            set_emu_active(&mut s, true);
            s.compute_state_dirty = false;
            s.graphics_state_dirty = true;
        }
        // SAFETY: fake cl address used as map key; ops are test stubs.
        unsafe { restore_host_graphics_state_if_dirty(cl, &ops) };
        assert_eq!(
            rec_take(),
            vec![
                "pso:0xabcd",
                "gfx_rs:0x4321",
                "gfx_table:0:0x66",
                "gfx_consts:1:3",
                "gfx_cbv:2:0x8888",
                "ib:0x9999",
                "topo:4"
            ]
        );
        {
            let arc = crate::track::find_cl_state(cl_addr).unwrap();
            let s = arc.lock().unwrap();
            assert!(!s.graphics_state_dirty);
            assert_eq!(s.emu_bound_gfx_rs, 0);
            assert_eq!(s.emu_bound_args_ver, 0);
            assert!(!s.emu_bound_off_valid);
            assert!(!s.emu_active);
        }
        // No-op when not dirty.
        // SAFETY: fake cl + test stubs; state is clean.
        unsafe { restore_host_graphics_state_if_dirty(cl, &ops) };
        assert!(rec_take().is_empty());

        // No tracked host graphics RS/IB -> explicit unbind RS + null IB.
        {
            let arc = crate::track::find_cl_state(cl_addr).unwrap();
            let mut s = arc.lock().unwrap();
            s.pso = 0;
            s.gfx.rs = 0;
            s.has_ib = false;
            s.gfx.args.clear();
            s.graphics_state_dirty = true;
            s.compute_state_dirty = false;
            set_emu_active(&mut s, true);
            s.compute_state_dirty = false;
        }
        // SAFETY: fake cl + test stubs.
        unsafe { restore_host_graphics_state_if_dirty(cl, &ops) };
        assert_eq!(rec_take(), vec!["gfx_rs:0x0", "ib:null", "topo:4"]);
        crate::track::on_cmd_destroyed(cl_addr);
    }

    #[test]
    fn prepare_new_root_signature_restores_only_pso_and_ib_topo() {
        let _g = RESTORE_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let ops = recording_restore_ops();
        let _ = rec_take();

        // Compute prepare: only PSO restored, old compute RS/args not replayed.
        let cl_addr = 0xFEED_1003usize;
        let cl = cl_ptr(cl_addr);
        crate::track::on_cmd_reset(cl_addr, 0);
        {
            let arc = crate::track::find_cl_state(cl_addr).unwrap();
            let mut s = arc.lock().unwrap();
            s.pso = 0xABCD;
            s.cmp.rs = 0x1234;
            s.cmp.args = vec![RootArg::Table(0x55)];
            s.emu_bound_compute_rs = 0x9999;
            s.emu_bound_off_valid = true;
            set_emu_active(&mut s, true);
            s.compute_state_dirty = true;
            s.graphics_state_dirty = false;
        }
        // SAFETY: fake cl + test stubs.
        unsafe { prepare_new_compute_root_signature(cl, &ops) };
        assert_eq!(rec_take(), vec!["pso:0xabcd"]);
        {
            let arc = crate::track::find_cl_state(cl_addr).unwrap();
            let s = arc.lock().unwrap();
            assert!(!s.compute_state_dirty);
            assert_eq!(s.emu_bound_compute_rs, 0);
            assert!(!s.emu_bound_off_valid);
            assert!(!s.emu_active);
        }
        // Idempotent no-op once clean.
        // SAFETY: fake cl + test stubs; state clean.
        unsafe { prepare_new_compute_root_signature(cl, &ops) };
        assert!(rec_take().is_empty());
        crate::track::on_cmd_destroyed(cl_addr);

        // Graphics prepare: PSO + IB + topology, no gfx RS/args replay.
        let cl_addr = 0xFEED_1004usize;
        let cl = cl_ptr(cl_addr);
        crate::track::on_cmd_reset(cl_addr, 0);
        {
            let arc = crate::track::find_cl_state(cl_addr).unwrap();
            let mut s = arc.lock().unwrap();
            s.pso = 0xABCD;
            s.gfx.rs = 0x4321;
            s.gfx.args = vec![RootArg::Table(0x66)];
            s.has_ib = true;
            s.ib = D3D12IndexBufferView {
                buffer_location: 0x9999,
                size_in_bytes: 12,
                format: DXGI_FORMAT_R16_UINT,
            };
            s.topo = D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST;
            s.emu_bound_gfx_rs = 0xAAAA;
            s.emu_bound_args_ver = 7;
            s.emu_bound_off_valid = true;
            set_emu_active(&mut s, true);
            s.compute_state_dirty = false;
            s.graphics_state_dirty = true;
        }
        // SAFETY: fake cl + test stubs.
        unsafe { prepare_new_graphics_root_signature(cl, &ops) };
        assert_eq!(rec_take(), vec!["pso:0xabcd", "ib:0x9999", "topo:4"]);
        {
            let arc = crate::track::find_cl_state(cl_addr).unwrap();
            let s = arc.lock().unwrap();
            assert!(!s.graphics_state_dirty);
            assert_eq!(s.emu_bound_gfx_rs, 0);
            assert_eq!(s.emu_bound_args_ver, 0);
            assert!(!s.emu_bound_off_valid);
            assert!(!s.emu_active);
        }
        crate::track::on_cmd_destroyed(cl_addr);
    }

    #[test]
    fn cl_stage_flags_expose_graphics_only_topology_hit_contract() {
        let cl_addr = 0xF105_0001usize;
        crate::track::on_cmd_reset(cl_addr, 0);
        {
            let arc = crate::track::find_cl_state(cl_addr).unwrap();
            let mut s = arc.lock().unwrap();
            // Simulates a TopologyCache HIT: graphics only, compute untouched.
            set_emu_active(&mut s, true);
            s.graphics_state_dirty = true;
        }
        let cl = cl_addr as *mut c_void;
        assert_eq!(cl_stage_emu_flags(cl), (true, false));
        assert!(cl_emu_graphics_active(cl));
        assert!(!cl_emu_compute_active(cl));
        assert!(cl_emu_active(cl));
        {
            let arc = crate::track::find_cl_state(cl_addr).unwrap();
            let mut s = arc.lock().unwrap();
            s.graphics_state_dirty = false;
            set_emu_active(&mut s, false);
        }
        assert_eq!(cl_stage_emu_flags(cl), (false, false));
        assert!(!cl_emu_active(cl));
        assert_eq!(cl_stage_emu_flags(ptr::null_mut()), (false, false));
        crate::track::on_cmd_destroyed(cl_addr);
    }

    #[test]
    fn tier0_indexed_hit_marks_graphics_only_and_consecutive_hits_reuse_bindings() {
        let cl_addr = 0xF105_0002usize;
        crate::track::on_cmd_reset(cl_addr, 0);
        let arc = crate::track::find_cl_state(cl_addr).unwrap();
        {
            let mut s = arc.lock().unwrap();
            s.pso = 0x2222;
            s.gfx.rs = 0x1111;
            s.state_ver = 7;
            let off = [1, 2, 3, 4, 5, 6];
            mark_tier0_indexed_hit(&mut s);
            assert!(s.emu_active);
            assert!(s.graphics_state_dirty);
            assert!(!s.compute_state_dirty, "Tier-0 hit must never dirty compute");
            let first = plan_tier0_hit_bindings(&s, 0xE000, 0x1000, 12, 57, off);
            assert!(first.need_gfx_rs);
            assert!(first.need_args);
            assert!(first.need_ib);
            assert!(first.need_off);
            // Record what the hit path binds (aux gfx RS, IB, offset, PSO,
            // topology, root args version).
            s.emu_bound_gfx_rs = 0xE000;
            s.emu_bound_args_ver = s.state_ver;
            s.emu_bound_scratch_va = 0x1000;
            s.emu_bound_ib_size = 12;
            s.emu_bound_ib_fmt = 57;
            s.emu_bound_off_valid = true;
            s.emu_bound_off = off;
            s.emu_bound_topo_tri = true;
            s.emu_bound_gfx_pso = 0xE100;
            // Consecutive DispatchMesh hit with no RS/state change must not
            // re-emit the graphics root signature or any other binding.
            let second = plan_tier0_hit_bindings(&s, 0xE000, 0x1000, 12, 57, off);
            assert_eq!(second, Tier0HitBindingPlan::default());
            mark_tier0_indexed_hit(&mut s);
            assert!(s.graphics_state_dirty);
            assert!(!s.compute_state_dirty);
            // A root-state change only re-emits args (state_ver bump), still
            // without bouncing the graphics root signature.
            s.state_ver += 1;
            let third = plan_tier0_hit_bindings(&s, 0xE000, 0x1000, 12, 57, off);
            assert!(!third.need_gfx_rs);
            assert!(third.need_args);
            assert!(!third.need_ib);
            assert!(!third.need_off);
        }
        crate::track::on_cmd_destroyed(cl_addr);
    }

    static DELTA_OPS_CALLS: AtomicUsize = AtomicUsize::new(0);
    unsafe extern "system" fn delta_cnt_gfx_consts(
        _: *mut ID3D12GraphicsCommandList,
        _: u32,
        _: u32,
        _: *const c_void,
        _: u32,
    ) {
        DELTA_OPS_CALLS.fetch_add(1, Ordering::Relaxed);
    }
    unsafe extern "system" fn delta_cnt_gfx_cbv(
        _: *mut ID3D12GraphicsCommandList,
        _: u32,
        _: u64,
    ) {
        DELTA_OPS_CALLS.fetch_add(1, Ordering::Relaxed);
    }
    unsafe extern "system" fn delta_cnt_gfx_srv(
        _: *mut ID3D12GraphicsCommandList,
        _: u32,
        _: u64,
    ) {
        DELTA_OPS_CALLS.fetch_add(1, Ordering::Relaxed);
    }
    unsafe extern "system" fn delta_cnt_gfx_table(
        _: *mut ID3D12GraphicsCommandList,
        _: u32,
        _: D3D12GpuDescriptorHandle,
    ) {
        DELTA_OPS_CALLS.fetch_add(1, Ordering::Relaxed);
    }

    #[test]
    fn delta_binding_count_and_parallel_hot_path_microbench() {
        let _g = RESTORE_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let ops = EmuClOps {            set_graphics_consts: Some(delta_cnt_gfx_consts),
            set_graphics_cbv: Some(delta_cnt_gfx_cbv),
            set_graphics_srv: Some(delta_cnt_gfx_srv),
            set_graphics_table: Some(delta_cnt_gfx_table),
            ..Default::default()
        };
        DELTA_OPS_CALLS.store(0, Ordering::SeqCst);
        const DRAWS_PER_CL: usize = 5_000;
        const THREADS: usize = 4;
        // 9 tracked gfx root params: param0 consts (CBV-shrunk), param1 table,
        // params 2..8 consts/srv/cbv.
        let map: Vec<i32> = (0..9).collect();
        let shrink = [(0u32, 4u32)];
        let shrink_vas = [(0u32, 0x1000u64)];
        let cl_addrs: Vec<usize> = (0..THREADS).map(|i| 0xF105_0100 + i * 16).collect();
        for &a in &cl_addrs {
            crate::track::on_cmd_reset(a, 0);
            let arc = crate::track::find_cl_state(a).unwrap();
            let mut s = arc.lock().unwrap();
            s.gfx.args = vec![
                RootArg::Consts(vec![1, 2, 3, 4]),
                RootArg::Table(0xAA),
                RootArg::Consts(vec![5, 6, 7, 8]),
                RootArg::Srv(0x2000),
                RootArg::Cbv(0x3000),
                RootArg::Consts(vec![9, 10, 11, 12]),
                RootArg::Consts(vec![13, 14, 15, 16]),
                RootArg::Consts(vec![17, 18, 19, 20]),
                RootArg::Consts(vec![21, 22, 23, 24]),
            ];
            set_emu_active(&mut s, true);
            s.graphics_state_dirty = true;
        }
        let t0 = Instant::now();
        let mut handles = Vec::new();
        for &cl_addr in &cl_addrs {
            let map_t = map.clone();
            let shrink_t = shrink;
            let shrink_vas_t = shrink_vas;
            handles.push(std::thread::spawn(move || {
                let cl = cl_addr as *mut ID3D12GraphicsCommandList;
                for k in 0..DRAWS_PER_CL {
                    // Simulate one game root-constant update per draw.
                    crate::track::on_cmd_root_const1(cl_addr, true, 0, k as u32, 0);
                    let arc = get_cl_state(cl_addr).unwrap();
                    let mut s = arc.lock().unwrap();
                    let mut cache = core::mem::take(&mut s.emu_bound_gfx_args);
                    // SAFETY: fake CL address only used as stub key; ops are counters.
                    unsafe {
                        bind_gfx_root_args_shrink_tracked(
                            cl,
                            &ops,
                            &s.gfx,
                            &map_t,
                            &shrink_t,
                            &shrink_vas_t,
                            &mut cache,
                        );
                    }
                    s.emu_bound_gfx_args = cache;
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let elapsed = t0.elapsed();
        let total = DELTA_OPS_CALLS.load(Ordering::SeqCst);
        let baseline = THREADS * DRAWS_PER_CL * 9;
        let us_per_draw = elapsed.as_secs_f64() * 1e6 / ((THREADS * DRAWS_PER_CL) as f64);
        eprintln!(
            "[microbench] threads={THREADS} draws={} ops_calls={total} baseline_full_rebind={baseline} us_per_draw={us_per_draw:.3}",
            THREADS * DRAWS_PER_CL
        );
        assert_eq!(
            total,
            THREADS * (DRAWS_PER_CL + 8),
            "delta binding must emit 9 initial + 1 changed arg per remaining draw"
        );
        assert!(total * 4 < baseline, "delta binding must cut driver calls");

        // Baseline: old full-rebind behavior (cache cleared on every draw).
        DELTA_OPS_CALLS.store(0, Ordering::SeqCst);
        let tb = Instant::now();
        let mut handles_b = Vec::new();
        for &cl_addr in &cl_addrs {
            let map_t = map.clone();
            let shrink_t = shrink;
            let shrink_vas_t = shrink_vas;
            handles_b.push(std::thread::spawn(move || {
                let cl = cl_addr as *mut ID3D12GraphicsCommandList;
                for k in 0..DRAWS_PER_CL {
                    crate::track::on_cmd_root_const1(cl_addr, true, 0, (k + 7) as u32, 0);
                    let arc = get_cl_state(cl_addr).unwrap();
                    let mut s = arc.lock().unwrap();
                    s.emu_bound_gfx_args.clear();
                    let mut cache = core::mem::take(&mut s.emu_bound_gfx_args);
                    // SAFETY: fake CL address only used as stub key; ops are counters.
                    unsafe {
                        bind_gfx_root_args_shrink_tracked(
                            cl,
                            &ops,
                            &s.gfx,
                            &map_t,
                            &shrink_t,
                            &shrink_vas_t,
                            &mut cache,
                        );
                    }
                    s.emu_bound_gfx_args = cache;
                }
            }));
        }
        for h in handles_b {
            h.join().unwrap();
        }
        let elapsed_b = tb.elapsed();
        let total_b = DELTA_OPS_CALLS.load(Ordering::SeqCst);
        let us_before = elapsed_b.as_secs_f64() * 1e6 / ((THREADS * DRAWS_PER_CL) as f64);
        assert_eq!(total_b, baseline);
        eprintln!(
            "[microbench] baseline_full_rebind: ops_calls={total_b} us_per_draw={us_before:.3}"
        );
        for &a in &cl_addrs {
            crate::track::on_cmd_destroyed(a);
        }
    }

    #[test]
    fn partial_restore_invalidates_all_binding_caches_with_emu_active_preserved() {
        let _g = RESTORE_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let cl_addr = 0xFEED_2001usize;
        let cl = cl_ptr(cl_addr);
        crate::track::on_cmd_destroyed(cl_addr);
        crate::track::on_cmd_reset(cl_addr, 0);
        let prime = |s: &mut ClState| {
            s.pso = 0xABCD;
            s.gfx.rs = 0x4321;
            s.gfx.args = vec![RootArg::Cbv(0x8888)];
            s.emu_bound_gfx_rs = 0xAAAA;
            s.emu_bound_compute_rs = 0xBBBB;
            s.emu_bound_args_ver = 7;
            s.emu_bound_off_valid = true;
            s.emu_bound_off = [1, 2, 3, 4, 5, 6];
            s.emu_bound_topo_tri = true;
            s.emu_bound_ib_size = 12;
            s.emu_bound_ib_fmt = DXGI_FORMAT_R16_UINT;
            s.emu_bound_gfx_pso = 0xCCCC;
            s.emu_bound_scratch_va = 0xDDDD;
            s.emu_bound_gfx_args = vec![BoundRootArg {
                arg: RootArg::Cbv(0x8888),
                va: 0x8888,
            }];
            s.emu_bound_cmp_args = vec![BoundRootArg::default()];
            s.emu_shrink_cb_cache = vec![ShrinkCbCacheEntry {
                gfx_idx: 0,
                num_dwords: 4,
                vals: vec![1, 2, 3, 4],
                slot: 0,
                reserva_id: 1,
                va: 0x1000,
            }];
            set_emu_active(s, true);
            s.compute_state_dirty = true;
            s.graphics_state_dirty = true;
        };
        {
            let arc = crate::track::find_cl_state(cl_addr).unwrap();
            prime(&mut arc.lock().unwrap());
        }
        let ops = recording_restore_ops();
        let _ = rec_take();
        // SAFETY: fake cl address is only a map key; ops are test stubs.
        unsafe { restore_host_graphics_state_if_dirty(cl, &ops) };
        assert_eq!(
            rec_take(),
            vec![
                "pso:0xabcd",
                "gfx_rs:0x4321",
                "gfx_cbv:0:0x8888",
                "ib:null",
                "topo:0"
            ]
        );
        {
            let arc = crate::track::find_cl_state(cl_addr).unwrap();
            let s = arc.lock().unwrap();
            // Compute remains dirty so emu_active stays true after partial restore.
            assert!(s.emu_active);
            assert!(s.compute_state_dirty);
            assert!(!s.graphics_state_dirty);
            assert_eq!(s.emu_bound_gfx_rs, 0);
            assert_eq!(s.emu_bound_compute_rs, 0);
            assert_eq!(s.emu_bound_args_ver, 0);
            assert!(!s.emu_bound_off_valid);
            assert_eq!(s.emu_bound_off, [0; 6]);
            assert!(!s.emu_bound_topo_tri);
            assert_eq!(s.emu_bound_ib_size, 0);
            assert_eq!(s.emu_bound_ib_fmt, 0);
            assert_eq!(s.emu_bound_gfx_pso, 0);
            assert_eq!(s.emu_bound_scratch_va, 0);
            assert!(s.emu_bound_gfx_args.is_empty());
            assert!(s.emu_bound_cmp_args.is_empty());
            // Shrink upload cache remains reusable while slots are reserved.
            assert_eq!(s.emu_shrink_cb_cache.len(), 1);
        }

        // Same for a compute-only restore while graphics stay dirty.
        crate::track::on_cmd_reset(cl_addr, 0);
        {
            let arc = crate::track::find_cl_state(cl_addr).unwrap();
            let mut s = arc.lock().unwrap();
            prime(&mut s);
            s.graphics_state_dirty = true;
            s.cmp.rs = 0x1234;
            s.cmp.args = vec![RootArg::Cbv(0x7777)];
        }
        let _ = rec_take();
        // SAFETY: fake cl + test stubs.
        unsafe { restore_host_compute_state_if_dirty(cl, &ops) };
        assert_eq!(rec_take(), vec!["pso:0xabcd", "cmp_rs:0x1234", "cmp_cbv:0:0x7777"]);
        {
            let arc = crate::track::find_cl_state(cl_addr).unwrap();
            let s = arc.lock().unwrap();
            assert!(s.emu_active);
            assert_eq!(s.emu_bound_scratch_va, 0);
            assert!(!s.emu_bound_topo_tri);
            assert_eq!(s.emu_bound_ib_size, 0);
            assert_eq!(s.emu_bound_gfx_pso, 0);
            assert!(s.emu_bound_gfx_args.is_empty());
        }
        crate::track::on_cmd_destroyed(cl_addr);
    }

    #[test]
    fn shrink_cbv_va_change_rebinds_even_with_same_root_arg() {
        let _g = RESTORE_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let cl_addr = 0xFEED_2002usize;
        let cl = cl_ptr(cl_addr);
        let ops = recording_restore_ops();
        crate::track::on_cmd_destroyed(cl_addr);
        let _ = rec_take();
        let bs = BindState {
            rs: 1,
            args: vec![RootArg::Consts(vec![1, 2, 3, 4])],
        };
        let map = [0i32];
        let shrink = [(0u32, 4u32)];
        let mut cache: Vec<BoundRootArg> = Vec::new();
        // SAFETY: fake cl address is only a stub key; ops are test stubs.
        unsafe {
            bind_gfx_root_args_shrink_tracked(
                cl,
                &ops,
                &bs,
                &map,
                &shrink,
                &[(0, 0x1000)],
                &mut cache,
            );
        }
        assert_eq!(rec_take(), vec!["gfx_cbv:0:0x1000"]);
        // Same tracked RootArg but a different upload-slot VA must rebind.
        // SAFETY: same stub contract.
        unsafe {
            bind_gfx_root_args_shrink_tracked(
                cl,
                &ops,
                &bs,
                &map,
                &shrink,
                &[(0, 0x2000)],
                &mut cache,
            );
        }
        assert_eq!(rec_take(), vec!["gfx_cbv:0:0x2000"]);
        // Unchanged arg + unchanged VA is delta-skipped.
        // SAFETY: same stub contract.
        unsafe {
            bind_gfx_root_args_shrink_tracked(
                cl,
                &ops,
                &bs,
                &map,
                &shrink,
                &[(0, 0x2000)],
                &mut cache,
            );
        }
        assert!(rec_take().is_empty());
        crate::track::on_cmd_destroyed(cl_addr);
    }

    #[test]
    fn shrink_cache_matches_zero_padded_payloads() {
        let entry = ShrinkCbCacheEntry {
            gfx_idx: 3,
            num_dwords: 6,
            vals: vec![7, 0, 0, 0, 0, 9],
            slot: 11,
            reserva_id: 5,
            va: 0x3000,
        };
        assert!(shrink_cache_matches(&entry, 3, 6, &[7, 0, 0, 0, 0, 9]));
        assert!(
            !shrink_cache_matches(&entry, 3, 6, &[7]),
            "implicit trailing zero must not match a non-zero cached dword"
        );
        let trailing_zero = ShrinkCbCacheEntry {
            vals: vec![7, 0, 0, 0, 0, 0],
            ..entry.clone()
        };
        assert!(shrink_cache_matches(&trailing_zero, 3, 6, &[7]));
        assert!(!shrink_cache_matches(&entry, 3, 6, &[7, 0, 0, 0, 0, 8]));
        assert!(!shrink_cache_matches(&entry, 4, 6, &[7]));
        assert!(!shrink_cache_matches(&entry, 3, 8, &[7]));
    }

    #[test]
    fn upload_fence_helpers_never_reclaim_inflight_slots() {
        let mut pending = vec![0u64; 4];
        let mut rid = vec![0u64; 4];
        let mut cursor = 0u32;
        let mut counter = 0u64;
        let mut refs = Vec::new();
        let first = crate::logic::reserve_upload_ring_existing(
            &mut pending,
            &mut rid,
            &mut cursor,
            &mut counter,
            2,
            0,
            &mut refs,
        );
        assert_eq!(first, 2);
        let r0 = refs[0];
        let r1 = refs[1];
        assert!(crate::logic::assign_upload_slot_execution(
            r0.slot, r0.reserva_id, 5, &mut pending, &rid
        ));
        assert!(crate::logic::assign_upload_slot_execution(
            r1.slot, r1.reserva_id, 6, &mut pending, &rid
        ));
        assert_eq!(
            crate::logic::min_inflight_upload_fence(&pending, 0),
            Some(5)
        );
        assert_eq!(
            crate::logic::min_inflight_upload_fence(&pending, 5),
            Some(6)
        );
        assert_eq!(crate::logic::min_inflight_upload_fence(&pending, 6), None);
        // Released reservations cannot clear a sealed slot.
        assert!(!crate::logic::release_reserved_upload_slot(
            r0.slot, r0.reserva_id, &mut pending, &mut rid
        ));
        // Completed=4 cannot reclaim submitted slots 0/1; it must pick slots 2/3.
        let mut refs2 = Vec::new();
        let second = crate::logic::reserve_upload_ring_existing(
            &mut pending,
            &mut rid,
            &mut cursor,
            &mut counter,
            2,
            4,
            &mut refs2,
        );
        assert_eq!(second, 2);
        assert!(refs2.iter().all(|r| r.slot != r0.slot && r.slot != r1.slot));
        // Completed=5 allows reclaiming only the fence-5 slot.
        let mut refs3 = Vec::new();
        let third = crate::logic::reserve_upload_ring_existing(
            &mut pending,
            &mut rid,
            &mut cursor,
            &mut counter,
            1,
            5,
            &mut refs3,
        );
        assert_eq!(third, 1);
        assert_eq!(refs3[0].slot, r0.slot);
        // Unsubmitted RESERVED slots are never considered in-flight fences.
        let reserved = vec![crate::logic::UPLOAD_SLOT_RESERVED; 2];
        assert!(crate::logic::min_inflight_upload_fence(&reserved, 100).is_none());
        assert!(crate::logic::upload_ring_has_reserved(&reserved));
    }

    #[test]
    fn large_index_only_partition_fits_fallback_base_without_fast_slot() {
        let total = 96u64 << 20;
        let start = 0u64;
        let max_base = total - crate::logic::SCRATCH_ITEM_MAX_REL;
        let used = 6u64 << 20; // > 4 MiB FAST window
        assert!(used > crate::logic::SCRATCH_FAST_SLOT_STRIDE);
        let alloc = crate::logic::try_alloc_scratch_at_base(
            &[],
            &[],
            32,
            start,
            total,
            used,
            used,
            0,
            true,
            false,
            0,
        )
        .expect("large index-only item must fit a fallback base");
        assert_eq!(alloc.idx_lo, start);
        assert_eq!(alloc.idx_hi, start + used);
        assert_eq!(alloc.vtx_lo, 0);
        assert_eq!(
            crate::logic::find_free_scratch_base(
                &[],
                &[],
                &[],
                start,
                max_base,
                total,
                used,
                used,
                0,
                true,
                false,
                0
            ),
            Some(start)
        );
        // Occupied [start, start+used) forces the next non-overlapping base.
        let obstacle = [(start, start + used)];
        let next = crate::logic::find_free_scratch_base(
            &obstacle,
            &[],
            &[],
            start,
            max_base,
            total,
            used,
            used,
            0,
            true,
            false,
            0,
        )
        .expect("second large partition must find another base");
        assert!(next >= start + used);
        // A used index window larger than K_SCRATCH_CAP is infeasible.
        assert!(crate::logic::try_alloc_scratch_at_base(
            &[],
            &[],
            33,
            start,
            total,
            u64::from(K_SCRATCH_CAP) + 4,
            u64::from(K_SCRATCH_CAP) + 4,
            0,
            true,
            false,
            0,
        )
        .is_none());
    }

    #[test]
    fn scratch_owner_fence_seal_drain_contract() {
        assert!(crate::logic::scratch_owner_should_seal(7, 2, 0, 7, 2));
        assert!(!crate::logic::scratch_owner_should_seal(7, 2, 5, 7, 2));
        assert!(!crate::logic::scratch_owner_should_seal(7, 3, 0, 7, 2));
        assert!(!crate::logic::scratch_owner_should_drain(0, 100));
        assert!(!crate::logic::scratch_owner_should_drain(9, 8));
        assert!(crate::logic::scratch_owner_should_drain(8, 8));
        assert!(crate::logic::scratch_owner_should_release_unsubmitted(7, 0, 7));
        assert!(!crate::logic::scratch_owner_should_release_unsubmitted(
            7, 5, 7
        ));
    }

    #[test]
    fn indirect_state_machine_uses_combined_read_states() {
        // count_buf null: args is both ExecuteIndirect stream (INDIRECT_ARGUMENT)
        // and emulated CS/AS root SRV (NON_PIXEL_SHADER_RESOURCE).
        let no_prefix = indirect_args_read_state(true, false, D3D12_HEAP_TYPE_DEFAULT).unwrap();
        assert_eq!(
            no_prefix,
            D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT
                | D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE
        );
        let with_prefix = indirect_args_read_state(true, true, D3D12_HEAP_TYPE_DEFAULT).unwrap();
        assert_eq!(
            with_prefix,
            D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT
                | D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE
                | D3D12_RESOURCE_STATE_COPY_SOURCE
        );
        // count_buf non-null reads args only in the prepass; norm_buf carries
        // the combined read state for the emulated loop.
        assert!(indirect_args_read_state(false, false, D3D12_HEAP_TYPE_DEFAULT).is_none());
        // Upload rings stay implicitly GENERIC_READ (no explicit transition).
        assert!(indirect_args_read_state(true, true, D3D12_HEAP_TYPE_UPLOAD).is_none());
        assert_eq!(
            K_NORM_READ_STATE,
            D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT
                | D3D12_RESOURCE_STATE_COPY_SOURCE
                | D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE
        );
        // Shared scratch state used at every emulated sequence start/end must
        // cover IB reads, VS/PS SRV reads and ExecuteIndirect argument reads.
        assert_eq!(K_SCRATCH_READ, EMU_SCRATCH_READ);
        assert_eq!(
            K_SCRATCH_READ,
            D3D12_RESOURCE_STATE_INDEX_BUFFER
                | D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE
                | D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT
                | D3D12_RESOURCE_STATE_COPY_SOURCE
        );
        // Every emulated scratch path ends at the same state so the next
        // reuse's K_SCRATCH_READ -> UNORDERED_ACCESS transition orders prior
        // VS/IB reads before CS writes (UAV barrier alone would not).
        assert_ne!(
            K_SCRATCH_READ,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS
        );
        // Reset/restore bookkeeping returns the logical scratch state to
        // K_SCRATCH_READ (physical last submitted work also ends there).
        let mut s = ClState {
            emu_scratch_state: D3D12_RESOURCE_STATE_COPY_DEST,
            ..Default::default()
        };
        s.full_reset(0);
        assert_eq!(s.emu_scratch_state, K_SCRATCH_READ);
        s.emu_scratch_state = D3D12_RESOURCE_STATE_UNORDERED_ACCESS;
        s.emu_upload_reset();
        assert_eq!(s.emu_scratch_state, K_SCRATCH_READ);
        // A live UI/restore cycle must not dirty the shared scratch state.
        s.emu_scratch_state = K_SCRATCH_READ;
        s.compute_state_dirty = true;
        s.graphics_state_dirty = true;
        s.emu_dirty_reset();
        assert_eq!(s.emu_scratch_state, K_SCRATCH_READ);
    }

    #[test]
    fn scratch_pool_config_defaults_override_and_fallback_candidates() {
        let _g = crate::logic::SCRATCH_POOL_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        // Default 96 MiB for <= 6 GiB / unknown, 128 MiB above 6 GiB.
        assert_eq!(effective_scratch_pool_mb(None), {
            let env = std::env::var("MESH_HYBRID_SCRATCH_MB").ok();
            crate::logic::scratch_pool_mb_from_env(env.as_deref(), None)
        });
        assert_eq!(crate::logic::default_scratch_pool_mb(None), 96);
        assert_eq!(crate::logic::default_scratch_pool_mb(Some(4 << 30)), 96);
        assert_eq!(crate::logic::default_scratch_pool_mb(Some(6 << 30)), 96);
        assert_eq!(crate::logic::default_scratch_pool_mb(Some((6 << 30) + 1)), 128);
        assert_eq!(crate::logic::default_scratch_pool_mb(Some(24 << 30)), 128);

        crate::logic::set_scratch_pool_mb_override(Some(96));
        assert_eq!(effective_scratch_pool_mb(Some(24 << 30)), 96);
        crate::logic::set_scratch_pool_mb_override(Some(128));
        assert_eq!(effective_scratch_pool_mb(None), 128);
        crate::logic::set_scratch_pool_mb_override(Some(72));
        assert_eq!(effective_scratch_pool_mb(None), 72);
        crate::logic::set_scratch_pool_mb_override(None);

        // Descent candidates are deduplicated, descending and >= 72 MiB.
        for req in [72u32, 96, 128, 192, 256, 512] {
            let c = crate::logic::scratch_pool_candidates_mb(req);
            assert_eq!(c[0], req);
            assert!(c.windows(2).all(|w| w[0] > w[1]));
            assert!(c.iter().all(|&mb| (72..=512).contains(&mb)));
            assert!(c.iter().map(|&mb| scratch_pool_total_bytes(mb))
                .all(|b| b >= u64::from(K_SCRATCH_TOTAL)));
        }
        assert_eq!(crate::logic::scratch_pool_candidates_mb(128), vec![128, 96, 72]);
        assert_eq!(crate::logic::scratch_pool_candidates_mb(96), vec![96, 72]);
        assert_eq!(crate::logic::scratch_pool_candidates_mb(72), vec![72]);
    }

    #[test]
    fn scratch_pool_geometry_and_metric_bounds() {
        let total96 = scratch_pool_total_bytes(96);
        let total128 = scratch_pool_total_bytes(128);
        let total72 = scratch_pool_total_bytes(72);
        assert!(total96 <= 128 << 20);
        assert!(total128 <= 128 << 20);
        assert!(total96 >= u64::from(K_SCRATCH_TOTAL));
        assert_eq!(scratch_pool_fast_slot_count(total96), 12);
        assert_eq!(scratch_pool_fast_slot_count(total128), 12);
        assert_eq!(scratch_pool_fast_slot_count(total72), 6);
        // 96 MiB: bases 0..44 MiB (12 slots); 72 MiB: bases 0..20 MiB (6).
        assert_eq!(
            (scratch_pool_fast_slot_count(total96) as u64 - 1) * SCRATCH_FAST_SLOT_STRIDE,
            44 << 20
        );
        assert_eq!(
            (scratch_pool_fast_slot_count(total72) as u64 - 1) * SCRATCH_FAST_SLOT_STRIDE,
            20 << 20
        );
        assert!(scratch_pool_base_max(total96) > 0);
        assert!(u64::from(K_SCRATCH_TOTAL) <= total96);
        // No device -> metric helpers fail closed with 0.
        assert_eq!(debug_scratch_total_bytes(ptr::null_mut()), 0);
        assert_eq!(debug_scratch_fast_slot_count(ptr::null_mut()), 0);
        assert_eq!(debug_scratch_fusion_batch_cap(ptr::null_mut()), 0);
        assert_eq!(SCRATCH_FUSION_BATCH_CAP, 32);
        assert_eq!(crate::logic::SCRATCH_FAST_SLOTS, 12);
    }

    #[test]
    fn scratch_clamped_counter_tracks_only_infeasible_events() {
        debug_reset_scratch_stats();
        assert_eq!(debug_scratch_clamped(), 0);
        note_scratch_clamped("test_infeasible", u64::from(K_SCRATCH_CAP) + 4);
        assert_eq!(debug_scratch_clamped(), 1);
        note_scratch_clamped("test_infeasible", u64::from(K_SCRATCH_CAP) + 8);
        assert_eq!(debug_scratch_clamped(), 2);
        debug_reset_scratch_stats();
        assert_eq!(debug_scratch_clamped(), 0);
    }

    #[test]
    fn indirect_fast_binding_marker_and_params_record() {
        let fast = indirect_fast_binding(true, 0x1000, 0x1100, 0x2000, 0x3000);
        assert_eq!(fast.off, [0, 0, 0, 1, 0, 0]);
        assert_eq!(fast.off_va, 0x1100);
        assert_eq!(fast.gfx_args_va, 0x2000 + u64::from(K_EMU_VS_PARAMS_OFFSET));
        // The 32-byte params record fits inside the item's 64 KiB extra range.
        let rel = u64::from(K_EMU_VS_PARAMS_OFFSET) + 32;
        assert!(rel <= u64::from(K_DRAW_ARGS_OFFSET) + u64::from(mh_dxil::meta::K_DRAW_ARGS_REGION_BYTES));
        let fb = indirect_fast_binding(false, 0x1000, 0x1100, 0x2000, 0x3000);
        assert_eq!(fb.off, [0; 6]);
        assert_eq!(fb.off_va, 0x1000);
        assert_eq!(fb.gfx_args_va, 0x3000);
    }
}
