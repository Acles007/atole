//! Per-command-list state tracking with dirty-tracking for lazy restore.
//!
//! Mirrors `refs/mesh-hybrid-cpp/src/proxy/track.{h,cpp}`. All maps are
//! process-lifetime leaked singletons (zero COM `Release()` during process
//! detach/CRT teardown).

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};

use mh_d3d12_raw::types::{
    D3D12IndexBufferView, D3D12PrimitiveTopology, D3D12ResourceStates, D3D12VertexBufferView,
    D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_INDEX_BUFFER,
    D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
};

use crate::logic::{ScratchSlotAlloc, UploadSlotRef};
use crate::topo_cache::TopologyCacheKey;

pub const MAX_ROOT_PARAMS: usize = 64;
pub const MAX_CONST_DWORDS: usize = 1024;

/// Scratch resource "read" state shared by every emulated sequence start/end:
/// `INDEX_BUFFER | NON_PIXEL_SHADER_RESOURCE | INDIRECT_ARGUMENT | COPY_SOURCE`.
pub const EMU_SCRATCH_READ: D3D12ResourceStates = D3D12_RESOURCE_STATE_INDEX_BUFFER
    | D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE
    | D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT
    | D3D12_RESOURCE_STATE_COPY_SOURCE;

/// Sentinel for `ClState::emu_scratch_fast_slot` (no fast slot owned yet).
pub const SCRATCH_NO_SLOT: u32 = u32::MAX;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum RootArg {
    #[default]
    None,
    Table(u64),
    Consts(Vec<u32>),
    Cbv(u64),
    Srv(u64),
    Uav(u64),
}

/// Delta-binding cache entry for one emulated root parameter. Stores both the
/// tracked game argument and the effective shrunk-CBV GPU VA (0 for non-shrunk
/// parameters) so a changed upload-slot VA always re-emits the setter even when
/// the tracked `RootArg` value is unchanged.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BoundRootArg {
    pub arg: RootArg,
    pub va: u64,
}

/// Per-CL cache of a 256-byte upload-ring slot holding one CBV-shrunk
/// `RootArg::Consts` payload. Slots are immutable while referenced by recorded
/// commands and only reused while still `UPLOAD_SLOT_RESERVED` for this CL.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShrinkCbCacheEntry {
    pub gfx_idx: u32,
    pub num_dwords: u32,
    /// Effective written dwords (zero-padded, length = min(num_dwords, 64)).
    pub vals: Vec<u32>,
    pub slot: u32,
    pub reserva_id: u64,
    pub va: u64,
}

#[derive(Clone, Debug, Default)]
pub struct BindState {
    pub rs: usize,
    pub args: Vec<RootArg>,
}

impl BindState {
    pub fn reset(&mut self, rs: usize) {
        self.rs = rs;
        self.args.clear();
    }

    pub fn at_mut(&mut self, idx: u32) -> Option<&mut RootArg> {
        let i = idx as usize;
        if i >= MAX_ROOT_PARAMS {
            return None;
        }
        if self.args.len() <= i {
            self.args.resize(i + 1, RootArg::None);
        }
        Some(&mut self.args[i])
    }
}

/// One queued `DispatchMesh` chunk deferred for Barrier Fusion (`CS_1..CS_N -> 1 barrier -> VS_1..VS_N`).
#[derive(Clone, Debug)]
pub struct PendingDispatch {
    pub mesh_group_id: u64,
    pub layout_hash: u64,
    pub compute_rs: usize,
    pub gfx_rs: usize,
    pub cs_pso: usize,
    pub gfx_pso: usize,
    pub emu_uav: u32,
    pub emu_srv: u32,
    pub emu_args_gfx: u32,
    pub emu_args_compute: u32,
    pub emu_off_gfx: u32,
    pub emu_off_compute: u32,
    pub off_is_cbv: bool,
    pub off_va: u64,
    pub gfx_param_map: Arc<[i32]>,
    pub compute_param_map: Arc<[i32]>,
    /// `(original_param_idx, num_dwords)` of `32BIT_CONSTANTS` params converted
    /// to root CBVs in the GFX variant.
    pub gfx_cbv_shrink: Arc<[(u32, u32)]>,
    /// GFX root param index -> CBV VA for shrunk params bound from `Consts`
    /// (upload-ring slots owned by this item until its fence completes).
    pub shrink_cb_vas: Vec<(u32, u64)>,
    pub is_line: bool,
    pub compacted: bool,
    pub index_only: bool,
    pub ib_fmt: u32,
    pub idx_region: u32,
    pub max_prims: u32,
    pub nx: u32,
    pub ny: u32,
    pub nz: u32,
    pub ox: u32,
    pub oy: u32,
    pub oz: u32,
    pub dims_va: u64,
    pub slot_alloc: ScratchSlotAlloc,
    pub scratch_slot_va: u64,
    /// Snapshot of game graphics root args when `state_ver` changed from the previous queued item.
    pub gfx_args_override: Option<BindState>,
    pub state_ver: u64,
    pub has_game_uav: bool,
    pub is_fast: bool,
}

#[derive(Clone, Debug)]
pub struct ClState {
    pub id: u64,
    pub pso: usize,
    pub topo: D3D12PrimitiveTopology,
    pub has_ib: bool,
    pub ib: D3D12IndexBufferView,
    pub vbs: Vec<(u32, D3D12VertexBufferView)>,
    pub gfx: BindState,
    pub cmp: BindState,

