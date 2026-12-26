//! Persistent VRAM `TopologyCache` (`Tier-0 Indexed`) with LRU eviction,
//! targeted invalidation, and deterministic GPU degenerate-triangle compaction.
//!
//! Controlled by:
//! - `MESH_HYBRID_TOPO_CACHE=auto|off` (`auto` by default)
//! - `MESH_HYBRID_TOPO_CACHE_MB=<N>` (default `64` MiB)

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use mh_abi::mix64;
use mh_d3d12_raw::vtables::{ID3D12PipelineState, ID3D12Resource, ID3D12RootSignature};
use mh_d3d12_raw::ComPtr;
use mh_dxil::meta::K_SCRATCH_CAP;

use crate::root_sig::RsParamLayout;
use crate::track::{BindState, RootArg};

/// Default VRAM budget for persistent compacted index buffers (64 MiB).
///
/// v0.10.8 budget policy: `active_bytes + pending_bytes` share this cap.
/// Retired values remain accounted until their per-entry last-use fence
/// completes (`drain_released`); an `insert` that cannot fit without releasing
/// in-flight values is a conservative no-op (never over-commits or drops
/// resources the GPU may still reference).
pub const DEFAULT_TOPO_CACHE_BYTES: u64 = 64 << 20;

/// Minimum bytes accounted per cache entry (avoids infinite zero-size entries).
const MIN_ENTRY_BYTES: u64 = 256;

/// Maximum number of tracked buffers before the global invalidation bus
/// clears its map and switches to conservative fail-safe (`overflow`).
const MAX_TRACKED_BUFFERS: usize = 16384;

/// `D3D12_ROOT_PARAMETER_TYPE_*` constants used when mapping `(space, reg)` to root indices.
const RP_TABLE: u32 = 0;
const RP_CONSTS: u32 = 1;
const RP_CBV: u32 = 2;
const RP_SRV: u32 = 3;

#[inline]
pub fn topo_cache_enabled_from_env(val: Option<&str>) -> bool {
    match val {
        None => true,
        Some(v) => {
            let t = v.trim();
            !(t.eq_ignore_ascii_case("off")
                || t == "0"
                || t.eq_ignore_ascii_case("false")
                || t.eq_ignore_ascii_case("no"))
        }
    }
}

pub fn topo_cache_enabled() -> bool {
    match TOPO_ENABLED_OVERRIDE.load(Ordering::Acquire) {
        1 => return true,
        0 => return false,
        _ => {}
    }
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        let val = std::env::var("MESH_HYBRID_TOPO_CACHE").ok();
        topo_cache_enabled_from_env(val.as_deref())
    })
}

static TOPO_ENABLED_OVERRIDE: std::sync::atomic::AtomicI8 =
    std::sync::atomic::AtomicI8::new(-1);

/// Test/diagnostic override for TopologyCache enablement (`None` = env/auto).
pub fn set_topo_cache_enabled_override(value: Option<bool>) {
    TOPO_ENABLED_OVERRIDE.store(
        match value {
            Some(true) => 1,
            Some(false) => 0,
            None => -1,
        },
        Ordering::Release,
    );
}

pub fn topo_cache_budget_bytes() -> u64 {
    static BUDGET: OnceLock<u64> = OnceLock::new();
    *BUDGET.get_or_init(|| {
        std::env::var("MESH_HYBRID_TOPO_CACHE_MB")
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .filter(|&mb| mb > 0 && mb <= 2048)
            .map(|mb| mb << 20)
            .unwrap_or(DEFAULT_TOPO_CACHE_BYTES)
    })
}

// ---------------------------------------------------------------------------
// Root parameter dependency mapping
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TopoDeps {
    pub eligible: bool,
    pub srv_root_params: Vec<u32>,
    pub cbv_root_params: Vec<u32>,
    /// Root parameter indices of 32-bit root constants satisfying CBV bindings (e.g. `MeshInfo`).
    pub const_root_params: Vec<u32>,
    /// Root parameter indices of Descriptor Tables when a topology binding lives in a table.
    pub table_root_params: Vec<u32>,
    pub has_table_dep: bool,
    pub uses_group_id: bool,
    pub const_prim_count: Option<u32>,
    pub max_verts: u32,
    pub max_prims: u32,
    /// `true` if `const_prim_count` is `Some(max_prims)` (zero degenerates guaranteed).
    pub no_degenerates: bool,
}

/// Maps `StaticTopologyInfo` `(space, reg)` bindings to concrete root parameter indices
/// in `rs_params`. If any required binding cannot be mapped cleanly to a direct SRV/CBV
/// or descriptor table, returns `eligible = false` (conservative fallback to dynamic `FAST`).
pub fn resolve_topo_deps(
    info: &mh_dxil::StaticTopologyInfo,
    rs_params: &[RsParamLayout],
) -> TopoDeps {
    if !info.eligible || info.max_verts == 0 || info.max_prims == 0 {
        return TopoDeps::default();
    }
    let mut deps = TopoDeps {
        eligible: true,
        uses_group_id: info.uses_group_id,
        const_prim_count: info.const_prim_count,
        max_verts: info.max_verts,
        max_prims: info.max_prims,
        no_degenerates: info.const_prim_count == Some(info.max_prims),
        ..Default::default()
    };

    let find_direct = |typ: u32, space: u32, reg: u32| -> Option<u32> {
        rs_params
            .iter()
            .position(|p| p.typ == typ && p.space == space && p.shader_register == reg)
            .map(|i| i as u32)
    };
    let table_params: Vec<u32> = rs_params
        .iter()
        .enumerate()
        .filter(|(_, p)| p.typ == RP_TABLE)
        .map(|(i, _)| i as u32)
        .collect();

    for &(space, reg) in &info.srv_bindings {
        if let Some(rp) = find_direct(RP_SRV, space, reg) {
            if !deps.srv_root_params.contains(&rp) {
                deps.srv_root_params.push(rp);
            }
        } else if !table_params.is_empty() {
            // Conservative: depend on all descriptor table root params when exact table range isn't stored.
            deps.has_table_dep = true;
            for &tp in &table_params {
                if !deps.table_root_params.contains(&tp) {
                    deps.table_root_params.push(tp);
                }
            }
        } else {
            return TopoDeps::default();
        }
    }

    for &(space, reg) in &info.cbv_bindings {
        if let Some(rp) = find_direct(RP_CBV, space, reg) {
            if !deps.cbv_root_params.contains(&rp) {
                deps.cbv_root_params.push(rp);
            }
        } else if let Some(rp) = find_direct(RP_CONSTS, space, reg) {
            if !deps.const_root_params.contains(&rp) {
                deps.const_root_params.push(rp);
            }
        } else if !table_params.is_empty() {
            deps.has_table_dep = true;
            for &tp in &table_params {
                if !deps.table_root_params.contains(&tp) {
                    deps.table_root_params.push(tp);
                }
            }
        } else {
            return TopoDeps::default();
        }
    }

    deps.srv_root_params.sort_unstable();
    deps.cbv_root_params.sort_unstable();
    deps.const_root_params.sort_unstable();
    deps.table_root_params.sort_unstable();
    deps
}

// ---------------------------------------------------------------------------
// Cache key & hashing
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TopologyCacheKey {
    pub pso_key: u64,
    pub ox: u32,
    pub oy: u32,
    pub oz: u32,
    pub nx: u32,
    pub ny: u32,
    pub nz: u32,
    pub deps_hash: u64,
}

#[inline]
fn fold(h: u64, v: u64) -> u64 {
    mix64(h ^ mix64(v.wrapping_add(0x9E37_79B9_7F4A_7C15)))
}

/// Computes `(deps_hash, tracked_vas)` for the topology-affecting root args.
/// Returns `None` if a topology-dependent CBV lives in an `UPLOAD` heap
/// (which a game can mutate on CPU without `CopyBufferRegion` or barriers).
pub fn build_topo_deps_key(
    deps: &TopoDeps,
    bs: &BindState,
    is_upload_va: impl Fn(u64) -> bool,
) -> Option<(u64, Vec<u64>)> {
    let mut tracked_vas = Vec::with_capacity(deps.srv_root_params.len() + deps.cbv_root_params.len());
    let h = build_topo_deps_key_into(deps, bs, is_upload_va, &mut tracked_vas)?;
    Some((h, tracked_vas))
}

/// Same dependency hash as [`build_topo_deps_key`], writing the tracked VAs
/// into a caller-provided reusable buffer (avoids a heap allocation on cache
/// hits). `tracked_vas` is cleared first.
pub fn build_topo_deps_key_into(
    deps: &TopoDeps,
    bs: &BindState,
    is_upload_va: impl Fn(u64) -> bool,
    tracked_vas: &mut Vec<u64>,
) -> Option<u64> {
    tracked_vas.clear();
    let mut h = 0x517C_C1B7_2722_0A95u64;

    for &rp in &deps.srv_root_params {
        match bs.args.get(rp as usize) {
            Some(RootArg::Srv(va)) if *va != 0 => {
                h = fold(h, (u64::from(rp) << 3) | 1);
                h = fold(h, *va);
                tracked_vas.push(*va);
            }
            _ => return None,
        }
    }
    for &rp in &deps.cbv_root_params {
        match bs.args.get(rp as usize) {
            Some(RootArg::Cbv(va)) if *va != 0 => {
                if is_upload_va(*va) {
                    return None;
                }
                h = fold(h, (u64::from(rp) << 3) | 2);
                h = fold(h, *va);
                tracked_vas.push(*va);
            }
            _ => return None,
        }
    }
    for &rp in &deps.const_root_params {
        match bs.args.get(rp as usize) {
            Some(RootArg::Consts(vals)) => {
                h = fold(h, (u64::from(rp) << 3) | 4);
                h = fold(h, vals.len() as u64);
                for &v in vals {
                    h = fold(h, u64::from(v));
                }
            }
            _ => return None,
        }
    }
    for &rp in &deps.table_root_params {
        match bs.args.get(rp as usize) {
            Some(RootArg::Table(hdl)) if *hdl != 0 => {
                h = fold(h, (u64::from(rp) << 3) | 3);
                h = fold(h, *hdl);
            }
            _ => return None,
        }
    }
    Some(h)
}

// ---------------------------------------------------------------------------
// Global lock-free/low-overhead invalidation bus (fed by `hooks.rs`)
// ---------------------------------------------------------------------------

#[derive(Default)]
struct GlobalInvQueue {
    buffers: HashMap<usize, (u64, u64, bool)>,
    pending_ranges: Vec<(u64, u64)>,
    pending_psos: Vec<u64>,
    /// Set when `buffers` exceeds `MAX_TRACKED_BUFFERS`; `is_upload_heap_va`
    /// then conservatively returns `true`.
    overflow: bool,
}

fn inv_queue() -> &'static Mutex<GlobalInvQueue> {
    static Q: OnceLock<Mutex<GlobalInvQueue>> = OnceLock::new();
    Q.get_or_init(|| Mutex::new(GlobalInvQueue::default()))
}

static GLOBAL_ALL_GEN: AtomicU64 = AtomicU64::new(0);
static GLOBAL_DESC_GEN: AtomicU64 = AtomicU64::new(0);
static GLOBAL_TABLE_BUF_GEN: AtomicU64 = AtomicU64::new(0);
static GLOBAL_PENDING_SEQ: AtomicU64 = AtomicU64::new(0);

/// Bumps every global invalidation generation. Used by `GLOBAL` barriers
/// (`notify_resource_mutated(0)`) and as a conservative fail-safe when a
/// targeted resource mutation cannot be resolved.
#[inline]
fn bump_global_all_invalidation() {
    GLOBAL_ALL_GEN.fetch_add(1, Ordering::Release);
    GLOBAL_TABLE_BUF_GEN.fetch_add(1, Ordering::Release);
    GLOBAL_PENDING_SEQ.fetch_add(1, Ordering::Release);
}

/// Records a newly created buffer's GPU VA range and heap type.
pub fn register_tracked_buffer(res_ptr: usize, gpu_va: u64, size_bytes: u64, is_upload_heap: bool) {
    if !topo_cache_enabled() {
        return;
    }
    if res_ptr == 0 || gpu_va == 0 || size_bytes == 0 {
        return;
    }
    let Ok(mut q_guard) = inv_queue().lock() else {
        return;
    };
    let q = &mut *q_guard;
    if !q.buffers.contains_key(&res_ptr) && q.buffers.len() >= MAX_TRACKED_BUFFERS {
        // Tracking cap reached: clear the map, invalidate everything and set
        // overflow so `is_upload_heap_va` conservatively returns true.
        q.buffers.clear();
        q.overflow = true;
        bump_global_all_invalidation();
    }
    q.buffers.insert(res_ptr, (gpu_va, size_bytes, is_upload_heap));
}

/// Removes a tracked buffer; when the topology cache is enabled, queues its VA
/// range as pending invalidation and bumps the relevant generations.
pub fn unregister_tracked_buffer(res_ptr: usize) {
    if res_ptr == 0 {
        return;
    }
    let Ok(mut q_guard) = inv_queue().lock() else {
        return;
    };
    let q = &mut *q_guard;
    let Some(&(gpu_va, size_bytes, _)) = q.buffers.get(&res_ptr) else {
        return;
    };
    if topo_cache_enabled() {
        if gpu_va != 0 && size_bytes != 0 {
            q.pending_ranges.push((gpu_va, size_bytes));
        }
        GLOBAL_TABLE_BUF_GEN.fetch_add(1, Ordering::Release);
        GLOBAL_PENDING_SEQ.fetch_add(1, Ordering::Release);
    }
    q.buffers.remove(&res_ptr);
}

/// Checks if a GPU virtual address belongs to a tracked `UPLOAD`-heap buffer.
pub fn is_upload_heap_va(va: u64) -> bool {
    if va == 0 {
        return false;
    }
    let Ok(q) = inv_queue().lock() else {
        return true; // fail-safe: treat as upload if lock poisoned
    };
    if q.overflow {
        return true;
    }
    q.buffers
        .values()
        .any(|&(base, size, is_upload)| is_upload && va >= base && va < base.saturating_add(size))
}