    // Device & upload ring slot reservation state
    pub emu_device: usize,
    /// Cached leaked `*const EmuDeviceSlot` address so hot dispatches skip
    /// `ID3D12DeviceChild::GetDevice` and `dev_map()` locking.
    pub emu_device_slot: usize,
    pub emu_upload_slots: Vec<UploadSlotRef>,
    /// Per-CL scratch resource state (physical resource single-state tracking):
    /// every emulated sequence starts and ends at [`EMU_SCRATCH_READ`].
    pub emu_scratch_state: D3D12ResourceStates,
    /// Fast/compacted scratch slot owned by this CL (`SCRATCH_NO_SLOT` = none).
    pub emu_scratch_fast_slot: u32,
    /// Recording generation in which `emu_scratch_fast_slot` was acquired and
    /// its full-window owner registered. A matching generation permits the
    /// hot path to reuse the slot without scanning device owners; reset/upload
    /// reset bumps `emu_scratch_gen` and clears the slot.
    pub emu_scratch_fast_owner_gen: u64,
    /// Fallback base offsets owned by this CL (indexed by pending batch item).
    pub emu_scratch_fallback_bases: Vec<u64>,
    /// `true` when this CL holds the exclusive AS scratch reservation (base 0).
    pub emu_scratch_as_owned: bool,
    /// `true` when this CL owns at least one scratch owner (including
    /// large/fallback index-only partitions) that must be sealed/cleaned up.
    pub emu_scratch_has_owner: bool,
    /// Per-recording scratch generation/epoch. Incremented on reset/destroy
    /// cleanup (`emu_upload_reset`) and `on_cmd_reset` so new recordings never
    /// reuse or extend owners from an earlier (possibly still in-flight)
    /// recording of the same Command List (`ClState.id` is stable across
    /// Reset). `Close`/`ClearState` keep the generation (same submission).
    pub emu_scratch_gen: u64,
    pub emu_norm_state_after: D3D12ResourceStates,
    pub emu_draw_rec_state_after: D3D12ResourceStates,
    pub emu_touched_norm: bool,
    pub emu_touched_draw_rec: bool,

    // Monotonic version bumped on every game state mutation
    pub state_ver: u64,

    // Dirty-tracking for lazy restore (`flush_emu_state_if_active`)
    pub emu_active: bool,
    /// Set when emulation (or compactor) mutated compute-side driver state
    /// (`SetComputeRootSignature`, root bindings, compute PSO) that must be
    /// restored before the host reuses the compute pipeline without calling
    /// `SetComputeRootSignature` again.
    pub compute_state_dirty: bool,
    /// Set when emulation mutated graphics-side driver state
    /// (`SetGraphicsRootSignature`, root bindings, PSO, IB, topology) that must
    /// be restored before the host reuses the graphics pipeline.
    pub graphics_state_dirty: bool,
    pub emu_bound_topo_tri: bool,
    pub emu_bound_off_valid: bool,
    pub emu_bound_ib_size: u32,
    pub emu_bound_ib_fmt: u32,
    pub emu_bound_off: [u32; 6],
    pub emu_bound_gfx_pso: usize,
    pub emu_bound_compute_rs: usize,
    pub emu_bound_gfx_rs: usize,
    pub emu_bound_args_ver: u64,
    pub emu_bound_scratch_va: u64,
    /// Last root args emitted to the emulated GFX/Compute root signatures
    /// (delta-binding cache; cleared when the root signature changes).
    pub emu_bound_gfx_args: Vec<BoundRootArg>,
    pub emu_bound_cmp_args: Vec<BoundRootArg>,
    /// Per-CL reusable CBV-shrink upload-slot cache (immutable slot contents).
    pub emu_shrink_cb_cache: Vec<ShrinkCbCacheEntry>,
    /// Cached `'static Mutex<EmuPso>` pointer for the current PSO + global
    /// registration generation (hot-path lookup cache).
    pub emu_pso_key: usize,
    pub emu_pso_cell: usize,
    pub emu_pso_gen: u64,

    // Deferred Barrier Fusion batch queue (Hito 5A Fase 2)
    pub pending_dispatches: Vec<PendingDispatch>,
    pub pending_allocs: Vec<ScratchSlotAlloc>,
    pub pending_last_state_ver: u64,
    pub has_pending_dispatches: bool,

    // Opt-in GPU timestamp profiling samples recorded on this CL (`MESH_HYBRID_PROFILE_GPU=1`).
    // Tuple: (sample_slot, nx, ny, nz, fused)
    pub prof_samples: Vec<(u32, u32, u32, u32, bool)>,

    // Async readback slots for `TopologyCache` compaction live index counts
    // (`slot`, generation `token`) reserved by this recording.
    pub topo_rb_slots: Vec<(u32, u64)>,

    /// `TopologyCache` entries referenced by this recording as
    /// `(key, entry_id)` unique pairs. A monotonic `entry_id` identifies the
    /// exact entry instance (two entries sharing a key after invalidation have
    /// different ids). Counts per id live in `topo_used_counts`.
    pub topo_used: Vec<(TopologyCacheKey, u64)>,
    pub topo_used_counts: HashMap<u64, u32>,
    /// `TopologyCache` entries created (miss) by this recording as
    /// `(key, entry_id)`. On Reset/Destroy without submit these exact ids are
    /// force-retired so a later CL cannot hit a resource whose contents never
    /// reached the GPU.
    pub topo_created: Vec<(TopologyCacheKey, u64)>,
    pub topo_used_set: HashSet<u64>,
    pub topo_created_set: HashSet<u64>,

    /// `true` when the command list used Enhanced Barriers (`ID3D12GraphicsCommandList7::Barrier`).
    /// Legacy `ResourceBarrier` calls must not be mixed with Enhanced Barriers on the same
    /// command list, so `TopologyCache` is disabled fail-safe for such lists.
    pub enhanced_barriers_seen: bool,
}