/// Notifies the topology cache that a game resource may have been mutated
/// (via `CopyBufferRegion`, `CopyResource`, UAV barrier, legacy transition from
/// `UNORDERED_ACCESS`/`COPY_DEST`, or an Enhanced Barrier).
///
/// - `res_ptr == 0` (Enhanced Barrier `D3D12_BARRIER_TYPE_GLOBAL` with
///   write/UAV access): bumps `GLOBAL_ALL_GEN`, `GLOBAL_TABLE_BUF_GEN` and
///   `GLOBAL_PENDING_SEQ`, invalidating every cached entry on next sync.
/// - `res_ptr != 0` (including `D3D12_BARRIER_TYPE_BUFFER`): queues the tracked
///   buffer's full GPU VA range `(gpu_va, size)` for `invalidate_va_range`
///   (buffer-barrier subranges are conservatively widened to the whole
///   resource) and bumps `GLOBAL_TABLE_BUF_GEN` + `GLOBAL_PENDING_SEQ`.
///   Untracked resources conservatively bump `GLOBAL_TABLE_BUF_GEN`.
pub fn notify_resource_mutated(res_ptr: usize) {
    if !topo_cache_enabled() {
        return;
    }
    if res_ptr == 0 {
        bump_global_all_invalidation();
        return;
    }
    match inv_queue().lock() {
        Ok(mut q) => {
            if let Some(&(va, size, _)) = q.buffers.get(&res_ptr) {
                if va != 0 && size != 0 {
                    q.pending_ranges.push((va, size));
                }
                GLOBAL_TABLE_BUF_GEN.fetch_add(1, Ordering::Release);
                GLOBAL_PENDING_SEQ.fetch_add(1, Ordering::Release);
            } else {
                // Unknown resource mutated (e.g. created before tracking): conservatively
                // bump table_buf_gen so table-backed entries refresh without hurting direct SRV caches.
                GLOBAL_TABLE_BUF_GEN.fetch_add(1, Ordering::Release);
            }
        }
        Err(_) => {
            // Lock poisoned: cannot resolve the tracked VA range; fail safe by
            // invalidating everything instead of returning with stale entries.
            bump_global_all_invalidation();
        }
    }
}

/// Notifies the topology cache that a shader resource / UAV descriptor was created or updated.
pub fn notify_descriptor_mutated() {
    if !topo_cache_enabled() {
        return;
    }
    GLOBAL_DESC_GEN.fetch_add(1, Ordering::Release);
}

/// Notifies the topology cache that a PSO key was released/unregistered.
pub fn notify_pso_released(pso_key: u64) {
    if pso_key == 0 || !topo_cache_enabled() {
        return;
    }
    if let Ok(mut q) = inv_queue().lock() {
        q.pending_psos.push(pso_key);
        GLOBAL_PENDING_SEQ.fetch_add(1, Ordering::Release);
    }
}

#[derive(Clone, Copy, Debug)]
pub struct InvSnapshot {
    pub all_gen: u64,
    pub desc_gen: u64,
    pub table_buf_gen: u64,
}

pub fn current_inv_snapshot() -> InvSnapshot {
    InvSnapshot {
        all_gen: GLOBAL_ALL_GEN.load(Ordering::Acquire),
        desc_gen: GLOBAL_DESC_GEN.load(Ordering::Acquire),
        table_buf_gen: GLOBAL_TABLE_BUF_GEN.load(Ordering::Acquire),
    }
}

// ---------------------------------------------------------------------------
// TopologyCache miss plan / limits (pure, unit-testable)
// ---------------------------------------------------------------------------

/// D3D12 maximum thread groups per Dispatch dimension.
pub const MAX_DISPATCH_DIM: u32 = 65535;
/// D3D12 maximum thread groups per Dimension for `Dispatch`.
pub const MAX_COMPUTE_GROUPS_PER_DIM: u32 = 65535;

/// Hardware/contract maximum distinct R16 vertex indices (0..=65535 -> 65536 values).
pub const R16_INDEX_LIMIT: u64 = 65536;

/// Validated memory layout for a `TopologyCache` miss chunk.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TopoMissPlan {
    pub groups: u64,
    pub max_prims_total: u64,
    pub max_indices: u64,
    pub num_blocks: u64,
    pub idx_bytes_aligned: u64,
    pub args_off: u64,
    pub blocks_off: u64,
    pub blocks_bytes: u64,
    pub alloc_bytes: u64,
}

/// Plans a `TopologyCache` miss allocation, returning `None` (fail-safe to
/// dynamic FAST) whenever any D3D12 limit, alignment, overflow, or R16 index
/// contract cannot be guaranteed. Pure so the guards are unit-testable.
#[allow(clippy::too_many_arguments)]
pub fn plan_topo_miss(
    nx: u32,
    ny: u32,
    nz: u32,
    max_prims: u32,
    max_verts: u32,
    max_groups: u32,
    index_r16: bool,
    need_compact: bool,
) -> Option<TopoMissPlan> {
    if nx == 0 || ny == 0 || nz == 0 {
        return None;
    }
    if nx > MAX_DISPATCH_DIM || ny > MAX_DISPATCH_DIM || nz > MAX_DISPATCH_DIM {
        return None;
    }
    let groups = u64::from(nx)
        .checked_mul(u64::from(ny))?
        .checked_mul(u64::from(nz))?;
    if groups == 0 || max_groups == 0 || groups > u64::from(max_groups) {
        return None;
    }
    // R16 indices are uint16: the full chunk must fit in 0..=65535 vertices.
    if index_r16 {
        if max_verts == 0 {
            return None;
        }
        let verts = u64::from(max_verts).checked_mul(groups)?;
        if verts > R16_INDEX_LIMIT {
            return None;
        }
    }
    let max_prims_total = groups.checked_mul(u64::from(max_prims))?;
    if max_prims_total == 0 || max_prims_total > u64::from(u32::MAX) {
        return None;
    }
    let max_indices = max_prims_total.checked_mul(3)?;
    if max_indices == 0 || max_indices > u64::from(u32::MAX) {
        return None;
    }
    let idx_bytes = max_indices.checked_mul(2)?;
    if idx_bytes > u64::from(K_SCRATCH_CAP) {
        return None;
    }
    let idx_bytes_aligned = idx_bytes.checked_add(255)? & !255u64;
    let num_blocks = max_prims_total.div_ceil(256);
    if num_blocks == 0 || num_blocks > u64::from(MAX_COMPUTE_GROUPS_PER_DIM) {
        return None;
    }
    let args_off = idx_bytes_aligned;
    if args_off > u64::from(u32::MAX) {
        return None;
    }
    let blocks_off = args_off.checked_add(256)?;
    if blocks_off > u64::from(u32::MAX) {
        return None;
    }
    let blocks_bytes = num_blocks.checked_mul(4)?.checked_add(255)? & !255u64;
    let alloc_bytes = if need_compact {
        blocks_off.checked_add(blocks_bytes)?
    } else {
        args_off.max(256)
    };
    if alloc_bytes == 0 {
        return None;
    }
    Some(TopoMissPlan {
        groups,
        max_prims_total,
        max_indices,
        num_blocks,
        idx_bytes_aligned,
        args_off,
        blocks_off,
        blocks_bytes,
        alloc_bytes,
    })
}

/// Clamps an async readback `resolved_index_count` to the buffer's real
/// `max_indices`. Returns `(draw_count, invalid_was_clamped)`. A zero or
/// out-of-range readback is ignored and the uncompacted upper bound is used.
pub fn sanitize_resolved_index_count(resolved: Option<u32>, max_indices: u32) -> (u32, bool) {
    match resolved {
        Some(n) if n > 0 && n <= max_indices => (n, false),
        Some(_) => (max_indices, true),
        None => (max_indices, false),
    }
}

// ---------------------------------------------------------------------------
// Dynamic-mesh detector (all-miss dispatches with varying topology signature)
// ---------------------------------------------------------------------------

/// Consecutive all-miss dispatches with a *varying* topology signature required
/// before a PSO is treated as dynamic and bypasses TopologyCache.
pub const TOPO_DYNAMIC_MISS_THRESHOLD: u32 = 4;
/// Number of dispatches of a dynamic PSO that bypass TopologyCache before a
/// single re-probe dispatch is allowed. A missed probe re-arms this cooldown.
pub const TOPO_DYNAMIC_SKIP_COOLDOWN: u32 = 64;
/// Maximum distinct PSO keys tracked by the dynamic detector. If a new key
/// would exceed this, the map is cleared (bounded memory, conservative reset).
pub const TOPO_DYNAMIC_MAX_PSOS: usize = 4096;

/// Topology signature of a dispatch that fully missed TopologyCache.
/// Includes the topology dependency hash plus the dispatch grid and chunk dims.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TopoDynamicSig {
    pub deps_hash: u64,
    pub x: u32,
    pub y: u32,
    pub z: u32,
    pub cx: u32,
    pub cy: u32,
    pub cz: u32,
}

#[derive(Clone, Copy, Debug, Default)]
struct TopoPsoDynamicState {
    /// Signature of the last all-miss dispatch for this PSO.
    last_sig: Option<TopoDynamicSig>,
    /// Consecutive all-miss dispatches whose signature differed from the
    /// previous all-miss signature (eviction misses reuse the same signature
    /// and must not disable a static mesh).
    varying_miss_streak: u32,
    /// Dispatch count still to skip for this PSO.
    skip_remaining: u32,
    /// True once the cooldown reached zero; the next route entry is the single
    /// re-probe (hit -> clear state; all-miss -> re-arm cooldown).
    probing: bool,
}

/// Bounded per-PSO detector for meshes whose topology-affecting inputs change
/// every dispatch. Pure/GPU-free so the policy is unit-testable.
#[derive(Debug, Default)]
struct TopoDynamicDetector {
    states: HashMap<u64, TopoPsoDynamicState>,
}

impl TopoDynamicDetector {
    /// Returns true when `pso_key` is in cooldown and this dispatch must bypass
    /// TopologyCache completely. Decrements the remaining skip count; when it
    /// reaches zero the following dispatch becomes the re-probe.
    fn should_skip(&mut self, pso_key: u64) -> bool {
        if self.states.is_empty() {
            return false;
        }
        let Some(st) = self.states.get_mut(&pso_key) else {
            return false;
        };
        if st.skip_remaining == 0 {
            return false;
        }
        st.skip_remaining -= 1;
        if st.skip_remaining == 0 {
            st.probing = true;
        }
        true
    }

    /// Any hit (or stable all-hit batch) clears the state for this PSO.
    fn record_hit(&mut self, pso_key: u64) {
        if self.states.is_empty() {
            return;
        }
        self.states.remove(&pso_key);
    }

    /// Records an all-miss dispatch with signature `sig`.
    fn record_all_miss(&mut self, pso_key: u64, sig: TopoDynamicSig) {
        if !self.states.contains_key(&pso_key) && self.states.len() >= TOPO_DYNAMIC_MAX_PSOS {
            self.states.clear();
        }
        let st = self.states.entry(pso_key).or_default();
        if st.probing {
            // Re-probe missed: re-arm the bounded cooldown.
            st.probing = false;
            st.skip_remaining = TOPO_DYNAMIC_SKIP_COOLDOWN;
            st.varying_miss_streak = 0;
            st.last_sig = Some(sig);
            return;
        }
        match st.last_sig {
            Some(prev) if prev == sig => {
                // Same signature: eviction/budget miss of a static topology.
                // Do not accumulate a varying streak.
                st.varying_miss_streak = 0;
                st.last_sig = Some(sig);
            }
            _ => {
                st.last_sig = Some(sig);
                st.varying_miss_streak = st.varying_miss_streak.saturating_add(1);
            }
        }
        if st.varying_miss_streak >= TOPO_DYNAMIC_MISS_THRESHOLD {
            st.varying_miss_streak = 0;
            st.skip_remaining = TOPO_DYNAMIC_SKIP_COOLDOWN;
            st.probing = false;
        }
    }

    fn clear_pso(&mut self, pso_key: u64) {
        if !self.states.is_empty() {
            self.states.remove(&pso_key);
        }
    }

    fn clear_all(&mut self) {
        if !self.states.is_empty() {
            self.states.clear();
        }
    }
}

static TOPO_DYNAMIC_SKIPS: AtomicU64 = AtomicU64::new(0);

/// Number of dispatches that bypassed TopologyCache because the dynamic-mesh
/// detector classified their PSO as dynamic (diagnostic/test counter).
pub fn debug_topo_dynamic_skips() -> u64 {
    TOPO_DYNAMIC_SKIPS.load(Ordering::Relaxed)
}

/// Resets TopologyCache dynamic-detector diagnostic counters (tests).
pub fn debug_reset_topo_dynamic_stats() {
    TOPO_DYNAMIC_SKIPS.store(0, Ordering::Relaxed);
}

/// Records one dispatch skipped by the dynamic detector.
#[inline]
pub fn note_topo_dynamic_skip() {
    TOPO_DYNAMIC_SKIPS.fetch_add(1, Ordering::Relaxed);
}

// ---------------------------------------------------------------------------
// Generic LRU + Invalidation Cache Store (pure, unit-testable without GPU)
// ---------------------------------------------------------------------------

struct StoreEntry<V> {
    /// Monotonic per-instance entry identity (`0` is never assigned). Usage and
    /// retirement are accounted by id, never by `TopologyCacheKey`, so a
    /// retired entry and a newly inserted entry with the same key cannot alias
    /// each other's `pending_uses`/fence across command lists.
    id: u64,
    value: V,
    tracked_vas: Vec<u64>,
    has_table_dep: bool,
    created_desc_gen: u64,
    created_table_buf_gen: u64,
    byte_size: u64,
    last_used_tick: u64,
    /// Highest device submission fence observed using this entry (`0` = never
    /// used by a submitted command list yet).
    last_used_fence: u64,
    /// Number of recorded (possibly still unsubmitted) command list uses of
    /// this exact entry instance. While `> 0` the entry must never be released
    /// even if retired from the active map.
    pending_uses: u32,
}

struct PendingRelease<V> {
    /// Entry identity preserved across active -> retired transition.
    id: u64,
    value: V,
    last_used_fence: u64,
    /// `u64::MAX` while `pending_uses > 0` (release is blocked on submission).
    fence: u64,
    pending_uses: u32,
    byte_size: u64,
}

pub struct TopoCacheStore<V> {
    entries: HashMap<TopologyCacheKey, StoreEntry<V>>,
    /// Retired values awaiting GPU completion before their COM resources may be
    /// released. Each entry records its instance `id`, `pending_uses`, and the
    /// fence value that must complete first.
    pending_release: Vec<PendingRelease<V>>,
    /// Monotonic entry id allocator (never 0, never reused).
    next_id: u64,
    max_bytes: u64,
    active_bytes: u64,
    pending_bytes: u64,
    /// Highest `completed_fence` observed through `drain_released`. Before the
    /// first drain call this is `None` so evictions never drop a value eagerly
    /// without an explicit completion observation.
    last_completed_fence: Option<u64>,
    tick: u64,
    seen_all_gen: u64,
    seen_pending_seq: u64,
    pub hits: u64,
    pub misses: u64,
    pub evictions: u64,
    pub invalidations: u64,
    /// Dynamic-mesh detector state (bounded, per-device through this store).
    topo_dynamic: TopoDynamicDetector,
}

impl<V> TopoCacheStore<V> {
    pub fn new(max_bytes: u64) -> Self {
        Self {
            entries: HashMap::new(),
            pending_release: Vec::new(),
            next_id: 0,
            max_bytes: max_bytes.max(MIN_ENTRY_BYTES),
            active_bytes: 0,
            pending_bytes: 0,
            last_completed_fence: None,
            tick: 0,
            seen_all_gen: GLOBAL_ALL_GEN.load(Ordering::Acquire),
            seen_pending_seq: GLOBAL_PENDING_SEQ.load(Ordering::Acquire),
            hits: 0,
            misses: 0,
            evictions: 0,
            invalidations: 0,
            topo_dynamic: TopoDynamicDetector::default(),
        }
    }

    fn alloc_id(&mut self) -> u64 {
        loop {
            self.next_id = self.next_id.wrapping_add(1);
            if self.next_id != 0 {
                return self.next_id;
            }
        }
    }

    /// Number of retired values retained awaiting GPU completion.
    pub fn pending_release_len(&self) -> usize {
        self.pending_release.len()
    }

    /// Minimum fence value among pending retired entries (for diagnostics/tests).
    pub fn pending_release_min_fence(&self) -> Option<u64> {
        self.pending_release.iter().map(|p| p.fence).min()
    }

    /// Bytes held by active cache entries.
    pub fn active_bytes(&self) -> u64 {
        self.active_bytes
    }

    /// Bytes held by retired entries awaiting GPU completion (`Drop` deferred).
    pub fn pending_bytes(&self) -> u64 {
        self.pending_bytes
    }

    /// Increments `pending_uses` on the exact entry instance `id` (active or
    /// already retired into `pending_release`). No-op if `id` is unknown.
    pub fn mark_used(&mut self, id: u64) {
        if id == 0 {
            return;
        }
        if let Some(e) = self.entries.values_mut().find(|e| e.id == id) {
            e.pending_uses = e.pending_uses.saturating_add(1);
        }
        if let Some(p) = self.pending_release.iter_mut().find(|p| p.id == id) {
            p.pending_uses = p.pending_uses.saturating_add(1);
            p.fence = u64::MAX;
        }
    }

    /// Seals a submitted command list: for every `(entry_id, use_count)` pair,
    /// decrements that exact entry's `pending_uses` and updates its
    /// `last_used_fence = max(last_used_fence, fence)`. A retired entry
    /// previously blocked at `u64::MAX` becomes releasable once it reaches zero
    /// pending uses. Never affects other entries sharing the same cache key.
    pub fn seal_submission(&mut self, uses: &[(u64, u32)], fence: u64) {
        let f = fence.max(1);
        for &(id, count) in uses {
            if id == 0 || count == 0 {
                continue;
            }
            if let Some(e) = self.entries.values_mut().find(|e| e.id == id) {
                e.last_used_fence = e.last_used_fence.max(f);
                e.pending_uses = e.pending_uses.saturating_sub(count);
            }
            if let Some(p) = self.pending_release.iter_mut().find(|p| p.id == id) {
                p.last_used_fence = p.last_used_fence.max(f);
                p.pending_uses = p.pending_uses.saturating_sub(count);
                if p.fence == u64::MAX && p.pending_uses == 0 {
                    p.fence = p.last_used_fence;
                }
            }
        }
    }

    /// Cancels `count` pending uses on the exact entry instance `id` for a
    /// command list that was reset/destroyed without being submitted. If a
    /// retired entry drops to zero pending uses its fence becomes
    /// `last_used_fence` (`0` if never sealed, so the next `drain_released`
    /// releases it). Never affects other entries sharing the same key.
    pub fn cancel_pending_use(&mut self, id: u64, count: u32) {
        if id == 0 || count == 0 {
            return;
        }
        if let Some(e) = self.entries.values_mut().find(|e| e.id == id) {
            e.pending_uses = e.pending_uses.saturating_sub(count);
        }
        if let Some(p) = self.pending_release.iter_mut().find(|p| p.id == id) {
            p.pending_uses = p.pending_uses.saturating_sub(count);
            if p.fence == u64::MAX && p.pending_uses == 0 {
                p.fence = p.last_used_fence;
            }
        }
    }

    /// Forces retirement of the exact active entry instance `id` (used when a
    /// command list that created an entry is reset/destroyed without submitting,
    /// so a later command list cannot hit a resource whose contents were never
    /// generated). Returns `true` if the entry was active and got retired.
    /// Values sharing the same key under a different id are untouched.
    pub fn force_retire_id(&mut self, id: u64, _reason: &str) -> bool {
        if id == 0 {
            return false;
        }
        let Some(key) = self
            .entries
            .iter()
            .find(|(_, e)| e.id == id)
            .map(|(k, _)| *k)
        else {
            return false;
        };
        let Some(ev) = self.entries.remove(&key) else {
            return false;
        };
        self.active_bytes = self.active_bytes.saturating_sub(ev.byte_size);
        self.invalidations += 1;
        self.retire_value(
            ev.id,
            ev.value,
            ev.byte_size,
            ev.last_used_fence,
            ev.pending_uses,
        );
        true
    }

    /// Retains a value that could not be inserted into the active cache
    /// (budget pressure) but whose GPU resources are referenced by the command
    /// list currently being recorded. Returns the brand-new entry `id`; the
    /// entry is kept pending with one unsealed use so
    /// `seal_submission`/`cancel_pending_use` for that id release it only after
    /// the GPU fence completes (or immediately on the next drain after cancel).
    pub fn hold_retired(&mut self, _key: TopologyCacheKey, value: V, byte_size: u64) -> u64 {
        let cost = byte_size.max(MIN_ENTRY_BYTES);
        let id = self.alloc_id();
        self.pending_release.push(PendingRelease {
            id,
            value,
            last_used_fence: 0,
            fence: u64::MAX,
            pending_uses: 1,
            byte_size: cost,
        });
        self.pending_bytes = self.pending_bytes.saturating_add(cost);
        id
    }

    /// Drops retired values whose stamped fence value has completed
    /// (`fence == 0 || fence <= completed_fence`) and that have no pending
    /// uses. Entries blocked at `u64::MAX` (unsubmitted command list) are
    /// retained until `seal_submission` / `cancel_pending_use` unblocks them.
    pub fn drain_released(&mut self, completed_fence: u64) -> usize {
        self.last_completed_fence = Some(
            self.last_completed_fence
                .map_or(completed_fence, |prev| prev.max(completed_fence)),
        );
        if self.pending_release.is_empty() {
            return 0;
        }
        let before = self.pending_release.len();
        let mut kept = Vec::with_capacity(before);
        for p in self.pending_release.drain(..) {
            let releasable = p.pending_uses == 0
                && p.fence != u64::MAX
                && (p.fence == 0 || p.fence <= completed_fence);
            if releasable {
                self.pending_bytes = self.pending_bytes.saturating_sub(p.byte_size);
                drop(p.value);
            } else {
                kept.push(p);
            }
        }
        self.pending_release = kept;
        before - self.pending_release.len()
    }

    /// Releases every pending retained value (device reset / final teardown).
    pub fn clear_pending_release(&mut self) {
        self.pending_release.clear();
        self.pending_bytes = 0;
        self.topo_dynamic.clear_all();
    }

    fn retire_value(
        &mut self,
        id: u64,
        value: V,
        byte_size: u64,
        last_used_fence: u64,
        pending_uses: u32,
    ) {
        let fence = if pending_uses > 0 {
            u64::MAX
        } else {
            last_used_fence
        };
        self.pending_release.push(PendingRelease {
            id,
            value,
            last_used_fence,
            fence,
            pending_uses,
            byte_size,
        });
        self.pending_bytes = self.pending_bytes.saturating_add(byte_size);
    }

    fn remove_active_to_pending(&mut self, key: &TopologyCacheKey) -> bool {
        if let Some(ev) = self.entries.remove(key) {
            self.active_bytes = self.active_bytes.saturating_sub(ev.byte_size);
            self.retire_value(
                ev.id,
                ev.value,
                ev.byte_size,
                ev.last_used_fence,
                ev.pending_uses,
            );
            true
        } else {
            false
        }
    }