static NEXT_CL_ID: AtomicU64 = AtomicU64::new(1);
static ANY_EMU_ACTIVE: AtomicUsize = AtomicUsize::new(0);
static ANY_PENDING_DISPATCHES: AtomicUsize = AtomicUsize::new(0);

impl Default for ClState {
    fn default() -> Self {
        Self::new()
    }
}

impl ClState {
    pub fn new() -> Self {
        Self {
            id: NEXT_CL_ID.fetch_add(1, Ordering::Relaxed),
            pso: 0,
            topo: 0,
            has_ib: false,
            ib: D3D12IndexBufferView::default(),
            vbs: Vec::new(),
            gfx: BindState::default(),
            cmp: BindState::default(),
            emu_device: 0,
            emu_device_slot: 0,
            emu_upload_slots: Vec::new(),
            emu_scratch_state: EMU_SCRATCH_READ,
            emu_scratch_fast_slot: SCRATCH_NO_SLOT,
            emu_scratch_fast_owner_gen: 0,
            emu_scratch_fallback_bases: Vec::new(),
            emu_scratch_as_owned: false,
            emu_scratch_has_owner: false,
            emu_scratch_gen: 1,
            emu_norm_state_after: D3D12_RESOURCE_STATE_COMMON,
            emu_draw_rec_state_after: D3D12_RESOURCE_STATE_COMMON,
            emu_touched_norm: false,
            emu_touched_draw_rec: false,
            state_ver: 0,
            emu_active: false,
            compute_state_dirty: false,
            graphics_state_dirty: false,
            emu_bound_topo_tri: false,
            emu_bound_off_valid: false,
            emu_bound_ib_size: 0,
            emu_bound_ib_fmt: 0,
            emu_bound_off: [0; 6],
            emu_bound_gfx_pso: 0,
            emu_bound_compute_rs: 0,
            emu_bound_gfx_rs: 0,
            emu_bound_args_ver: 0,
            emu_bound_scratch_va: 0,
            emu_bound_gfx_args: Vec::new(),
            emu_bound_cmp_args: Vec::new(),
            emu_shrink_cb_cache: Vec::new(),
            emu_pso_key: 0,
            emu_pso_cell: 0,
            emu_pso_gen: 0,
            pending_dispatches: Vec::new(),
            pending_allocs: Vec::new(),
            pending_last_state_ver: 0,
            has_pending_dispatches: false,
            prof_samples: Vec::new(),
            topo_rb_slots: Vec::new(),
            topo_used: Vec::new(),
            topo_used_counts: HashMap::new(),
            topo_created: Vec::new(),
            topo_used_set: HashSet::new(),
            topo_created_set: HashSet::new(),
            enhanced_barriers_seen: false,
        }
    }

    #[inline]
    pub fn bump(&mut self) {
        self.state_ver = self.state_ver.wrapping_add(1);
    }

    /// Marks compute-side driver state as dirty (owned by emulation).
    #[inline]
    pub fn mark_compute_dirty(&mut self) {
        self.compute_state_dirty = true;
    }

    /// Marks graphics-side driver state as dirty (owned by emulation).
    #[inline]
    pub fn mark_graphics_dirty(&mut self) {
        self.graphics_state_dirty = true;
    }

    /// Marks both compute and graphics driver state as dirty.
    #[inline]
    pub fn mark_both_dirty(&mut self) {
        self.compute_state_dirty = true;
        self.graphics_state_dirty = true;
    }

    /// Invalidates every driver-binding cache tracked for emulated output
    /// (delta root args, shrunk CBV VAs, PSO, RS, topology, IB and scratch).
    /// Called whenever host/emulated driver state is (partially) restored or
    /// replaced, so a later dispatch re-emits every setter it relies on even
    /// when `emu_active` stays true due to the other stage still being dirty.
    pub fn emu_invalidate_all_bindings(&mut self) {
        self.emu_bound_topo_tri = false;
        self.emu_bound_off_valid = false;
        self.emu_bound_ib_size = 0;
        self.emu_bound_ib_fmt = 0;
        self.emu_bound_off = [0; 6];
        self.emu_bound_gfx_pso = 0;
        self.emu_bound_compute_rs = 0;
        self.emu_bound_gfx_rs = 0;
        self.emu_bound_args_ver = 0;
        self.emu_bound_scratch_va = 0;
        self.emu_bound_gfx_args.clear();
        self.emu_bound_cmp_args.clear();
    }

    pub fn emu_dirty_reset(&mut self) {
        set_emu_active(self, false);
        self.compute_state_dirty = false;
        self.graphics_state_dirty = false;
        self.emu_invalidate_all_bindings();
        self.emu_shrink_cb_cache.clear();
    }

    pub fn clear_pending_dispatches(&mut self) {
        self.pending_dispatches.clear();
        self.pending_allocs.clear();
        self.pending_last_state_ver = 0;
        set_has_pending_dispatches(self, false);
    }

    /// Registers a `TopologyCache` entry-instance use by this CL. `id` is the
    /// store-assigned entry identity (unique per active/retired instance even
    /// when two entries share the same `key`). Returns `true` when this was
    /// the first use of `id` in the recording.
    pub fn note_topo_used(&mut self, key: TopologyCacheKey, id: u64) -> bool {
        if id == 0 {
            return false;
        }
        if self.topo_used_set.insert(id) {
            self.topo_used.push((key, id));
            self.topo_used_counts.insert(id, 1);
            true
        } else {
            let c = self.topo_used_counts.entry(id).or_insert(1);
            *c = c.saturating_add(1);
            false
        }
    }

    /// Number of recorded uses of entry instance `id` in this CL (`0` when unseen).
    pub fn topo_used_count(&self, id: u64) -> u32 {
        self.topo_used_counts.get(&id).copied().unwrap_or(0)
    }

    /// Registers a `TopologyCache` entry instance created by this CL (deduped
    /// by entry id).
    pub fn note_topo_created(&mut self, key: TopologyCacheKey, id: u64) {
        if id != 0 && self.topo_created_set.insert(id) {
            self.topo_created.push((key, id));
        }
    }

    /// Clears all per-CL `TopologyCache` accounting lists/sets. Called after a
    /// successful `ExecuteCommandLists` seal or after `cleanup_emu_cl_unsubmitted`
    /// has processed them on Reset/Destroy.
    pub fn clear_topo_keys(&mut self) {
        self.topo_used.clear();
        self.topo_used_counts.clear();
        self.topo_created.clear();
        self.topo_used_set.clear();
        self.topo_created_set.clear();
    }

    pub fn full_reset(&mut self, initial_pso: usize) {
        self.pso = initial_pso;
        self.topo = 0;
        self.has_ib = false;
        self.ib = D3D12IndexBufferView::default();
        self.vbs.clear();
        self.gfx.reset(0);
        self.cmp.reset(0);
        self.clear_pending_dispatches();
        self.emu_dirty_reset();
        self.compute_state_dirty = false;
        self.graphics_state_dirty = false;
        self.enhanced_barriers_seen = false;
        self.emu_scratch_state = EMU_SCRATCH_READ;
        self.bump();
    }

    pub fn emu_upload_reset(&mut self) {
        self.emu_device = 0;
        self.emu_upload_slots.clear();
        self.emu_scratch_state = EMU_SCRATCH_READ;
        self.emu_scratch_fast_slot = SCRATCH_NO_SLOT;
        self.emu_scratch_fast_owner_gen = 0;
        self.emu_scratch_fallback_bases.clear();
        self.emu_scratch_as_owned = false;
        self.emu_scratch_has_owner = false;
        self.emu_shrink_cb_cache.clear();
        self.emu_scratch_gen = self.emu_scratch_gen.wrapping_add(1).max(1);
        self.emu_norm_state_after = D3D12_RESOURCE_STATE_COMMON;
        self.emu_draw_rec_state_after = D3D12_RESOURCE_STATE_COMMON;
        self.emu_touched_norm = false;
        self.emu_touched_draw_rec = false;
        self.clear_pending_dispatches();
        self.prof_samples.clear();
        self.topo_rb_slots.clear();
        self.clear_topo_keys();
        self.emu_dirty_reset();
        self.enhanced_barriers_seen = false;
    }
}

#[inline]
pub fn any_emu_active() -> bool {
    ANY_EMU_ACTIVE.load(Ordering::Acquire) != 0
}

#[inline]
pub fn any_pending_dispatches() -> bool {
    ANY_PENDING_DISPATCHES.load(Ordering::Acquire) != 0
}

pub fn set_has_pending_dispatches(s: &mut ClState, has: bool) {
    if s.has_pending_dispatches == has {
        return;
    }
    s.has_pending_dispatches = has;
    if has {
        ANY_PENDING_DISPATCHES.fetch_add(1, Ordering::Release);
    } else {
        let _ = ANY_PENDING_DISPATCHES.try_update(Ordering::Release, Ordering::Relaxed, |v| {
            Some(v.saturating_sub(1))
        });
    }
}

pub fn set_emu_active(s: &mut ClState, active: bool) {
    // Per-stage dirty flags (`compute_state_dirty` / `graphics_state_dirty`)
    // are owned by the explicit mutation sites: activating emulation alone
    // must not mark untouched stages dirty (e.g. a TopologyCache HIT only
    // touches graphics state and must never dirty compute).
    if s.emu_active == active {
        return;
    }
    s.emu_active = active;
    if active {
        ANY_EMU_ACTIVE.fetch_add(1, Ordering::Release);
    } else {
        let _ = ANY_EMU_ACTIVE.try_update(Ordering::Release, Ordering::Relaxed, |v| {
            Some(v.saturating_sub(1))
        });
    }
}

type ClMap = RwLock<HashMap<usize, Arc<Mutex<ClState>>>>;

fn cl_map() -> &'static ClMap {
    static MAP: OnceLock<&'static ClMap> = OnceLock::new();
    MAP.get_or_init(|| Box::leak(Box::new(RwLock::new(HashMap::new()))))
}

/// Bumped whenever a CL entry is removed so thread-local lookup caches do not
/// serve a stale Arc for a recycled address.
static CL_MAP_GEN: AtomicU64 = AtomicU64::new(1);

type ClTlsEntry = (usize, u64, Arc<Mutex<ClState>>);

std::thread_local! {
    static LAST_CL: std::cell::RefCell<Option<ClTlsEntry>> =
        const { std::cell::RefCell::new(None) };
}

fn cl_cache_get(cl: usize) -> Option<Arc<Mutex<ClState>>> {
    let gen = CL_MAP_GEN.load(Ordering::Acquire);
    LAST_CL.with(|c| {
        let b = c.borrow();
        match &*b {
            Some((addr, g, st)) if *addr == cl && *g == gen => Some(Arc::clone(st)),
            _ => None,
        }
    })
}

fn cl_cache_put(cl: usize, st: &Arc<Mutex<ClState>>) {
    let gen = CL_MAP_GEN.load(Ordering::Acquire);
    LAST_CL.with(|c| {
        *c.borrow_mut() = Some((cl, gen, Arc::clone(st)));
    });
}