    #[inline]
    fn entry_safe_to_drop(last_completed: Option<u64>, e: &StoreEntry<V>) -> bool {
        e.pending_uses == 0
            && e.last_used_fence != u64::MAX
            && last_completed.is_some_and(|c| e.last_used_fence <= c)
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Total accounted bytes (active + retired-but-pending release).
    pub fn total_bytes(&self) -> u64 {
        self.active_bytes.saturating_add(self.pending_bytes)
    }

    /// Returns true if `key` is currently present in the active map.
    pub fn contains_active(&self, key: &TopologyCacheKey) -> bool {
        self.entries.contains_key(key)
    }

    /// Returns true if `key` is an active entry that cannot be coordinated by
    /// descriptor/table generations (a stable cache hit for admission planning).
    pub fn active_is_table_independent(&self, key: &TopologyCacheKey) -> bool {
        self.entries.get(key).is_some_and(|e| !e.has_table_dep)
    }

    /// Classification helper for batch planning: `None` when `key` is not
    /// active, `Some(has_table_dep)` when it is. One HashMap lookup.
    pub fn active_has_table_dep(&self, key: &TopologyCacheKey) -> Option<bool> {
        self.entries.get(key).map(|e| e.has_table_dep)
    }

    /// Dynamic-mesh detector: true when this dispatch must bypass
    /// TopologyCache (consumes one cooldown skip).
    pub fn topo_dynamic_should_skip(&mut self, pso_key: u64) -> bool {
        self.topo_dynamic.should_skip(pso_key)
    }

    /// Dynamic-mesh detector: observes a dispatch with at least one cache hit
    /// (clears the PSO state).
    pub fn topo_dynamic_record_hit(&mut self, pso_key: u64) {
        self.topo_dynamic.record_hit(pso_key);
    }

    /// Dynamic-mesh detector: observes an all-miss dispatch signature.
    pub fn topo_dynamic_record_all_miss(&mut self, pso_key: u64, sig: TopoDynamicSig) {
        self.topo_dynamic.record_all_miss(pso_key, sig);
    }

    /// Number of PSOs currently tracked by the dynamic detector (tests).
    pub fn topo_dynamic_tracked_psos(&self) -> usize {
        self.topo_dynamic.states.len()
    }

    /// Non-mutating admission gate for a batch of chunks about to be recorded.
    /// `touched_keys` are active keys that may be hit by the batch (and therefore
    /// must not be counted as evictable), and `new_bytes` is the conservative sum
    /// of every chunk's entry cost (hits included).
    ///
    /// Returns `true` only if active entries can be admitted via `insert_checked`
    /// without `active_bytes + pending_bytes` ever exceeding `max_bytes`: pending
    /// retired values are never reclaimable, and only already-completed active
    /// entries outside `touched_keys` may be evicted LRU. When this gate rejects,
    /// callers must fall back to the non-cached dynamic path instead of retaining
    /// an over-budget value via `hold_retired`.
    pub fn can_admit_batch(&self, touched_keys: &[TopologyCacheKey], new_bytes: u64) -> bool {
        if new_bytes == 0 {
            return true;
        }
        if new_bytes > self.max_bytes {
            return false;
        }
        if self.pending_bytes.saturating_add(new_bytes) > self.max_bytes {
            return false;
        }
        let total = self
            .active_bytes
            .saturating_add(self.pending_bytes)
            .saturating_add(new_bytes);
        if total <= self.max_bytes {
            return true;
        }
        let need = total - self.max_bytes;
        let evictable: u64 = self
            .entries
            .iter()
            .filter(|(k, e)| {
                !touched_keys.contains(k)
                    && Self::entry_safe_to_drop(self.last_completed_fence, e)
            })
            .map(|(_, e)| e.byte_size)
            .sum();
        evictable >= need
    }

    pub fn sync_global_invalidations(&mut self) {
        let all_gen = GLOBAL_ALL_GEN.load(Ordering::Acquire);
        if all_gen != self.seen_all_gen {
            self.seen_all_gen = all_gen;
            self.invalidate_all();
        }
        let seq = GLOBAL_PENDING_SEQ.load(Ordering::Acquire);
        if seq != self.seen_pending_seq {
            self.seen_pending_seq = seq;
            let (ranges, psos) = if let Ok(mut q) = inv_queue().lock() {
                (
                    core::mem::take(&mut q.pending_ranges),
                    core::mem::take(&mut q.pending_psos),
                )
            } else {
                (Vec::new(), Vec::new())
            };
            for (va, size) in ranges {
                self.invalidate_va_range(va, size);
            }
            for pk in psos {
                self.invalidate_pso(pk);
            }
        }
        // Re-check `GLOBAL_ALL_GEN` after draining pending ranges so a global
        // barrier racing between the two loads above cannot leave entries
        // valid for this sync round.
        let all_gen_post = GLOBAL_ALL_GEN.load(Ordering::Acquire);
        if all_gen_post != self.seen_all_gen {
            self.seen_all_gen = all_gen_post;
            self.invalidate_all();
        }
    }

    /// Looks up the active entry for `key` and returns its instance `id`
    /// alongside the mutable value so callers can account per-entry uses.
    pub fn get_mut_with_id(&mut self, key: &TopologyCacheKey) -> Option<(u64, &mut V)> {
        let desc_gen = GLOBAL_DESC_GEN.load(Ordering::Acquire);
        let tb_gen = GLOBAL_TABLE_BUF_GEN.load(Ordering::Acquire);
        if let Some(e) = self.entries.get(key) {
            if e.has_table_dep
                && (e.created_desc_gen != desc_gen || e.created_table_buf_gen != tb_gen)
            {
                let removed = self.entries.remove(key).unwrap();
                self.active_bytes = self.active_bytes.saturating_sub(removed.byte_size);
                self.invalidations += 1;
                self.misses += 1;
                self.retire_value(
                    removed.id,
                    removed.value,
                    removed.byte_size,
                    removed.last_used_fence,
                    removed.pending_uses,
                );
                return None;
            }
        }
        if let Some(e) = self.entries.get_mut(key) {
            self.tick = self.tick.wrapping_add(1);
            e.last_used_tick = self.tick;
            self.hits += 1;
            let id = e.id;
            Some((id, &mut e.value))
        } else {
            self.misses += 1;
            None
        }
    }

    pub fn get_mut(&mut self, key: &TopologyCacheKey) -> Option<&mut V> {
        self.get_mut_with_id(key).map(|(_, v)| v)
    }

    /// Attempts to insert an entry into the active cache. Returns `Ok(())` when
    /// inserted and `Err(value)` (leaving active entries untouched) when the
    /// budget cannot accommodate it. Retiring an active LRU entry cannot free
    /// budget by itself (retired values stay accounted in `pending_bytes` until
    /// their GPU fence completes), so eviction is only performed for entries
    /// that are already safe to drop (`pending_uses == 0` and
    /// `last_used_fence <= last_completed_fence`). Everything else is a
    /// conservative no-op.
    pub fn insert_checked(
        &mut self,
        key: TopologyCacheKey,
        value: V,
        tracked_vas: Vec<u64>,
        has_table_dep: bool,
        byte_size: u64,
        inv: InvSnapshot,
    ) -> Result<u64, V> {
        let cost = byte_size.max(MIN_ENTRY_BYTES);
        if cost > self.max_bytes {
            return Err(value);
        }
        let mut active = self.active_bytes;
        let mut pending = self.pending_bytes;

        // Replacing an active key retires the old instance first; it remains in
        // the pending budget until its own GPU fence completes.
        if let Some(old) = self.entries.remove(&key) {
            active = active.saturating_sub(old.byte_size);
            pending = pending.saturating_add(old.byte_size);
            let fence = if old.pending_uses > 0 {
                u64::MAX
            } else {
                old.last_used_fence
            };
            self.pending_release.push(PendingRelease {
                id: old.id,
                value: old.value,
                last_used_fence: old.last_used_fence,
                fence,
                pending_uses: old.pending_uses,
                byte_size: old.byte_size,
            });
        }

        // If pending retired bytes alone leave no room, do not disturb active
        // entries: conservative no-op.
        if pending.saturating_add(cost) > self.max_bytes {
            self.active_bytes = active;
            self.pending_bytes = pending;
            return Err(value);
        }

        if active.saturating_add(pending).saturating_add(cost) > self.max_bytes {
            let need = active
                .saturating_add(pending)
                .saturating_add(cost)
                .saturating_sub(self.max_bytes);
            let last_completed = self.last_completed_fence;
            let mut candidates: Vec<(u64, TopologyCacheKey, u64)> = self
                .entries
                .iter()
                .filter(|(_, e)| Self::entry_safe_to_drop(last_completed, e))
                .map(|(k, e)| (e.last_used_tick, *k, e.byte_size))
                .collect();
            candidates.sort_unstable_by_key(|(tick, _, _)| *tick);
            let mut freed = 0u64;
            let mut chosen: Vec<TopologyCacheKey> = Vec::new();
            for &(_, k, sz) in &candidates {
                if freed >= need {
                    break;
                }
                freed = freed.saturating_add(sz);
                chosen.push(k);
            }
            if freed < need {
                self.active_bytes = active;
                self.pending_bytes = pending;
                return Err(value);
            }
            for k in chosen {
                if let Some(ev) = self.entries.remove(&k) {
                    active = active.saturating_sub(ev.byte_size);
                    self.evictions += 1;
                    // Safe: no pending uses and its last GPU fence was already
                    // observed completed by `drain_released`.
                    drop(ev.value);
                }
            }
        }
        if active.saturating_add(pending).saturating_add(cost) > self.max_bytes {
            self.active_bytes = active;
            self.pending_bytes = pending;
            return Err(value);
        }
        self.tick = self.tick.wrapping_add(1);
        let id = self.alloc_id();
        self.active_bytes = active.saturating_add(cost);
        self.pending_bytes = pending;
        self.entries.insert(
            key,
            StoreEntry {
                id,
                value,
                tracked_vas,
                has_table_dep,
                created_desc_gen: inv.desc_gen,
                created_table_buf_gen: inv.table_buf_gen,
                byte_size: cost,
                last_used_tick: self.tick,
                last_used_fence: 0,
                pending_uses: 0,
            },
        );
        Ok(id)
    }

    /// Inserts or, when the budget rejects the active slot, retains the value
    /// pending release under its own fresh `id`. Returns `(entry_id,
    /// inserted_active)`:
    /// - `inserted_active == true`: entry is active with `pending_uses == 0`;
    ///   the caller must `mark_used(entry_id)` for this recording use.
    /// - `inserted_active == false`: entry was retained via `hold_retired` with
    ///   one unsealed pending use already accounted; the caller must NOT
    ///   `mark_used` again (but still seals/cancels `(entry_id, 1)`).
    pub fn insert_or_defer(
        &mut self,
        key: TopologyCacheKey,
        value: V,
        tracked_vas: Vec<u64>,
        has_table_dep: bool,
        byte_size: u64,
        inv: InvSnapshot,
    ) -> (u64, bool) {
        match self.insert_checked(key, value, tracked_vas, has_table_dep, byte_size, inv) {
            Ok(id) => (id, true),
            Err(value) => {
                let id = self.hold_retired(key, value, byte_size);
                (id, false)
            }
        }
    }

    /// Convenience wrapper matching the historical `insert` signature: drops
    /// `value` when the conservative budget check rejects the entry. Returns
    /// the assigned entry id, or `0` when rejected/dropped.
    pub fn insert(
        &mut self,
        key: TopologyCacheKey,
        value: V,
        tracked_vas: Vec<u64>,
        has_table_dep: bool,
        byte_size: u64,
        inv: InvSnapshot,
    ) -> u64 {
        self.insert_checked(key, value, tracked_vas, has_table_dep, byte_size, inv)
            .unwrap_or_default()
    }

    pub fn invalidate_va_range(&mut self, va: u64, size: u64) {
        let end = va.saturating_add(size.max(1));
        let hit_keys: Vec<TopologyCacheKey> = self
            .entries
            .iter()
            .filter(|(_, e)| e.tracked_vas.iter().any(|&t| t >= va && t < end))
            .map(|(k, _)| *k)
            .collect();
        let mut count = 0u64;
        for k in &hit_keys {
            if self.remove_active_to_pending(k) {
                count += 1;
            }
        }
        if count != 0 {
            self.invalidations += count;
        }
    }

    pub fn invalidate_pso(&mut self, pso_key: u64) {
        self.topo_dynamic.clear_pso(pso_key);
        let hit_keys: Vec<TopologyCacheKey> = self
            .entries
            .iter()
            .filter(|(k, _)| k.pso_key == pso_key)
            .map(|(k, _)| *k)
            .collect();
        let mut count = 0u64;
        for k in &hit_keys {
            if self.remove_active_to_pending(k) {
                count += 1;
            }
        }
        if count != 0 {
            self.invalidations += count;
        }
    }

    pub fn invalidate_all(&mut self) {
        self.topo_dynamic.clear_all();
        if !self.entries.is_empty() {
            let n = self.entries.len() as u64;
            let keys: Vec<TopologyCacheKey> = self.entries.keys().copied().collect();
            for k in keys {
                let _ = self.remove_active_to_pending(&k);
            }
            self.invalidations += n;
        }
    }
}

// ---------------------------------------------------------------------------
// GPU Entry & Compaction Pipelines
// ---------------------------------------------------------------------------

pub const COMPACT_MAX_COUNT_SLOTS: u32 = 4096;

/// Reference (`slot` + generation `token`) to a compactor readback slot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TopoRbHandle {
    pub slot: u32,
    pub token: u64,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct SlotState {
    /// `0` means free.
    pub token: u64,
    /// Fence value stamped by `mark_submitted`.
    pub fence_value: u64,
    pub submitted: bool,
}

/// Pure (GPU-free) table of compactor readback slots. Each slot carries a
/// generation token (`0` = free), fence value and submitted state. A slot may
/// only be recycled once it was submitted and its fence completed; an
/// unsubmitted slot or one with an incomplete fence is never reused.
pub struct TopoRbSlotTable {
    slots: Vec<SlotState>,
    cursor: u32,
    next_token: u64,
}

impl TopoRbSlotTable {
    pub fn new(slot_count: u32) -> Self {
        Self {
            slots: vec![SlotState::default(); slot_count as usize],
            cursor: 0,
            next_token: 0,
        }
    }

    pub fn reset(&mut self) {
        for st in &mut self.slots {
            *st = SlotState::default();
        }
        self.cursor = 0;
        // `next_token` stays monotonic so old tokens never collide.
    }

    pub fn capacity(&self) -> u32 {
        self.slots.len() as u32
    }

    fn slot_valid(&self, slot: u32) -> bool {
        (slot as usize) < self.slots.len()
    }

    fn next_token(&mut self) -> u64 {
        self.next_token = self.next_token.wrapping_add(1);
        if self.next_token == 0 {
            self.next_token = self.next_token.wrapping_add(1);
        }
        self.next_token
    }

    pub fn reserve(&mut self, completed_fv: u64, out: &mut TopoRbHandle) -> bool {
        *out = TopoRbHandle::default();
        let n = self.slots.len() as u32;
        if n == 0 {
            return false;
        }
        // 1) first free slot starting from the cursor.
        for k in 0..n {
            let idx = (self.cursor.wrapping_add(k)) % n;
            if self.slots[idx as usize].token == 0 {
                let tok = self.next_token();
                let st = &mut self.slots[idx as usize];
                st.token = tok;
                st.fence_value = 0;
                st.submitted = false;
                self.cursor = (idx + 1) % n;
                *out = TopoRbHandle { slot: idx, token: tok };
                return true;
            }
        }
        // 2) no free slots: reclaim ONLY a submitted slot whose fence completed.
        for k in 0..n {
            let idx = (self.cursor.wrapping_add(k)) % n;
            let st = &self.slots[idx as usize];
            if st.token != 0 && st.submitted && completed_fv >= st.fence_value {
                let tok = self.next_token();
                let st = &mut self.slots[idx as usize];
                st.token = tok;
                st.fence_value = 0;
                st.submitted = false;
                self.cursor = (idx + 1) % n;
                *out = TopoRbHandle { slot: idx, token: tok };
                return true;
            }
        }
        false
    }

    pub fn mark_submitted(&mut self, slot: u32, token: u64, fence_value: u64) -> bool {
        if !self.slot_valid(slot) || token == 0 {
            return false;
        }
        let st = &mut self.slots[slot as usize];
        if st.token != token || st.submitted {
            return false;
        }
        st.fence_value = fence_value;
        st.submitted = true;
        true
    }

    pub fn discard_unsubmitted(&mut self, slot: u32, token: u64) -> bool {
        if !self.slot_valid(slot) || token == 0 {
            return false;
        }
        let st = &mut self.slots[slot as usize];
        if st.token != token || st.submitted {
            return false;
        }
        *st = SlotState::default();
        true
    }

    pub fn owns(&self, slot: u32, token: u64) -> bool {
        self.slot_valid(slot) && token != 0 && self.slots[slot as usize].token == token
    }

    pub fn is_submitted(&self, slot: u32, token: u64) -> bool {
        self.owns(slot, token) && self.slots[slot as usize].submitted
    }

    pub fn fence_value(&self, slot: u32, token: u64) -> u64 {
        if self.owns(slot, token) {
            self.slots[slot as usize].fence_value
        } else {
            0
        }
    }

    pub fn is_ready(&self, slot: u32, token: u64, completed_fv: u64) -> bool {
        self.owns(slot, token)
            && self.slots[slot as usize].submitted
            && completed_fv >= self.slots[slot as usize].fence_value
    }