pub fn get_cl_state(cl: usize) -> Option<Arc<Mutex<ClState>>> {
    if cl == 0 {
        return None;
    }
    if let Some(st) = cl_cache_get(cl) {
        return Some(st);
    }
    if let Ok(g) = cl_map().read() {
        if let Some(st) = g.get(&cl) {
            cl_cache_put(cl, st);
            return Some(Arc::clone(st));
        }
    }
    let mut g = cl_map().write().ok()?;
    let st = Arc::clone(
        g.entry(cl)
            .or_insert_with(|| Arc::new(Mutex::new(ClState::new()))),
    );
    cl_cache_put(cl, &st);
    Some(st)
}

pub fn find_cl_state(cl: usize) -> Option<Arc<Mutex<ClState>>> {
    if cl == 0 {
        return None;
    }
    if let Some(st) = cl_cache_get(cl) {
        return Some(st);
    }
    let g = cl_map().read().ok()?;
    let st = g.get(&cl)?;
    cl_cache_put(cl, st);
    Some(Arc::clone(st))
}

pub fn on_cmd_destroyed(cl: usize) {
    if cl == 0 {
        return;
    }
    CL_MAP_GEN.fetch_add(1, Ordering::AcqRel);
    LAST_CL.with(|c| {
        *c.borrow_mut() = None;
    });
    if let Ok(mut g) = cl_map().write() {
        g.remove(&cl);
    }
}

/// Clears TopologyCache per-CL accounting lists on every tracked command list
/// (device teardown path). Never drops COM references here; the device store
/// clears its retired values separately.
pub fn clear_all_cl_topo_accounting() {
    if let Ok(g) = cl_map().read() {
        for arc in g.values() {
            if let Ok(mut s) = arc.lock() {
                s.topo_rb_slots.clear();
                s.clear_topo_keys();
            }
        }
    }
}

fn with_cl<F: FnOnce(&mut ClState)>(cl: usize, f: F) {
    let Some(arc) = get_cl_state(cl) else {
        return;
    };
    let mut guard = match arc.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    f(&mut guard);
}

pub fn on_cmd_reset(cl: usize, pso: usize) {
    with_cl(cl, |s| {
        s.full_reset(pso);
        s.emu_scratch_gen = s.emu_scratch_gen.wrapping_add(1).max(1);
    });
}

pub fn on_cmd_clear_state(cl: usize, pso: usize) {
    with_cl(cl, |s| s.full_reset(pso));
}

/// Mirrors C++ `OnCmdClose`: resets per-command-list state without touching
/// reserved upload slots (which are cleaned up on Reset/destroy) and clears
/// emulation dirty-tracking.
pub fn on_cmd_close(cl: usize) {
    with_cl(cl, |s| s.full_reset(0));
}

pub fn on_cmd_set_pso(cl: usize, pso: usize) {
    with_cl(cl, |s| {
        s.pso = pso;
        s.bump();
    });
}

/// Mirrors C++ `OnCmdSetRootSignature`: in addition to resetting the bound root
/// args, invalidates the cached auxiliary root signature/offset bindings that
/// depend on the active root signature.
///
/// Also clears the corresponding emulation dirty flag (the host now owns that
/// stage's root signature) and drops `emu_active` when neither compute nor
/// graphics emulation state remains dirty. The proxy hooks are expected to call
/// `prepare_new_compute_root_signature` / `prepare_new_graphics_root_signature`
/// first so stale PSO/IB/topology are restored before the host's new root
/// signature is forwarded.
pub fn on_cmd_set_root_signature(cl: usize, graphics: bool, rs: usize) {
    if crate::cache::trace_roots_enabled() {
        let event = if graphics { "host_gfx_rs" } else { "host_cs_rs" };
        crate::cache::trace_cl_rs_event(cl, event, graphics, rs);
    }
    with_cl(cl, |s| {
        if graphics {
            s.gfx.reset(rs);
            s.graphics_state_dirty = false;
            s.emu_bound_gfx_rs = 0;
            s.emu_bound_args_ver = 0;
            s.emu_bound_off_valid = false;
            s.emu_bound_off = [0; 6];
            s.emu_bound_topo_tri = false;
            s.emu_bound_ib_size = 0;
            s.emu_bound_ib_fmt = 0;
            s.emu_bound_scratch_va = 0;
            s.emu_bound_gfx_pso = 0;
            s.emu_bound_gfx_args.clear();
        } else {
            s.cmp.reset(rs);
            s.compute_state_dirty = false;
            s.emu_bound_compute_rs = 0;
            s.emu_bound_off_valid = false;
            s.emu_bound_off = [0; 6];
            s.emu_bound_cmp_args.clear();
        }
        if !s.graphics_state_dirty && !s.compute_state_dirty {
            set_emu_active(s, false);
        }
        s.bump();
    });
}

/// Currently tracked title PSO pointer (`0` when untracked).
pub fn tracked_pso(cl: usize) -> usize {
    if cl == 0 {
        return 0;
    }
    let Some(arc) = find_cl_state(cl) else {
        return 0;
    };
    let Ok(s) = arc.lock() else {
        return 0;
    };
    s.pso
}

/// True when emulation owns the requested stage (`graphics`/`compute` dirty)
/// and the title is re-setting the same root signature. Such a call is a host
/// no-op: bindings stay cached and the host root signature is not bounced.
pub fn root_signature_unchanged_while_active(cl: usize, graphics: bool, rs: usize) -> bool {
    if cl == 0 {
        return false;
    }
    let Some(arc) = find_cl_state(cl) else {
        return false;
    };
    let Ok(s) = arc.lock() else {
        return false;
    };
    let active = if graphics {
        s.graphics_state_dirty
    } else {
        s.compute_state_dirty
    };
    let tracked = if graphics { s.gfx.rs } else { s.cmp.rs };
    active && tracked == rs
}

/// Marks compute-side emulation state dirty for `cl` (helper for external
/// callers/tests; no-op when the command list has no tracked state yet).
pub fn mark_emu_compute_dirty(cl: usize) {
    if cl == 0 {
        return;
    }
    let Some(arc) = find_cl_state(cl) else {
        return;
    };
    let mut guard = match arc.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    guard.compute_state_dirty = true;
}

/// Marks graphics-side emulation state dirty for `cl`.
pub fn mark_emu_graphics_dirty(cl: usize) {
    if cl == 0 {
        return;
    }
    let Some(arc) = find_cl_state(cl) else {
        return;
    };
    let mut guard = match arc.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    guard.graphics_state_dirty = true;
}

/// Marks that this command list recorded an Enhanced Barrier (`ID3D12GraphicsCommandList7`
/// `Barrier`). `TopologyCache` checks this flag and falls back fail-safe to
/// dynamic FAST because mixing legacy `ResourceBarrier` and Enhanced Barriers on
/// the same command list/driver path is undefined.
pub fn on_cl_enhanced_barrier(cl: usize) {
    with_cl(cl, |s| {
        s.enhanced_barriers_seen = true;
    });
}

pub fn on_cmd_root_table(cl: usize, graphics: bool, root_param: u32, gpu_handle: u64) {
    with_cl(cl, |s| {
        let bs = if graphics { &mut s.gfx } else { &mut s.cmp };
        if let Some(arg) = bs.at_mut(root_param) {
            *arg = RootArg::Table(gpu_handle);
        }
        s.bump();
    });
}

pub fn on_cmd_root_const1(cl: usize, graphics: bool, root_param: u32, value: u32, offset: u32) {
    let off = offset as usize;
    if off >= MAX_CONST_DWORDS {
        return;
    }
    with_cl(cl, |s| {
        let bs = if graphics { &mut s.gfx } else { &mut s.cmp };
        if let Some(arg) = bs.at_mut(root_param) {
            let v = match arg {
                RootArg::Consts(vec) => vec,
                _ => {
                    *arg = RootArg::Consts(Vec::new());
                    match arg {
                        RootArg::Consts(vec) => vec,
                        _ => unreachable!(),
                    }
                }
            };
            if v.len() <= off {
                v.resize(off + 1, 0);
            }
            v[off] = value;
        }
        s.bump();
    });
}

pub fn on_cmd_root_const_n(
    cl: usize,
    graphics: bool,
    root_param: u32,
    values: &[u32],
    offset: u32,
) {
    let off = offset as usize;
    if values.is_empty() || off >= MAX_CONST_DWORDS {
        return;
    }
    let copy_len = values.len().min(MAX_CONST_DWORDS - off);
    with_cl(cl, |s| {
        let bs = if graphics { &mut s.gfx } else { &mut s.cmp };
        if let Some(arg) = bs.at_mut(root_param) {
            let v = match arg {
                RootArg::Consts(vec) => vec,
                _ => {
                    *arg = RootArg::Consts(Vec::new());
                    match arg {
                        RootArg::Consts(vec) => vec,
                        _ => unreachable!(),
                    }
                }
            };
            let end = off + copy_len;
            if v.len() < end {
                v.resize(end, 0);
            }
            v[off..end].copy_from_slice(&values[..copy_len]);
        }
        s.bump();
    });
}

pub fn on_cmd_root_va(cl: usize, graphics: bool, va_kind: u32, root_param: u32, va: u64) {
    with_cl(cl, |s| {
        let bs = if graphics { &mut s.gfx } else { &mut s.cmp };
        if let Some(arg) = bs.at_mut(root_param) {
            *arg = match va_kind {
                0 => RootArg::Cbv(va),
                1 => RootArg::Srv(va),
                _ => RootArg::Uav(va),
            };
        }
        s.bump();
    });
}

pub fn on_cmd_topology(cl: usize, topo: D3D12PrimitiveTopology) {
    with_cl(cl, |s| {
        s.topo = topo;
        s.bump();
    });
}

pub fn on_cmd_index_buffer(cl: usize, view: Option<D3D12IndexBufferView>) {
    with_cl(cl, |s| {
        if let Some(v) = view {
            s.has_ib = true;
            s.ib = v;
        } else {
            s.has_ib = false;
            s.ib = D3D12IndexBufferView::default();
        }
        s.bump();
    });
}