    pub fn release(&mut self, slot: u32, token: u64, completed_fv: u64) -> bool {
        if !self.is_ready(slot, token, completed_fv) {
            return false;
        }
        self.slots[slot as usize] = SlotState::default();
        true
    }
}

impl Default for TopoRbSlotTable {
    fn default() -> Self {
        Self::new(COMPACT_MAX_COUNT_SLOTS)
    }
}

pub struct TopoGpuEntry {
    pub ib_res: ComPtr<ID3D12Resource>,
    pub ib_va: u64,
    pub ib_size_bytes: u32,
    pub ib_fmt: u32,
    pub args_offset: u64,
    pub dims_res: ComPtr<ID3D12Resource>,
    pub dims_va: u64,
    /// GPU VA of the 256-byte slot base holding `[ox,oy,oz,nx,ny,nz]` at +0
    /// (compact-mode `b0` root CBV, 256-byte aligned).
    pub off_va: u64,
    /// Known exact live index count (`Some(n)` for `no_degenerates`, or once the
    /// async readback of `COMPACT_IB_HLSL`'s count completes).
    pub resolved_index_count: Option<u32>,
    /// Readback slot (`slot` + generation `token`) while waiting for GPU count.
    pub pending_rb: Option<TopoRbHandle>,
}

// SAFETY: Always accessed behind `EmuDevice` Mutex.
unsafe impl Send for TopoGpuEntry {}
// SAFETY: Always accessed behind `EmuDevice` Mutex.
unsafe impl Sync for TopoGpuEntry {}

/// Pure async promotion core for a pending readback count. Never waits: if the
/// slot was not submitted or its fence has not completed, returns `(false,
/// false)` without consuming/releasing anything. If the token no longer belongs
/// to the slot (reset/recycled), clears `pending` and returns `(false, true)`.
/// Otherwise reads `count_rb[slot]`, assigns `resolved`, releases the slot,
/// clears `pending` and returns `(true, false)`.
pub fn try_promote_pending_rb_parts(
    resolved: &mut Option<u32>,
    pending: &mut Option<TopoRbHandle>,
    slots: &mut TopoRbSlotTable,
    count_rb: &[u32],
    completed_fv: u64,
) -> (bool, bool) {
    let Some(h) = *pending else {
        return (false, false);
    };
    if !slots.owns(h.slot, h.token) {
        // Slot released by reset/recycle: the entry must not consume a foreign
        // count; clear pending and keep using the uncompacted count.
        *pending = None;
        return (false, true);
    }
    if !slots.is_submitted(h.slot, h.token) {
        return (false, false);
    }
    let fv = slots.fence_value(h.slot, h.token);
    if completed_fv < fv {
        return (false, false);
    }
    let Some(&cnt) = count_rb.get(h.slot as usize) else {
        return (false, false);
    };
    *resolved = Some(cnt);
    let _ = slots.release(h.slot, h.token, completed_fv);
    *pending = None;
    (true, false)
}

/// Entry-based wrapper over [`try_promote_pending_rb_parts`].
pub fn try_promote_pending_rb(
    entry: &mut TopoGpuEntry,
    slots: &mut TopoRbSlotTable,
    count_rb: &[u32],
    completed_fv: u64,
) -> (bool, bool) {
    try_promote_pending_rb_parts(
        &mut entry.resolved_index_count,
        &mut entry.pending_rb,
        slots,
        count_rb,
        completed_fv,
    )
}

pub struct TopoCompactor {
    pub tried: bool,
    pub ok: bool,
    pub rs: Option<ComPtr<ID3D12RootSignature>>,
    pub pso_count: Option<ComPtr<ID3D12PipelineState>>,
    pub pso_scan: Option<ComPtr<ID3D12PipelineState>>,
    pub pso_scatter: Option<ComPtr<ID3D12PipelineState>>,
    pub count_rb: Option<ComPtr<ID3D12Resource>>,
    pub count_rb_ptr: *const u32,
    pub rb_slots: TopoRbSlotTable,
}

impl Default for TopoCompactor {
    fn default() -> Self {
        Self {
            tried: false,
            ok: false,
            rs: None,
            pso_count: None,
            pso_scan: None,
            pso_scatter: None,
            count_rb: None,
            count_rb_ptr: core::ptr::null(),
            rb_slots: TopoRbSlotTable::default(),
        }
    }
}

// SAFETY: Synchronized by `EmuDevice` Mutex.
unsafe impl Send for TopoCompactor {}
// SAFETY: Synchronized by `EmuDevice` Mutex.
unsafe impl Sync for TopoCompactor {}

/// Deterministic 3-pass GPU index buffer compactor (runs ONLY ONCE on Cache MISS).
///
/// Root signature:
/// - `b0`: `{ num_prims, num_blocks, args_offset, blocks_offset }` (4 DWORD root constants)
/// - `t0`: raw `R16_UINT` index buffer written by `FAST_R16_DIRECT` CS
/// - `u0`: persistent destination buffer (`[0..]` compacted `R16_UINT`, `[args_offset..]`
///   `DrawIndexedArguments`, `[blocks_offset..]` per-block live counts/offsets)
pub const COMPACT_IB_HLSL: &str = r#"
cbuffer Cfg : register(b0) {
    uint g_numPrims;
    uint g_numBlocks;
    uint g_argsOff;
    uint g_blocksOff;
};
ByteAddressBuffer g_src : register(t0);
RWByteAddressBuffer g_dst : register(u0);

uint LoadU16(uint idx) {
    uint byteOff = idx * 2u;
    uint w = g_src.Load(byteOff & ~3u);
    return ((byteOff & 2u) != 0u) ? (w >> 16) : (w & 0xFFFFu);
}

groupshared uint gs_data[256];

[numthreads(256, 1, 1)]
void cs_count(uint3 gid : SV_GroupID, uint3 tid : SV_GroupThreadID) {
    uint p = gid.x * 256u + tid.x;
    uint alive = 0u;
    if (p < g_numPrims) {
        uint i0 = LoadU16(p * 3u + 0u);
        uint i1 = LoadU16(p * 3u + 1u);
        uint i2 = LoadU16(p * 3u + 2u);
        if (i0 != i1 && i1 != i2 && i0 != i2) {
            alive = 1u;
        }
        // Clear destination uint words covering this triangle slot so
        // cs_scatter can pack R16_UINT deterministically via InterlockedOr.
        uint b0 = p * 6u;
        if ((p & 1u) == 0u) {
            g_dst.Store(b0, 0u);
            g_dst.Store(b0 + 4u, 0u);
        } else {
            g_dst.Store(b0 + 2u, 0u);
        }
    }
    gs_data[tid.x] = alive;
    GroupMemoryBarrierWithGroupSync();
    for (uint s = 128u; s > 0u; s >>= 1u) {
        if (tid.x < s) {
            gs_data[tid.x] += gs_data[tid.x + s];
        }
        GroupMemoryBarrierWithGroupSync();
    }
    if (tid.x == 0u && gid.x < g_numBlocks) {
        g_dst.Store(g_blocksOff + gid.x * 4u, gs_data[0]);
    }
}

[numthreads(256, 1, 1)]
void cs_scan(uint3 tid : SV_GroupThreadID) {
    uint carry = 0u;
    uint numChunks = (g_numBlocks + 255u) / 256u;
    for (uint ch = 0u; ch < numChunks; ++ch) {
        uint bi = ch * 256u + tid.x;
        uint val = (bi < g_numBlocks) ? g_dst.Load(g_blocksOff + bi * 4u) : 0u;
        gs_data[tid.x] = val;
        GroupMemoryBarrierWithGroupSync();
        for (uint step = 1u; step < 256u; step <<= 1u) {
            uint add = (tid.x >= step) ? gs_data[tid.x - step] : 0u;
            GroupMemoryBarrierWithGroupSync();
            gs_data[tid.x] += add;
            GroupMemoryBarrierWithGroupSync();
        }
        uint excl = carry + gs_data[tid.x] - val;
        if (bi < g_numBlocks) {
            g_dst.Store(g_blocksOff + bi * 4u, excl);
        }
        carry += gs_data[255];
        GroupMemoryBarrierWithGroupSync();
    }
    if (tid.x == 0u) {
        g_dst.Store4(g_argsOff, uint4(carry * 3u, 1u, 0u, 0u));
        g_dst.Store(g_argsOff + 16u, 0u);
    }
}

[numthreads(256, 1, 1)]
void cs_scatter(uint3 gid : SV_GroupID, uint3 tid : SV_GroupThreadID) {
    uint p = gid.x * 256u + tid.x;
    uint i0 = 0u, i1 = 0u, i2 = 0u;
    uint alive = 0u;
    if (p < g_numPrims) {
        i0 = LoadU16(p * 3u + 0u);
        i1 = LoadU16(p * 3u + 1u);
        i2 = LoadU16(p * 3u + 2u);
        if (i0 != i1 && i1 != i2 && i0 != i2) {
            alive = 1u;
        }
    }
    gs_data[tid.x] = alive;
    GroupMemoryBarrierWithGroupSync();
    for (uint step = 1u; step < 256u; step <<= 1u) {
        uint add = (tid.x >= step) ? gs_data[tid.x - step] : 0u;
        GroupMemoryBarrierWithGroupSync();
        gs_data[tid.x] += add;
        GroupMemoryBarrierWithGroupSync();
    }
    if (alive != 0u) {
        uint blockBase = g_dst.Load(g_blocksOff + gid.x * 4u);
        uint outTri = blockBase + gs_data[tid.x] - 1u;
        uint byteOff = outTri * 6u;
        uint tmp;
        if ((outTri & 1u) == 0u) {
            g_dst.InterlockedOr(byteOff, i0 | (i1 << 16), tmp);
            g_dst.InterlockedOr(byteOff + 4u, i2, tmp);
        } else {
            g_dst.InterlockedOr(byteOff - 2u, i0 << 16, tmp);
            g_dst.InterlockedOr(byteOff + 2u, i1 | (i2 << 16), tmp);
        }
    }
}
"#;

#[cfg(test)]
mod tests {
    use super::*;

    /// Serializes tests that mutate the process-global invalidation bus/generations.
    static GLOBAL_STATE_LOCK: Mutex<()> = Mutex::new(());

    fn lock_global_state() -> std::sync::MutexGuard<'static, ()> {
        GLOBAL_STATE_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn mk_key(pso: u64, nx: u32, ny: u32, deps: u64) -> TopologyCacheKey {
        TopologyCacheKey {
            pso_key: pso,
            ox: 0,
            oy: 0,
            oz: 0,
            nx,
            ny,
            nz: 1,
            deps_hash: deps,
        }
    }

    #[test]
    fn env_parsing_defaults_to_auto() {
        assert!(topo_cache_enabled_from_env(None));
        assert!(topo_cache_enabled_from_env(Some("auto")));
        assert!(!topo_cache_enabled_from_env(Some("off")));
        assert!(!topo_cache_enabled_from_env(Some("0")));
        assert!(!topo_cache_enabled_from_env(Some("false")));
    }

    #[test]
    fn cache_hit_and_miss_on_dims_or_srv() {
        let mut store: TopoCacheStore<u32> = TopoCacheStore::new(4096);
        let inv = current_inv_snapshot();
        let k1 = mk_key(10, 9, 9, 100);
        assert!(store.get_mut(&k1).is_none());
        assert_eq!(store.misses, 1);

        store.insert(k1, 42, vec![0x1000], false, 1024, inv);
        assert_eq!(*store.get_mut(&k1).unwrap(), 42);
        assert_eq!(store.hits, 1);

        // Changed dimensions -> miss
        let k_dims = mk_key(10, 27, 30, 100);
        assert!(store.get_mut(&k_dims).is_none());
        // Changed SRV deps_hash -> miss
        let k_srv = mk_key(10, 9, 9, 200);
        assert!(store.get_mut(&k_srv).is_none());
        assert_eq!(store.misses, 3);
    }

    #[test]
    fn invalidation_on_va_range_pso_and_descriptor_gen() {
        let _guard = lock_global_state();
        let mut store: TopoCacheStore<u32> = TopoCacheStore::new(8192);
        let inv = current_inv_snapshot();
        let k_a = mk_key(1, 9, 9, 10);
        let k_b = mk_key(2, 9, 9, 20);
        let k_tbl = mk_key(3, 9, 9, 30);

        store.insert(k_a, 1, vec![0x2000], false, 1024, inv);
        store.insert(k_b, 2, vec![0x5000], false, 1024, inv);
        store.insert(k_tbl, 3, vec![], true, 1024, inv);

        // CopyBufferRegion overlapping 0x2000 invalidates only k_a
        store.invalidate_va_range(0x1800, 0x1000);
        assert!(store.get_mut(&k_a).is_none());
        assert_eq!(*store.get_mut(&k_b).unwrap(), 2);

        // PSO release invalidates k_b
        store.invalidate_pso(2);
        assert!(store.get_mut(&k_b).is_none());

        // Descriptor mutation invalidates table-backed k_tbl on next lookup
        notify_descriptor_mutated();
        assert!(store.get_mut(&k_tbl).is_none());
    }

    #[test]
    fn lru_eviction_respects_vram_budget() {
        let mut store: TopoCacheStore<u32> = TopoCacheStore::new(2048);
        // Observe a completed fence of 0 so never-used entries are safe to drop
        // when evicted under budget pressure.
        store.drain_released(0);
        let inv = current_inv_snapshot();
        let k1 = mk_key(1, 1, 1, 1);
        let k2 = mk_key(1, 2, 1, 1);
        let k3 = mk_key(1, 3, 1, 1);

        store.insert(k1, 11, vec![], false, 1024, inv);
        store.insert(k2, 22, vec![], false, 1024, inv);
        // Touch k1 so k2 becomes least-recently-used
        assert_eq!(*store.get_mut(&k1).unwrap(), 11);

        // Insert k3 (1024 B) -> evicts k2, preserves k1
        store.insert(k3, 33, vec![], false, 1024, inv);
        assert_eq!(store.evictions, 1);
        assert_eq!(store.total_bytes(), 2048);
        assert!(store.get_mut(&k2).is_none());
        assert_eq!(*store.get_mut(&k1).unwrap(), 11);
        assert_eq!(*store.get_mut(&k3).unwrap(), 33);
    }

    #[test]
    fn upload_heap_cbv_is_rejected_from_topo_cache_key() {
        let deps = TopoDeps {
            eligible: true,
            cbv_root_params: vec![0],
            max_verts: 64,
            max_prims: 98,
            ..Default::default()
        };
        let mut bs = BindState::default();
        bs.args.push(RootArg::Cbv(0x9000));
        assert!(build_topo_deps_key(&deps, &bs, |va| va == 0x9000).is_none());
        assert!(build_topo_deps_key(&deps, &bs, |_| false).is_some());
    }

    #[test]
    fn insert_oversize_preserves() {
        let mut store: TopoCacheStore<u32> = TopoCacheStore::new(2048);
        let inv = current_inv_snapshot();
        let k1 = mk_key(21, 1, 1, 1);
        let k2 = mk_key(21, 2, 1, 1);
        let k_big = mk_key(21, 3, 1, 1);
        store.insert(k1, 11, vec![], false, 1024, inv);
        store.insert(k2, 22, vec![], false, 1024, inv);
        assert_eq!(store.len(), 2);
        assert_eq!(store.total_bytes(), 2048);
        assert_eq!(store.evictions, 0);

        store.insert(k_big, 33, vec![], false, 4096, inv);
        assert_eq!(store.len(), 2);
        assert_eq!(store.total_bytes(), 2048);
        assert_eq!(store.evictions, 0);
        assert_eq!(*store.get_mut(&k1).unwrap(), 11);
        assert!(store.get_mut(&k_big).is_none());

        store.insert(k1, 99, vec![], false, 4096, inv);
        assert_eq!(*store.get_mut(&k1).unwrap(), 11);
        assert_eq!(store.len(), 2);
        assert_eq!(store.total_bytes(), 2048);
    }

    #[test]
    fn tracked_buffer_unregister() {
        let _guard = lock_global_state();
        let ptr = 0x5A5A_1000usize;
        let va = 0x7A00_0010_0000u64;
        let sz = 0x2000u64;
        register_tracked_buffer(ptr, va, sz, true);
        assert!(is_upload_heap_va(va));
        assert!(is_upload_heap_va(va + 0x1000));
        assert!(!is_upload_heap_va(va + sz));

        let mut store: TopoCacheStore<u32> = TopoCacheStore::new(4096);
        let k = mk_key(31, 7, 7, 310);
        store.insert(k, 7, vec![va], false, 1024, current_inv_snapshot());
        assert!(store.get_mut(&k).is_some());

        unregister_tracked_buffer(ptr);
        assert!(!is_upload_heap_va(va));
        store.sync_global_invalidations();
        assert!(store.get_mut(&k).is_none());
    }

    #[test]
    fn pending_rb_unsubmitted_does_not_promote() {
        let mut tbl = TopoRbSlotTable::new(4);
        let mut h = TopoRbHandle::default();
        assert!(tbl.reserve(0, &mut h) && tbl.owns(h.slot, h.token));

        let mut resolved = None;
        let mut pending = Some(h);
        let counts = [77u32, 0, 0, 0];
        let (promoted, stale) =
            try_promote_pending_rb_parts(&mut resolved, &mut pending, &mut tbl, &counts, 1000);
        assert!(!promoted);
        assert!(!stale);
        assert!(resolved.is_none());
        assert_eq!(pending, Some(h));
        assert!(tbl.owns(h.slot, h.token));
        assert!(!tbl.is_submitted(h.slot, h.token));
    }

    #[test]
    fn pending_rb_incomplete_fence_not_recycled() {
        let mut tbl = TopoRbSlotTable::new(4);
        let mut h1 = TopoRbHandle::default();
        assert!(tbl.reserve(0, &mut h1));
        assert!(tbl.mark_submitted(h1.slot, h1.token, 10));

        let mut resolved = None;
        let mut pending = Some(h1);
        let counts = [77u32, 0, 0, 0];
        let (promoted, stale) =
            try_promote_pending_rb_parts(&mut resolved, &mut pending, &mut tbl, &counts, 9);
        assert!(!promoted);
        assert!(!stale);
        assert!(resolved.is_none());
        assert_eq!(pending, Some(h1));
        assert!(tbl.owns(h1.slot, h1.token));
        assert!(tbl.is_submitted(h1.slot, h1.token));
        assert_eq!(tbl.fence_value(h1.slot, h1.token), 10);

        // Multiple frames in flight with completed < F.
        let mut h2 = TopoRbHandle::default();
        assert!(tbl.reserve(9, &mut h2));
        assert!(h2 != h1);
        assert!(tbl.mark_submitted(h2.slot, h2.token, 12));
        assert!(tbl.owns(h1.slot, h1.token));
        assert_eq!(tbl.fence_value(h1.slot, h1.token), 10);
        let (promoted, _) =
            try_promote_pending_rb_parts(&mut resolved, &mut pending, &mut tbl, &counts, 9);
        assert!(!promoted);

        // All slots busy with incomplete fences: never stolen.
        let mut h3 = TopoRbHandle::default();
        let mut h4 = TopoRbHandle::default();
        let mut h5 = TopoRbHandle::default();
        assert!(tbl.reserve(9, &mut h3));
        assert!(tbl.mark_submitted(h3.slot, h3.token, 15));
        assert!(tbl.reserve(9, &mut h4));
        assert!(tbl.mark_submitted(h4.slot, h4.token, 20));
        assert!(!tbl.reserve(9, &mut h5));
        assert!(tbl.owns(h1.slot, h1.token));
        assert!(tbl.owns(h2.slot, h2.token));
        assert!(tbl.owns(h3.slot, h3.token));
        assert!(tbl.owns(h4.slot, h4.token));
    }

    #[test]
    fn pending_rb_ready_promotes_releases_and_rotates_token() {
        let mut tbl = TopoRbSlotTable::new(2);
        let mut h = TopoRbHandle::default();
        assert!(tbl.reserve(0, &mut h));
        assert!(tbl.mark_submitted(h.slot, h.token, 10));

        let mut resolved = None;
        let mut pending = Some(h);
        let mut counts = [0u32, 0];
        counts[h.slot as usize] = 33;
        let (promoted, stale) =
            try_promote_pending_rb_parts(&mut resolved, &mut pending, &mut tbl, &counts, 10);
        assert!(promoted);
        assert!(!stale);
        assert_eq!(resolved, Some(33));
        assert!(pending.is_none());
        assert!(!tbl.owns(h.slot, h.token));
        assert!(!tbl.is_submitted(h.slot, h.token));

        let mut h2 = TopoRbHandle::default();
        assert!(tbl.reserve(10, &mut h2));
        assert!(tbl.owns(h2.slot, h2.token));
        assert_ne!(h2.token, h.token);
    }

    #[test]
    fn pending_rb_discard_yields_stale_and_clears_pending() {
        let mut tbl = TopoRbSlotTable::new(2);
        let mut h = TopoRbHandle::default();
        assert!(tbl.reserve(0, &mut h));
        assert!(tbl.discard_unsubmitted(h.slot, h.token));
        assert!(!tbl.owns(h.slot, h.token));

        let mut resolved = None;
        let mut pending = Some(h);
        let counts = [99u32, 0];
        let (promoted, stale) =
            try_promote_pending_rb_parts(&mut resolved, &mut pending, &mut tbl, &counts, 1000);
        assert!(!promoted);
        assert!(stale);
        assert!(pending.is_none());
        assert!(resolved.is_none());

        // With a previous resolved count, stale must preserve it.
        let mut resolved2 = Some(5u32);
        let mut h2 = TopoRbHandle::default();
        assert!(tbl.reserve(0, &mut h2));
        let mut pending2 = Some(h2);
        assert!(tbl.discard_unsubmitted(h2.slot, h2.token));
        let (promoted, stale) =
            try_promote_pending_rb_parts(&mut resolved2, &mut pending2, &mut tbl, &counts, 1000);
        assert!(!promoted);
        assert!(stale);
        assert_eq!(resolved2, Some(5));
        assert!(pending2.is_none());
    }

    #[test]
    fn pending_rb_mark_submitted_validates_token_and_duplicate() {
        let mut tbl = TopoRbSlotTable::new(1);
        let mut h = TopoRbHandle::default();
        assert!(tbl.reserve(0, &mut h));
        assert!(!tbl.mark_submitted(h.slot, h.token.wrapping_add(77), 10));
        assert!(!tbl.is_submitted(h.slot, h.token));
        assert!(tbl.mark_submitted(h.slot, h.token, 10));
        assert!(!tbl.mark_submitted(h.slot, h.token, 11));
        assert_eq!(tbl.fence_value(h.slot, h.token), 10);
        assert!(!tbl.discard_unsubmitted(h.slot, h.token));
        assert!(tbl.owns(h.slot, h.token));
    }

    #[test]
    fn enhanced_barrier_tracked_buffer_range_invalidates_targeted_entries() {
        let _guard = lock_global_state();

        let ptr = 0x5E11_0100usize;
        let base_va = 0x7E11_0000_2000u64;
        let size = 0x4000u64;
        register_tracked_buffer(ptr, base_va, size, false);

        let mut store: TopoCacheStore<u32> = TopoCacheStore::new(16384);
        let inv = current_inv_snapshot();
        let k_hit = mk_key(101, 9, 9, 1001);
        let k_other = mk_key(102, 9, 9, 1002);
        let k_table = mk_key(103, 9, 9, 1003);

        // Root SRV inside the tracked resource range (offset VA, not the base).
        store.insert(k_hit, 1, vec![base_va + 0x100], false, 1024, inv);
        store.insert(
            k_other,
            2,
            vec![base_va + size + 0x1000],
            false,
            1024,
            inv,
        );
        store.insert(k_table, 3, vec![], true, 1024, inv);
        assert_eq!(*store.get_mut(&k_hit).unwrap(), 1);
        assert_eq!(*store.get_mut(&k_other).unwrap(), 2);
        assert_eq!(*store.get_mut(&k_table).unwrap(), 3);

        let before = current_inv_snapshot();
        let seq_before = GLOBAL_PENDING_SEQ.load(Ordering::Acquire);
        // Equivalent to `ID3D12GraphicsCommandList7::Barrier` BUFFER barrier on a
        // tracked resource: `notify_resource_mutated(p_resource as usize)`.
        notify_resource_mutated(ptr);
        let after = current_inv_snapshot();
        assert_eq!(
            after.all_gen, before.all_gen,
            "targeted buffer barrier must not bump all_gen"
        );
        assert!(after.table_buf_gen > before.table_buf_gen);
        assert!(GLOBAL_PENDING_SEQ.load(Ordering::Acquire) > seq_before);

        // Table-backed entries reject stale generations on lookup, even before sync.
        assert!(store.get_mut(&k_table).is_none());

        // Direct SRV entry inside the tracked range is dropped by sync via
        // `invalidate_va_range`; an unrelated VA remains cached.
        store.sync_global_invalidations();
        assert!(store.get_mut(&k_hit).is_none());
        assert_eq!(*store.get_mut(&k_other).unwrap(), 2);

        // Direct `invalidate_va_range` also covers offset VAs in `[va, va + size)`.
        let k_offset = mk_key(104, 9, 9, 1004);
        store.insert(
            k_offset,
            4,
            vec![base_va + size - 4],
            false,
            1024,
            current_inv_snapshot(),
        );
        store.invalidate_va_range(base_va, size);
        assert!(store.get_mut(&k_offset).is_none());

        unregister_tracked_buffer(ptr);
        store.sync_global_invalidations();
    }

    #[test]
    fn enhanced_barrier_global_mutation_bumps_generations_and_invalidates_all() {
        let _guard = lock_global_state();

        let mut store: TopoCacheStore<u32> = TopoCacheStore::new(16384);
        let inv = current_inv_snapshot();
        let k_direct = mk_key(201, 9, 9, 2001);
        let k_table = mk_key(202, 9, 9, 2002);
        store.insert(k_direct, 11, vec![0x7E22_0000_2000], false, 1024, inv);
        store.insert(k_table, 22, vec![], true, 1024, inv);
        assert_eq!(store.len(), 2);

        let before = current_inv_snapshot();
        let seq_before = GLOBAL_PENDING_SEQ.load(Ordering::Acquire);
        // Equivalent to `Barrier` global barrier with UAV/write access:
        // `notify_resource_mutated(0)`.
        notify_resource_mutated(0);
        let after = current_inv_snapshot();
        assert!(after.all_gen > before.all_gen);
        assert!(after.table_buf_gen > before.table_buf_gen);
        assert!(GLOBAL_PENDING_SEQ.load(Ordering::Acquire) > seq_before);

        store.sync_global_invalidations();
        assert_eq!(store.len(), 0);
        assert!(store.get_mut(&k_direct).is_none());
        assert!(store.get_mut(&k_table).is_none());

        // Entries inserted after the barrier with the fresh snapshot stay valid.
        let k_new = mk_key(203, 9, 9, 2003);
        store.insert(
            k_new,
            33,
            vec![0x7E22_0000_2000],
            true,
            1024,
            current_inv_snapshot(),
        );
        assert_eq!(*store.get_mut(&k_new).unwrap(), 33);
    }