pub fn on_cmd_vertex_buffers(cl: usize, start_slot: u32, views: &[D3D12VertexBufferView]) {
    with_cl(cl, |s| {
        for (i, &v) in views.iter().enumerate() {
            let slot = start_slot.wrapping_add(i as u32);
            if let Some(pos) = s.vbs.iter().position(|(sl, _)| *sl == slot) {
                if v.buffer_location == 0 && v.size_in_bytes == 0 {
                    s.vbs.remove(pos);
                } else {
                    s.vbs[pos].1 = v;
                }
            } else if v.buffer_location != 0 || v.size_in_bytes != 0 {
                s.vbs.push((slot, v));
            }
        }
        s.bump();
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cl_state_dirty_tracking_and_reset() {
        let mut s = ClState::new();
        assert!(!s.emu_active);
        let before = ANY_EMU_ACTIVE.load(Ordering::Acquire);
        set_emu_active(&mut s, true);
        set_emu_active(&mut s, true); // idempotent
        assert!(s.emu_active);
        assert!(any_emu_active());
        assert_eq!(ANY_EMU_ACTIVE.load(Ordering::Acquire), before + 1);

        s.emu_bound_compute_rs = 0x100;
        s.emu_bound_off_valid = true;
        s.emu_bound_off = [1, 2, 3, 4, 5, 6];
        s.emu_bound_gfx_pso = 0x200;
        s.emu_dirty_reset();
        assert!(!s.emu_active);
        assert_eq!(s.emu_bound_compute_rs, 0);
        assert_eq!(s.emu_bound_gfx_pso, 0);
        assert!(!s.emu_bound_off_valid);
        assert_eq!(ANY_EMU_ACTIVE.load(Ordering::Acquire), before);

        let v0 = s.state_ver;
        s.pso = 0xABC;
        s.full_reset(0xDEF);
        assert_eq!(s.pso, 0xDEF);
        assert!(s.state_ver > v0);
    }

    #[test]
    fn root_constants_accumulate_dest_offsets_and_clone_isolated() {
        let cl = 0xC105_E004usize;
        on_cmd_reset(cl, 0);
        let arc = get_cl_state(cl).expect("cl state");
        // SetGraphicsRoot32BitConstant at DestOffset=2 then a range at
        // offset 0+3: all four dwords must accumulate from offset 0.
        on_cmd_root_const1(cl, true, 0, 0xAA, 3);
        on_cmd_root_const_n(cl, true, 0, &[0x10, 0x20, 0x30], 0);
        let snap = {
            let s = arc.lock().unwrap();
            assert_eq!(
                s.gfx.args[0],
                RootArg::Consts(vec![0x10, 0x20, 0x30, 0xAA])
            );
            s.gfx.clone()
        };
        // Snapshot isolation: mutating a later param value must not mutate
        // the captured clone (fusion `gfx_args_override`).
        on_cmd_root_const1(cl, true, 0, 0xBB, 1);
        {
            let s = arc.lock().unwrap();
            assert_eq!(
                s.gfx.args[0],
                RootArg::Consts(vec![0x10, 0xBB, 0x30, 0xAA])
            );
        }
        assert_eq!(
            snap.args[0],
            RootArg::Consts(vec![0x10, 0x20, 0x30, 0xAA])
        );
        // Dedupe of TopologyCache keys per CL.
        {
            let mut s = arc.lock().unwrap();
            let key = crate::topo_cache::TopologyCacheKey {
                pso_key: 7,
                ox: 0,
                oy: 0,
                oz: 0,
                nx: 9,
                ny: 9,
                nz: 1,
                deps_hash: 42,
            };
            assert!(s.note_topo_used(key, 11));
            assert!(!s.note_topo_used(key, 11));
            assert_eq!(s.topo_used.len(), 1);
            assert_eq!(s.topo_used_count(11), 2);
            // A different instance id with the same key is tracked separately.
            assert!(s.note_topo_used(key, 12));
            assert_eq!(s.topo_used.len(), 2);
            assert_eq!(s.topo_used_count(12), 1);
            s.note_topo_created(key, 11);
            s.note_topo_created(key, 11);
            assert_eq!(s.topo_created.len(), 1);
            s.clear_topo_keys();
            assert!(s.topo_used.is_empty() && s.topo_created.is_empty());
            assert!(s.topo_used_set.is_empty() && s.topo_created_set.is_empty());
            assert!(s.topo_used_counts.is_empty());
        }
        on_cmd_destroyed(cl);
    }

    #[test]
    fn on_cmd_close_resets_state_but_preserves_upload_slots() {
        let cl = 0xC105_E001usize;
        on_cmd_reset(cl, 0);
        let arc = get_cl_state(cl).expect("cl state");
        {
            let mut s = arc.lock().unwrap();
            let slot = UploadSlotRef {
                slot: 7,
                reserva_id: 99,
            };
            s.emu_upload_slots.push(slot);
            s.pso = 0x1111;
            s.topo = 5;
            set_emu_active(&mut s, true);
            s.emu_bound_gfx_pso = 0x2222;
            s.emu_bound_gfx_rs = 0x3333;
            s.enhanced_barriers_seen = true;
        }
        on_cmd_close(cl);
        {
            let s = arc.lock().unwrap();
            assert_eq!(s.pso, 0);
            assert_eq!(s.topo, 0);
            assert!(!s.emu_active);
            assert_eq!(s.emu_bound_gfx_pso, 0);
            assert_eq!(s.emu_bound_gfx_rs, 0);
            assert!(!s.enhanced_barriers_seen);
            assert_eq!(
                s.emu_upload_slots.len(),
                1,
                "on_cmd_close must not touch upload slots"
            );
        }
        on_cmd_destroyed(cl);
    }

    #[test]
    fn scratch_generation_bumps_on_reset_and_upload_reset_only() {
        let cl = 0xC105_E003usize;
        on_cmd_reset(cl, 0);
        let arc = get_cl_state(cl).expect("cl state");
        let g0 = arc.lock().unwrap().emu_scratch_gen;
        // Close and ClearState stay within the same recording/submission.
        on_cmd_close(cl);
        assert_eq!(arc.lock().unwrap().emu_scratch_gen, g0);
        on_cmd_clear_state(cl, 0);
        assert_eq!(arc.lock().unwrap().emu_scratch_gen, g0);
        // Reset bumps the generation so re-recording never reuses old owners.
        on_cmd_reset(cl, 0);
        let g1 = arc.lock().unwrap().emu_scratch_gen;
        assert_ne!(g1, g0);
        // Upload reset (CL reset/destroy cleanup path) also bumps it.
        arc.lock().unwrap().emu_upload_reset();
        let g2 = arc.lock().unwrap().emu_scratch_gen;
        assert_ne!(g2, g1);
        on_cmd_destroyed(cl);
    }

    #[test]
    fn on_cmd_set_root_signature_clears_emu_bindings_like_cpp() {
        let cl = 0xC105_E002usize;
        on_cmd_reset(cl, 0);
        let arc = get_cl_state(cl).expect("cl state");
        {
            let mut s = arc.lock().unwrap();
            s.emu_bound_gfx_rs = 0x10;
            s.emu_bound_compute_rs = 0x20;
            s.emu_bound_args_ver = 7;
            s.emu_bound_off_valid = true;
        }
        on_cmd_set_root_signature(cl, true, 0xAA);
        {
            let s = arc.lock().unwrap();
            assert_eq!(s.gfx.rs, 0xAA);
            assert_eq!(s.emu_bound_gfx_rs, 0);
            assert_eq!(s.emu_bound_args_ver, 0);
            assert!(!s.emu_bound_off_valid);
            assert_eq!(s.emu_bound_compute_rs, 0x20, "graphics change keeps compute cache");
        }
        {
            let mut s = arc.lock().unwrap();
            s.emu_bound_compute_rs = 0x30;
            s.emu_bound_args_ver = 9;
            s.emu_bound_off_valid = true;
        }
        on_cmd_set_root_signature(cl, false, 0xBB);
        {
            let s = arc.lock().unwrap();
            assert_eq!(s.cmp.rs, 0xBB);
            assert_eq!(s.emu_bound_compute_rs, 0);
            assert!(!s.emu_bound_off_valid);
            assert_eq!(s.emu_bound_gfx_rs, 0);
        }
        on_cmd_destroyed(cl);
    }

    #[test]
    fn enhanced_barrier_flag_set_and_reset() {
        let cl = 0xC105_E003usize;
        on_cmd_reset(cl, 0);
        let arc = get_cl_state(cl).expect("cl state");
        assert!(!arc.lock().unwrap().enhanced_barriers_seen);
        on_cl_enhanced_barrier(cl);
        assert!(arc.lock().unwrap().enhanced_barriers_seen);
        on_cmd_reset(cl, 0);
        assert!(!arc.lock().unwrap().enhanced_barriers_seen);
        on_cl_enhanced_barrier(cl);
        arc.lock().unwrap().emu_upload_reset();
        assert!(!arc.lock().unwrap().enhanced_barriers_seen);
        on_cmd_destroyed(cl);
    }

    #[test]
    fn dirty_flags_transitions_via_root_signature_and_resets() {
        let cl = 0xC105_E010usize;
        on_cmd_reset(cl, 0);
        let arc = get_cl_state(cl).expect("cl state");
        {
            let s = arc.lock().unwrap();
            assert!(!s.compute_state_dirty);
            assert!(!s.graphics_state_dirty);
        }
        // v0.10.9: set_emu_active alone no longer marks stage flags; explicit
        // marks own each stage.
        {
            let mut s = arc.lock().unwrap();
            set_emu_active(&mut s, true);
            assert!(!s.compute_state_dirty);
            assert!(!s.graphics_state_dirty);
            assert!(s.emu_active);
            s.mark_both_dirty();
            assert!(s.compute_state_dirty);
            assert!(s.graphics_state_dirty);
        }
        // Marking helpers set individual flags without creating state for unknown CLs.
        mark_emu_compute_dirty(0);
        mark_emu_graphics_dirty(0);
        mark_emu_compute_dirty(0xDEAD_BEEF);

        // Graphics RS change clears only graphics dirty; compute still dirty.
        on_cmd_set_root_signature(cl, true, 0xAA);
        {
            let s = arc.lock().unwrap();
            assert!(!s.graphics_state_dirty);
            assert!(s.compute_state_dirty);
            assert!(s.emu_active, "compute dirty keeps emu_active");
        }
        // Compute RS change clears compute dirty; both flags are now false so
        // emu_active must drop.
        on_cmd_set_root_signature(cl, false, 0xBB);
        {
            let s = arc.lock().unwrap();
            assert!(!s.compute_state_dirty);
            assert!(!s.graphics_state_dirty);
            assert!(!s.emu_active);
        }
        // Individual marks via free helpers are independent.
        mark_emu_compute_dirty(cl);
        {
            let s = arc.lock().unwrap();
            assert!(s.compute_state_dirty);
            assert!(!s.graphics_state_dirty);
        }
        mark_emu_graphics_dirty(cl);
        {
            let s = arc.lock().unwrap();
            assert!(s.compute_state_dirty);
            assert!(s.graphics_state_dirty);
        }

        // emu_dirty_reset clears flags; full_reset/close also clear them.
        {
            let mut s = arc.lock().unwrap();
            s.mark_both_dirty();
            s.emu_dirty_reset();
            assert!(!s.compute_state_dirty);
            assert!(!s.graphics_state_dirty);
        }
        mark_emu_compute_dirty(cl);
        mark_emu_graphics_dirty(cl);
        on_cmd_close(cl);
        {
            let s = arc.lock().unwrap();
            assert!(!s.compute_state_dirty);
            assert!(!s.graphics_state_dirty);
            assert!(!s.emu_active);
        }
        on_cmd_reset(cl, 0);
        {
            let mut s = arc.lock().unwrap();
            s.mark_compute_dirty();
            s.full_reset(0);
            assert!(!s.compute_state_dirty);
            assert!(!s.graphics_state_dirty);
        }
        on_cmd_destroyed(cl);
    }
}