    #[test]
    fn topology_miss_plan_guards_limits_and_forensic_130_case() {
        // Forensic hang case from v0.10.5: x=130, max_prims=128, R16, compact.
        let p = plan_topo_miss(130, 1, 1, 128, 64, 1024, true, true).expect("130 chunk must plan");
        assert_eq!(p.groups, 130);
        assert_eq!(p.max_prims_total, 130 * 128);
        assert_eq!(p.max_indices, 130 * 128 * 3);
        assert_eq!(p.num_blocks, 65);
        assert_eq!(p.idx_bytes_aligned, (130 * 128 * 3 * 2 + 255) & !255);
        assert_eq!(p.args_off, p.idx_bytes_aligned);
        assert_eq!(p.blocks_off, p.idx_bytes_aligned + 256);
        assert_eq!(p.alloc_bytes, 100608, "matches forensic bytes=100608");
        let p52 = plan_topo_miss(52, 1, 1, 128, 64, 1024, true, true).expect("52 chunk");
        assert_eq!(p52.alloc_bytes, 40448, "matches forensic bytes=40448");

        // Dimension limit > 65535 for Dispatch.
        assert!(plan_topo_miss(0, 1, 1, 128, 64, 1024, true, true).is_none());
        assert!(plan_topo_miss(65536, 1, 1, 128, 64, 1024, true, true).is_none());
        assert!(plan_topo_miss(1, 70000, 1, 128, 64, 1024, true, true).is_none());
        // Groups > max_groups contract.
        assert!(plan_topo_miss(130, 1, 1, 128, 64, 129, true, true).is_none());
        // R16 vertex range overflow: groups * max_verts > 65536.
        assert!(plan_topo_miss(130, 1, 1, 128, 505, 1024, true, true).is_none());
        assert!(plan_topo_miss(130, 1, 1, 128, 504, 1024, true, true).is_some());
        assert!(plan_topo_miss(130, 1, 1, 128, 0, 1024, true, true).is_none());
        // Non-R16 does not enforce the R16 vertex limit.
        assert!(plan_topo_miss(130, 1, 1, 128, 0, 1024, false, true).is_some());
        // num_blocks > 65535 -> reject (would overflow Dispatch dimension).
        let max_prims_huge = 20_000_000u32;
        assert!(
            u64::from(max_prims_huge).div_ceil(256) > 65535,
            "test input must exceed the D3D12 dispatch limit"
        );
        assert!(
            plan_topo_miss(1, 1, 1, max_prims_huge, 64, 1024, false, true).is_none(),
            "num_blocks exceeds 65535"
        );
        // The compact 48 MiB scratch cap admits at most 32768 compaction
        // blocks (each block = 256 prims * 3 indices * 2 bytes = 1536 B);
        // 65535 blocks exceed K_SCRATCH_CAP and are rejected fail-safe.
        assert!(plan_topo_miss(1, 1, 1, 65535u32 * 256, 64, 1024, false, true).is_none());
        let max_prims_edge = 32768u32 * 256;
        let pe = plan_topo_miss(1, 1, 1, max_prims_edge, 64, 1024, false, true)
            .expect("32768 blocks fit the 48 MiB scratch cap");
        assert_eq!(pe.num_blocks, 32768);
        assert_eq!(pe.idx_bytes_aligned, u64::from(K_SCRATCH_CAP));
        // max_indices overflow beyond u32.
        assert!(plan_topo_miss(1290, 1, 1, 1_000_000, 64, 65535, false, true).is_none());
        // Non-compact allocation does not include blocks region.
        let pn = plan_topo_miss(130, 1, 1, 128, 64, 1024, true, false).unwrap();
        assert_eq!(pn.alloc_bytes, pn.idx_bytes_aligned.max(256));
    }

    #[test]
    fn resolved_index_count_is_clamped_to_max_indices() {
        assert_eq!(sanitize_resolved_index_count(Some(120), 200), (120, false));
        assert_eq!(sanitize_resolved_index_count(Some(200), 200), (200, false));
        assert_eq!(sanitize_resolved_index_count(Some(201), 200), (200, true));
        assert_eq!(sanitize_resolved_index_count(Some(u32::MAX), 200), (200, true));
        assert_eq!(sanitize_resolved_index_count(Some(0), 200), (200, true));
        assert_eq!(sanitize_resolved_index_count(None, 200), (200, false));
    }

    struct DropCounted {
        drops: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    impl Drop for DropCounted {
        fn drop(&mut self) {
            self.drops.fetch_add(1, Ordering::SeqCst);
        }
    }

    impl core::fmt::Debug for DropCounted {
        fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            f.write_str("DropCounted")
        }
    }

    fn drop_counter() -> (
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
        impl Fn() -> DropCounted,
    ) {
        let drops = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let d2 = std::sync::Arc::clone(&drops);
        (drops, move || DropCounted {
            drops: std::sync::Arc::clone(&d2),
        })
    }

    #[test]
    fn deferred_pending_release_holds_entries_until_fence_completes() {
        let (drops, mk) = drop_counter();
        let mut store: TopoCacheStore<DropCounted> = TopoCacheStore::new(4096);
        let inv = current_inv_snapshot();
        let k1 = mk_key(301, 1, 1, 1);
        let k2 = mk_key(301, 2, 1, 1);
        let k3 = mk_key(301, 3, 1, 1);
        let k4 = mk_key(301, 4, 1, 1);
        // Mark entries used and seal at fence 11 -> last_used_fence = 11.
        let id1 = store.insert(k1, mk(), vec![0x1000], false, 1024, inv);
        store.mark_used(id1);
        store.seal_submission(&[(id1, 1)], 11);
        let id2 = store.insert(k2, mk(), vec![0x2000], false, 1024, inv);
        store.mark_used(id2);
        store.seal_submission(&[(id2, 1)], 11);
        assert_eq!(store.pending_release_len(), 0);
        assert_eq!(store.len(), 2);

        // Invalidations retire rather than drop: k1 retired into pending.
        store.invalidate_va_range(0x1000, 0x100);
        assert_eq!(store.len(), 1);
        assert_eq!(store.pending_release_len(), 1);
        assert_eq!(store.pending_release_min_fence(), Some(11));
        assert_eq!(drops.load(Ordering::SeqCst), 0, "invalidate must not Drop");

        // k2 retired via PSO invalidation; still no Drop.
        store.invalidate_pso(301);
        assert_eq!(store.len(), 0);
        assert_eq!(store.pending_release_len(), 2);
        assert_eq!(drops.load(Ordering::SeqCst), 0, "invalidate_pso must not Drop");

        // k3 inserted + retired through global invalidation.
        let id3 = store.insert(k3, mk(), vec![], false, 1024, inv);
        store.mark_used(id3);
        store.seal_submission(&[(id3, 1)], 11);
        store.invalidate_all();
        assert_eq!(store.pending_release_len(), 3);
        assert_eq!(drops.load(Ordering::SeqCst), 0, "invalidate_all must not Drop");

        // Incomplete fence never releases.
        assert_eq!(store.drain_released(10), 0);
        assert_eq!(store.pending_release_len(), 3);
        assert_eq!(drops.load(Ordering::SeqCst), 0);

        // Completed fence releases all entries stamped <= 11, and pending bytes
        // drop back to zero.
        assert_eq!(store.drain_released(11), 3);
        assert_eq!(store.pending_release_len(), 0);
        assert_eq!(drops.load(Ordering::SeqCst), 3);
        assert_eq!(store.pending_bytes(), 0);
        assert_eq!(store.total_bytes(), 0);

        // Default (never sealed): retire fence is last_used_fence = 0, which is
        // only released by an explicit drain_released(0) (or higher).
        let mut hold: TopoCacheStore<DropCounted> = TopoCacheStore::new(1024);
        hold.insert(k4, mk(), vec![], false, 512, inv);
        hold.invalidate_all();
        assert_eq!(hold.pending_release_len(), 1);
        assert_eq!(hold.pending_release_min_fence(), Some(0));
        assert_eq!(drops.load(Ordering::SeqCst), 3, "invalidate_all defers Drop");
        assert_eq!(hold.drain_released(0), 1);
        assert_eq!(drops.load(Ordering::SeqCst), 4);
        assert_eq!(hold.pending_release_len(), 0);
        hold.clear_pending_release();
        assert_eq!(hold.pending_release_len(), 0);
    }

    #[test]
    fn lru_eviction_defers_drop_until_completed_fence() {
        let (drops, mk) = drop_counter();
        let mut store: TopoCacheStore<DropCounted> = TopoCacheStore::new(2048);
        let inv = current_inv_snapshot();
        let k1 = mk_key(401, 1, 1, 1);
        let k2 = mk_key(401, 2, 1, 1);
        let k3 = mk_key(401, 3, 1, 1);
        let id1 = store.insert(k1, mk(), vec![], false, 1024, inv);
        store.mark_used(id1);
        store.seal_submission(&[(id1, 1)], 21);
        let id2 = store.insert(k2, mk(), vec![], false, 1024, inv);
        store.mark_used(id2);
        store.seal_submission(&[(id2, 1)], 21);
        // Touch k1 so k2 is LRU.
        assert!(store.get_mut(&k1).is_some());

        // Pending budget blocks a third entry while nothing is completed.
        // The rejected value is returned (`Err(value)`) and dropped by the
        // caller; no cached active/pending entry is dropped.
        let rejected = store.insert_checked(k3, mk(), vec![], false, 1024, inv);
        assert!(rejected.is_err());
        assert_eq!(store.len(), 2);
        assert_eq!(store.pending_bytes(), 0);
        drop(rejected);
        assert_eq!(drops.load(Ordering::SeqCst), 1);

        // After drain(21) both entries are evictable; k2 (LRU) is dropped when
        // inserting k3 and k1 is preserved.
        assert_eq!(store.drain_released(21), 0, "active entries stay active");
        assert!(store
            .insert_checked(k3, mk(), vec![], false, 1024, inv)
            .is_ok());
        assert_eq!(store.evictions, 1);
        assert_eq!(drops.load(Ordering::SeqCst), 2, "LRU safe entry dropped");
        assert_eq!(store.len(), 2);
        assert!(store.get_mut(&k1).is_some());
        assert!(store.get_mut(&k3).is_some());
        assert_eq!(store.evictions, 1);
        assert_eq!(store.total_bytes(), 2048);
    }

    #[test]
    fn retired_entry_with_pending_uses_is_held_until_seal_and_drain() {
        let (drops, mk) = drop_counter();
        let mut store: TopoCacheStore<DropCounted> = TopoCacheStore::new(4096);
        let inv = current_inv_snapshot();
        let k = mk_key(501, 9, 9, 7);
        let id = store.insert(k, mk(), vec![0x3000], false, 1024, inv);
        // Command list recorded a use but has not been submitted yet.
        store.mark_used(id);
        store.invalidate_pso(501);
        assert_eq!(store.len(), 0);
        assert_eq!(store.pending_release_len(), 1);
        assert_eq!(store.pending_release_min_fence(), Some(u64::MAX));

        // Never released while pending_uses > 0, regardless of completed fence.
        assert_eq!(store.drain_released(u64::MAX - 1), 0);
        assert_eq!(drops.load(Ordering::SeqCst), 0);

        // Submission sealing converts u64::MAX to the submission fence.
        store.seal_submission(&[(id, 1)], 33);
        assert_eq!(store.pending_release_min_fence(), Some(33));
        assert_eq!(store.drain_released(32), 0);
        assert_eq!(drops.load(Ordering::SeqCst), 0);
        assert_eq!(store.drain_released(33), 1);
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        assert_eq!(store.pending_bytes(), 0);

        // Cancel path (CL reset/destroy without submit) unlocks to fence 0.
        let k2 = mk_key(502, 9, 9, 8);
        let id2 = store.insert(k2, mk(), vec![], false, 1024, inv);
        store.mark_used(id2);
        assert!(store.force_retire_id(id2, "cl_unsubmitted"));
        assert_eq!(store.pending_release_min_fence(), Some(u64::MAX));
        store.cancel_pending_use(id2, 1);
        assert_eq!(store.pending_release_min_fence(), Some(0));
        assert_eq!(store.drain_released(0), 1);
        assert_eq!(drops.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn budget_counts_pending_retired_bytes_and_hold_retired() {
        let (drops, mk) = drop_counter();
        let mut store: TopoCacheStore<DropCounted> = TopoCacheStore::new(2048);
        let inv = current_inv_snapshot();
        let k1 = mk_key(601, 1, 1, 1);
        let k2 = mk_key(601, 2, 1, 1);
        let k3 = mk_key(601, 3, 1, 1);
        let id1 = store.insert(k1, mk(), vec![], false, 1024, inv);
        store.mark_used(id1);
        store.seal_submission(&[(id1, 1)], 7);
        store.insert(k2, mk(), vec![], false, 1024, inv);
        store.invalidate_all();
        assert_eq!(store.active_bytes(), 0);
        assert_eq!(store.pending_bytes(), 2048);
        assert_eq!(store.total_bytes(), 2048);

        // Pending bytes occupy the whole budget -> conservative no-op.
        // (The rejected value itself is returned and dropped by the caller.)
        let rejected = store.insert_checked(k3, mk(), vec![], false, 1024, inv);
        assert!(rejected.is_err());
        assert_eq!(store.len(), 0);
        drop(rejected);
        assert_eq!(drops.load(Ordering::SeqCst), 1);

        // After drain, budget is freed and the entry can be cached.
        assert_eq!(store.drain_released(7), 2);
        assert_eq!(store.pending_bytes(), 0);
        assert_eq!(store.total_bytes(), 0);
        assert_eq!(drops.load(Ordering::SeqCst), 3);
        assert!(store
            .insert_checked(k3, mk(), vec![], false, 1024, inv)
            .is_ok());
        assert_eq!(store.total_bytes(), 1024);

        // `hold_retired` keeps an uninserted in-flight value alive (pending uses
        // = 1, fence u64::MAX) until sealed + drained.
        let kh = mk_key(601, 4, 1, 1);
        let hid = store.hold_retired(kh, mk(), 1024);
        assert_ne!(hid, 0);
        assert_eq!(store.pending_release_len(), 1);
        assert_eq!(store.pending_release_min_fence(), Some(u64::MAX));
        assert_eq!(store.drain_released(u64::MAX - 1), 0);
        store.seal_submission(&[(hid, 1)], 9);
        assert_eq!(store.pending_release_min_fence(), Some(9));
        assert_eq!(store.drain_released(9), 1);
        assert_eq!(drops.load(Ordering::SeqCst), 4);
    }

    /// Strict VRAM ceiling: the batch admission gate rejects uncached/chunked
    /// inserts when pending + active cannot free enough evictable bytes, and
    /// never counts pending retired values or touched active keys as reclaimable.
    #[test]
    fn vram_budget_admission_gate_is_strict() {
        let (_drops, mk) = drop_counter();
        let mut store: TopoCacheStore<DropCounted> = TopoCacheStore::new(2048);
        let inv = current_inv_snapshot();
        let k1 = mk_key(801, 1, 1, 1);
        let k2 = mk_key(801, 2, 1, 1);
        let id1 = store.insert(k1, mk(), vec![0x1000], false, 1024, inv);
        store.mark_used(id1);
        store.seal_submission(&[(id1, 1)], 21);
        let id2 = store.insert(k2, mk(), vec![0x2000], false, 1024, inv);
        store.mark_used(id2);
        store.seal_submission(&[(id2, 1)], 21);
        assert!(store.contains_active(&k1));
        assert!(store.active_is_table_independent(&k1));
        assert!(!store.can_admit_batch(&[], 1024), "no completed fence yet");
        // drain_released(21) makes both active entries safe evictable LRU candidates.
        assert_eq!(store.drain_released(21), 0);
        assert!(store.can_admit_batch(&[k1], 1024), "k2 is evictable");
        assert!(
            !store.can_admit_batch(&[k1, k2], 1024),
            "touched keys are never reclaimable"
        );
        assert!(!store.can_admit_batch(&[], 2049), "entry larger than cap");
        // Retire k2 to pending (still accounted); only k1 remains evictable and
        // pending bytes alone cannot be reclaimed.
        store.invalidate_va_range(0x2000, 1);
        assert_eq!(store.pending_bytes(), 1024);
        assert!(store.can_admit_batch(&[], 1024));
        assert!(!store.can_admit_batch(&[k1], 1024));
        assert!(!store.can_admit_batch(&[], 1025), "pending + new > cap");
        // An admitted insert succeeds while keeping total <= max_bytes.
        let id3 = store
            .insert_checked(mk_key(801, 3, 1, 1), mk(), vec![], false, 1024, inv)
            .unwrap();
        assert_ne!(id3, 0);
        assert!(store.total_bytes() <= 2048);
    }

    /// B1 regression: two CLs, same key K; E1 retired (pending) while E2 is
    /// active/held. Resetting CL1 (cancel by id) must not retire/release E2 and
    /// E2 is only released after sealing its own id and completing its fence.
    #[test]
    fn same_key_two_instances_cancel_isolated_by_entry_id() {
        let (drops, mk) = drop_counter();
        let mut store: TopoCacheStore<DropCounted> = TopoCacheStore::new(4096);
        let inv = current_inv_snapshot();
        let k = mk_key(701, 9, 9, 123);

        // CL1: misses K -> E1 active, one recorded use.
        let e1 = store.insert_checked(k, mk(), vec![], false, 1024, inv).unwrap();
        store.mark_used(e1);
        assert_ne!(e1, 0);

        // Resource/descriptor mutation retires E1 into pending (blocked on CL1).
        store.invalidate_all();
        assert_eq!(store.len(), 0);
        assert_eq!(store.pending_release_len(), 1);
        assert_eq!(store.pending_release_min_fence(), Some(u64::MAX));

        // CL2: miss same key K -> E2 active, independent id + one use.
        let e2 = store.insert_checked(k, mk(), vec![], false, 1024, inv).unwrap();
        assert_ne!(e2, e1);
        store.mark_used(e2);
        assert_eq!(store.len(), 1);
        assert_eq!(drops.load(Ordering::SeqCst), 0);

        // Reset/destroy of CL1 without submit: force_retire + cancel are keyed
        // by E1's id only; E2 (active, different id) must not be touched.
        assert!(!store.force_retire_id(e1, "cl1_unsubmitted"));
        store.cancel_pending_use(e1, 1);
        assert_eq!(store.len(), 1, "E2 must remain active");
        assert!(store.get_mut(&k).is_some(), "same-key E2 still cached");
        assert_eq!(store.pending_release_min_fence(), Some(0));
        // Drain releases only E1; E2 is still alive and referenced by CL2.
        assert_eq!(store.drain_released(0), 1);
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        assert_eq!(store.len(), 1);
        assert_eq!(store.pending_release_len(), 0);

        // E2 stays protected: retiring it while CL2 is unsubmitted keeps it at
        // u64::MAX despite completed fences.
        store.invalidate_all();
        assert_eq!(store.pending_release_len(), 1);
        assert_eq!(store.pending_release_min_fence(), Some(u64::MAX));
        assert_eq!(store.drain_released(u64::MAX - 1), 0);
        assert_eq!(drops.load(Ordering::SeqCst), 1);

        // Seal E2 with its own id; release only once its fence completes.
        store.seal_submission(&[(e2, 1)], 77);
        assert_eq!(store.pending_release_min_fence(), Some(77));
        assert_eq!(store.drain_released(76), 0);
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        assert_eq!(store.drain_released(77), 1);
        assert_eq!(drops.load(Ordering::SeqCst), 2);
        assert_eq!(store.pending_release_len(), 0);
    }

    /// B1 regression (seal-before-CL2-submit variant): submitting CL1 seals
    /// E1 only; E2 must keep pending_uses=1/last_used_fence=0 until CL2 seals
    /// its own id, and no completed fence may drop E2 in between.
    #[test]
    fn same_key_two_instances_seal_isolated_by_entry_id() {
        let (drops, mk) = drop_counter();
        let mut store: TopoCacheStore<DropCounted> = TopoCacheStore::new(4096);
        let inv = current_inv_snapshot();
        let k = mk_key(702, 4, 1, 55);

        let e1 = store.insert_checked(k, mk(), vec![], false, 1024, inv).unwrap();
        store.mark_used(e1);
        store.invalidate_all(); // E1 retired pending, uses=1
        let e2 = store.insert_checked(k, mk(), vec![], false, 1024, inv).unwrap();
        assert_ne!(e2, e1);
        store.mark_used(e2); // E2 active, uses=1
        assert_eq!(drops.load(Ordering::SeqCst), 0);

        // CL1 submits with fence f1: only E1 gets last_used_fence=f1.
        store.seal_submission(&[(e1, 1)], 11);
        // E2 is still active with pending_uses=1; retire it (e.g. invalidation)
        // and verify it stays blocked (u64::MAX), not f1.
        store.invalidate_all();
        assert_eq!(store.pending_release_len(), 2);
        // Drain with completed=f1 releases E1 only; E2 must survive.
        assert_eq!(store.drain_released(11), 1);
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        assert_eq!(store.pending_release_len(), 1);
        assert_eq!(store.pending_release_min_fence(), Some(u64::MAX));

        // E2's own submission seal (f2) then drain releases the second value.
        store.seal_submission(&[(e2, 1)], 12);
        assert_eq!(store.pending_release_min_fence(), Some(12));
        assert_eq!(store.drain_released(11), 0);
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        assert_eq!(store.drain_released(12), 1);
        assert_eq!(drops.load(Ordering::SeqCst), 2);
        assert_eq!(store.pending_release_len(), 0);
    }

    /// B1 regression with `insert_or_defer`/`hold_retired`: deferred/active
    /// same-key entries get distinct ids and seal/cancel of one never touches
    /// the others.
    #[test]
    fn same_key_held_and_active_instances_isolated_by_id() {
        let (drops, mk) = drop_counter();
        let inv = current_inv_snapshot();
        let k = mk_key(703, 2, 2, 99);

        // Phase 1: two retired pending entries (E1 canceled, E2 sealed) plus a
        // deferred `insert_or_defer` entry E3, all sharing key K.
        let mut store: TopoCacheStore<DropCounted> = TopoCacheStore::new(2048);
        let e1 = store.insert_checked(k, mk(), vec![], false, 1024, inv).unwrap();
        store.mark_used(e1);
        store.invalidate_all(); // E1 pending (1024, uses=1)

        let e2 = store.insert_checked(k, mk(), vec![], false, 1024, inv).unwrap();
        assert_ne!(e2, e1);
        store.mark_used(e2);
        store.invalidate_all(); // E2 pending (1024, uses=1); budget full
        assert_eq!(store.pending_release_len(), 2);

        // Third same-key value cannot fit active budget -> retained via
        // `hold_retired` (own id, one pre-accounted use).
        let (e3, active3) = store.insert_or_defer(k, mk(), vec![], false, 1024, inv);
        assert!(!active3);
        assert_ne!(e3, e1);
        assert_ne!(e3, e2);
        assert_eq!(store.pending_release_len(), 3);
        assert_eq!(store.len(), 0);
        assert_eq!(drops.load(Ordering::SeqCst), 0);

        // Cancel E1 (CL1 reset) releases only E1 after drain(0); E2 and E3 stay.
        store.cancel_pending_use(e1, 1);
        assert_eq!(store.drain_released(0), 1);
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        assert_eq!(store.pending_release_len(), 2);

        // Seal E2 at f=5: only E2 becomes releasable; E3 stays blocked at MAX.
        store.seal_submission(&[(e2, 1)], 5);
        assert_eq!(store.pending_release_min_fence(), Some(5));
        assert_eq!(store.drain_released(12), 1, "only E2 released, E3 held");
        assert_eq!(drops.load(Ordering::SeqCst), 2);
        assert_eq!(store.pending_release_len(), 1);
        assert_eq!(store.pending_release_min_fence(), Some(u64::MAX));

        // E3 only released after sealing its own id/count and its fence completing.
        store.seal_submission(&[(e3, 1)], 6);
        assert_eq!(store.pending_release_min_fence(), Some(6));
        assert_eq!(store.drain_released(5), 0);
        assert_eq!(store.drain_released(6), 1);
        assert_eq!(drops.load(Ordering::SeqCst), 3);
        assert_eq!(store.pending_release_len(), 0);

        // Phase 2: a held entry and an active entry coexist under the same key
        // with distinct ids; `get_mut_with_id` returns the active id and
        // canceling/sealing the held id never affects the active entry.
        let mut store2: TopoCacheStore<DropCounted> = TopoCacheStore::new(4096);
        let held = store2.hold_retired(k, mk(), 1024);
        let active = store2.insert_checked(k, mk(), vec![], false, 1024, inv).unwrap();
        assert_ne!(held, active);
        store2.mark_used(active);
        assert_eq!(store2.get_mut_with_id(&k).map(|(id, _)| id), Some(active));
        // Cancel/seal the held id at f=9: active entry unaffected.
        store2.seal_submission(&[(held, 1)], 9);
        assert_eq!(store2.drain_released(9), 1);
        assert_eq!(drops.load(Ordering::SeqCst), 4);
        assert!(store2.get_mut(&k).is_some(), "active same-key entry preserved");
        assert_eq!(store2.len(), 1);
        // Active entry still needs its own id sealed; retire + seal + drain.
        assert!(store2.force_retire_id(active, "test_retire"));
        assert_eq!(store2.pending_release_min_fence(), Some(u64::MAX));
        store2.seal_submission(&[(active, 1)], 10);
        assert_eq!(store2.drain_released(10), 1);
        assert_eq!(drops.load(Ordering::SeqCst), 5);
    }

    fn dyn_sig(h: u64) -> TopoDynamicSig {
        TopoDynamicSig {
            deps_hash: h,
            x: 130,
            y: 1,
            z: 1,
            cx: 130,
            cy: 1,
            cz: 1,
        }
    }

    #[test]
    fn topo_dynamic_detector_requires_varying_signatures_and_reprobes() {
        let mut det = TopoDynamicDetector::default();
        // Repeated identical-signature misses (eviction/budget pressure on a
        // static topology) never accumulate a varying streak or cooldown.
        for _ in 0..10 {
            assert!(!det.should_skip(7));
            det.record_all_miss(7, dyn_sig(0xA));
        }
        {
            let st = det.states.get(&7).unwrap();
            assert_eq!(st.varying_miss_streak, 0);
            assert_eq!(st.skip_remaining, 0);
        }
        // Varying signatures accumulate; the 4th all-miss triggers cooldown.
        for h in 1..TOPO_DYNAMIC_MISS_THRESHOLD as u64 {
            assert!(!det.should_skip(7));
            det.record_all_miss(7, dyn_sig(h));
            assert_eq!(det.states.get(&7).unwrap().skip_remaining, 0);
        }
        assert!(!det.should_skip(7));
        det.record_all_miss(7, dyn_sig(4));
        assert_eq!(
            det.states.get(&7).unwrap().skip_remaining,
            TOPO_DYNAMIC_SKIP_COOLDOWN
        );
        // Next COOLDOWN dispatches bypass; after they are consumed exactly one
        // re-probe is allowed.
        for i in 0..TOPO_DYNAMIC_SKIP_COOLDOWN {
            assert!(det.should_skip(7), "cooldown skip #{i}");
        }
        assert!(!det.should_skip(7), "single re-probe must be allowed");
        // Probe miss re-arms the cooldown.
        det.record_all_miss(7, dyn_sig(5));
        assert_eq!(
            det.states.get(&7).unwrap().skip_remaining,
            TOPO_DYNAMIC_SKIP_COOLDOWN
        );
        for _ in 0..TOPO_DYNAMIC_SKIP_COOLDOWN {
            assert!(det.should_skip(7));
        }
        assert!(!det.should_skip(7));
        // Probe hit clears the PSO state completely.
        det.record_hit(7);
        assert_eq!(det.states.len(), 0);
        assert!(!det.should_skip(7));
        // A hit on an untracked PSO is a zero-allocation/no-op fast path.
        det.record_hit(999);
        assert!(det.states.is_empty());
    }

    #[test]
    fn topo_dynamic_detector_map_is_bounded_and_invalidations_clear_it() {
        let mut det = TopoDynamicDetector::default();
        for k in 1..=TOPO_DYNAMIC_MAX_PSOS as u64 {
            det.record_all_miss(k, dyn_sig(1));
        }
        assert_eq!(det.states.len(), TOPO_DYNAMIC_MAX_PSOS);
        det.record_all_miss(TOPO_DYNAMIC_MAX_PSOS as u64 + 1, dyn_sig(1));
        assert_eq!(det.states.len(), 1, "overflow must clear tracked states");
        assert!(det
            .states
            .contains_key(&(TOPO_DYNAMIC_MAX_PSOS as u64 + 1)));

        let mut store: TopoCacheStore<u32> = TopoCacheStore::new(4096);
        for _ in 0..TOPO_DYNAMIC_MISS_THRESHOLD {
            store.topo_dynamic_record_all_miss(9, dyn_sig(2));
        }
        assert_eq!(store.topo_dynamic_tracked_psos(), 1);
        store.invalidate_pso(9);
        assert_eq!(store.topo_dynamic_tracked_psos(), 0);

        store.topo_dynamic_record_all_miss(10, dyn_sig(2));
        store.clear_pending_release();
        assert_eq!(store.topo_dynamic_tracked_psos(), 0);

        store.topo_dynamic_record_all_miss(11, dyn_sig(2));
        store.invalidate_all();
        assert_eq!(store.topo_dynamic_tracked_psos(), 0);
    }
}
