//! Thin ATOLE adapter over the pinned `mesh-hybrid-rs` (`mh-emu`) engine.
//!
//! The engine crates (`mh-abi`, `mh-dxil`, `mh-d3d12-raw`, `mh-emu`) are
//! consumed directly as pinned Git dependencies from
//! `https://github.com/Acles007/mesh-hybrid-rs` (see the workspace
//! `Cargo.toml`). An optional local checkout override can be enabled with
//! `.cargo/config.toml` (see `.cargo/config.toml.example`).
//!
//! This crate only keeps the ATOLE-side policy (`DispatchHint`,
//! `ATOLE_SKIP_SHADOW_MESH` far-shadow skip flags) plus the tiny bridge helpers
//! and re-exports consumed by `atole-core`. No engine sources are duplicated
//! here.

pub use mh_emu::{engine, logic, root_sig, standin, stream, topo_cache};

/// Typed production tuning for the pinned engine (`TOPO_CACHE`, barrier fusion,
/// in-flight cap, compact scratch pool, capture policy).
pub mod tuning;

/// Per-PSO FAST/FALLBACK eligibility recorded at Mesh PSO creation time.
///
/// The engine does not expose per-dispatch variant counters, so the adapter
/// classifies each Mesh PSO once from its MS DXIL (the same `vs_mode_blocker`
/// gate used by `v0.10.16`) and the bridge aggregates lightweight telemetry.
pub mod variant {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};

    fn map() -> &'static Mutex<HashMap<usize, bool>> {
        static M: OnceLock<Mutex<HashMap<usize, bool>>> = OnceLock::new();
        M.get_or_init(|| Mutex::new(HashMap::new()))
    }

    fn game_rs_map() -> &'static Mutex<HashMap<usize, usize>> {
        static M: OnceLock<Mutex<HashMap<usize, usize>>> = OnceLock::new();
        M.get_or_init(|| Mutex::new(HashMap::new()))
    }

    pub fn record(pso: usize, fast_eligible: bool) {
        if pso == 0 {
            return;
        }
        if let Ok(mut g) = map().lock() {
            g.insert(pso, fast_eligible);
        }
    }

    pub fn is_fast_eligible(pso: usize) -> Option<bool> {
        if pso == 0 {
            return None;
        }
        map().lock().ok().and_then(|g| g.get(&pso).copied())
    }

    /// Records the title root signature pointer from the PSO stream so
    /// dispatches can report whether the command list matches it.
    pub fn record_game_rs(pso: usize, game_rs: usize) {
        if pso == 0 {
            return;
        }
        if let Ok(mut g) = game_rs_map().lock() {
            g.insert(pso, game_rs);
        }
    }

    pub fn game_rs(pso: usize) -> Option<usize> {
        if pso == 0 {
            return None;
        }
        game_rs_map().lock().ok().and_then(|g| g.get(&pso).copied())
    }

    pub fn clear() {
        if let Ok(mut g) = map().lock() {
            g.clear();
        }
        if let Ok(mut g) = game_rs_map().lock() {
            g.clear();
        }
    }

    /// Classifies a Mesh PSO from its MS DXIL using the `v0.10.16` FAST gates:
    /// no AS stage, no `vs_mode_blocker` (wave/quad/barrier/groupshared/per-prim),
    /// and literal output counts that cannot exceed the declared primitive bound.
    pub fn classify_ms_fast_eligible(ms_bytes: &[u8], has_as: bool) -> bool {
        if ms_bytes.is_empty() || has_as {
            return false;
        }
        let Ok(meta) = mh_dxil::extract_ms_meta_from_dxbc(ms_bytes) else {
            return false;
        };
        let Ok(ll) = mh_dxil::ir::disassemble_dxbc_to_ll(ms_bytes) else {
            return false;
        };
        if !matches!(mh_dxil::vs_mode_blocker(&ll), Ok(None)) {
            return false;
        }
        let max_prims = i64::from(meta.shader_max_prims);
        !mh_dxil::counts_can_exceed_prims(&ll, max_prims, max_prims)
    }
}

/// Wraps the engine's Mesh PSO creation to record FAST/FALLBACK eligibility for
/// telemetry. The stream and all engine semantics are unchanged.
///
/// # Safety
/// Same contract as `mh_emu::engine::handle_create_mesh_pipeline_state`.
pub unsafe fn handle_create_mesh_pipeline_state(
    dev2: *mut mh_d3d12_raw::vtables::ID3D12Device2,
    sv: &stream::StreamView,
    riid: *const mh_d3d12_raw::GUID,
    out: *mut *mut core::ffi::c_void,
    ops: &engine::EmuDeviceOps,
) -> mh_d3d12_raw::HRESULT {
    use mh_d3d12_raw::types::{
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_AS, D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_MS,
    };
    // SAFETY: `sv` keeps the caller's stream alive; `shader()` validates the
    // subobject size before reading the bytecode pointer.
    let ms_bytes: &[u8] = match unsafe { sv.shader(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_MS) } {
        Some(bc) if !bc.p_shader_bytecode.is_null() && bc.bytecode_length > 0 => unsafe {
            core::slice::from_raw_parts(bc.p_shader_bytecode as *const u8, bc.bytecode_length)
        },
        _ => &[],
    };
    let has_as = unsafe { sv.shader(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_AS) }
        .is_some_and(|bc| !bc.p_shader_bytecode.is_null() && bc.bytecode_length > 0);
    let fast_eligible = variant::classify_ms_fast_eligible(ms_bytes, has_as);
    // SAFETY: `sv` keeps the caller's stream alive; the root signature
    // subobject pointer identifies the title root signature used by the PSO.
    let game_rs = unsafe { sv.root_signature() } as usize;
    // SAFETY: Arguments obey the engine contract passed through verbatim.
    let hr = unsafe {
        engine::handle_create_mesh_pipeline_state(dev2, sv, riid, out, ops)
    };
    if hr >= 0 && !out.is_null() {
        // SAFETY: `out` is a writable out pointer updated by a successful call.
        let pso = unsafe { *out };
        if !pso.is_null() {
            variant::record(pso as usize, fast_eligible);
            variant::record_game_rs(pso as usize, game_rs);
        }
    }
    hr
}

/// Number of pending deferred dispatches on a command list (0 when untracked).
pub fn pending_dispatch_count(cl: usize) -> usize {
    if cl == 0 {
        return 0;
    }
    let Some(arc) = track::find_cl_state(cl) else {
        return 0;
    };
    let Ok(s) = arc.lock() else {
        return 0;
    };
    s.pending_dispatches.len()
}

/// Compact scratch geometry helpers for `v0.10.16` (`MESH_HYBRID_SCRATCH_MB`).
pub fn fast_slot_count(total_bytes: u64) -> u32 {
    logic::scratch_pool_fast_slot_count(total_bytes)
}

/// Runtime caches and pixel-shader barycentrics bridge helpers.
pub mod cache {
    pub use mh_emu::cache::*;

    /// Cheap `SFI0` check for `D3D_SHADER_REQUIRES_BARYCENTRICS` without DXC.
    pub fn ps_requires_barycentrics(ps_bytes: &[u8]) -> bool {
        !ps_bytes.is_empty() && mh_dxil::dxbc_requires_barycentrics(ps_bytes)
    }

    /// Compiles (once per process) a minimal pixel shader used as a last-resort
    /// fallback when a device lacks barycentrics and the shader actually reads
    /// `SV_Barycentrics` (so sanitization cannot strip the declaration). Returns
    /// `None` when DXC is unavailable or compilation fails.
    pub fn fallback_ps_barycentrics_bytes() -> Option<std::sync::Arc<[u8]>> {
        use std::sync::{Arc, OnceLock};
        static FALLBACK: OnceLock<Option<Arc<[u8]>>> = OnceLock::new();
        FALLBACK
            .get_or_init(|| {
                let dxc = mh_d3d12_raw::DxcSession::discover().ok()?;
                let hlsl = "float4 main() : SV_Target { return float4(0, 0, 0, 0); }";
                dxc.compile_hlsl(hlsl, "ps_6_0", "main")
                    .ok()
                    .map(|bytes| Arc::from(bytes.into_boxed_slice()))
            })
            .clone()
    }
}

/// Command-list state bridge helpers.
pub mod track {
    pub use mh_emu::track::*;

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

    /// Currently tracked title root signature for the requested stage
    /// (`graphics` = true for `SetGraphicsRootSignature`; `0` when unset).
    pub fn tracked_root_signature(cl: usize, graphics: bool) -> usize {
        if cl == 0 {
            return 0;
        }
        let Some(arc) = find_cl_state(cl) else {
            return 0;
        };
        let Ok(s) = arc.lock() else {
            return 0;
        };
        if graphics {
            s.gfx.rs
        } else {
            s.cmp.rs
        }
    }

    /// Diagnostic rendering of the tracked root state (parameter kinds and
    /// values), used only by env-gated removal tracing.
    pub fn describe_root_state(cl: usize, graphics: bool) -> String {
        let Some(arc) = find_cl_state(cl) else {
            return "no_cl_state".to_owned();
        };
        let Ok(s) = arc.lock() else {
            return "lock_failed".to_owned();
        };
        let bs = if graphics { &s.gfx } else { &s.cmp };
        let mut parts = Vec::new();
        for (i, arg) in bs.args.iter().enumerate() {
            match arg {
                RootArg::None => {}
                RootArg::Table(h) => parts.push(format!("{i}:table(0x{h:x})")),
                RootArg::Consts(v) => parts.push(format!("{i}:consts[{}]({:08x?})", v.len(), v)),
                RootArg::Cbv(va) => parts.push(format!("{i}:cbv(0x{va:x})")),
                RootArg::Srv(va) => parts.push(format!("{i}:srv(0x{va:x})")),
                RootArg::Uav(va) => parts.push(format!("{i}:uav(0x{va:x})")),
            }
        }
        format!("rs=0x{:x} args=[{}]", bs.rs, parts.join(" "))
    }

    /// Syncs the tracked root signature to `rs` after a PSO rebind translated
    /// the title signature to a different host-plan signature. Root arguments
    /// are reset only when the tracked signature actually changes.
    pub fn retarget_root_signature(cl: usize, graphics: bool, rs: usize) {
        if cl == 0 {
            return;
        }
        let Some(arc) = find_cl_state(cl) else {
            return;
        };
        let Ok(mut s) = arc.lock() else {
            return;
        };
        let bs = if graphics { &mut s.gfx } else { &mut s.cmp };
        if bs.rs != rs {
            bs.reset(rs);
            s.bump();
        }
    }

    /// True when emulation owns the requested stage (`graphics`/`compute` dirty)
    /// and the title is re-setting the same root signature. Such a call is a
    /// host no-op: bindings stay cached and the host root signature is not
    /// bounced.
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
}

/// Emulation scratch layout shared with the engine.
pub mod scratch {
    pub use mh_emu::scratch::*;

    /// Total fixed per-batch scratch layout (`K_SCRATCH_TOTAL`) inside the
    /// compact multi-slot pool (`MESH_HYBRID_SCRATCH_MB`, default 96 MiB).
    pub const TOTAL_BYTES: u64 = mh_dxil::meta::K_SCRATCH_TOTAL as u64;
    /// Compact FAST slot stride (`65 792 B`, `K_DRAW_ARGS_REGION_BYTES + 256`).
    pub const FAST_SLOT_STRIDE_BYTES: u64 = mh_emu::logic::SCRATCH_FAST_SLOT_STRIDE;
    /// Hard maximum number of compact FAST bitmap slots (`765` in the arena).
    pub const FAST_MAX_SLOTS: u32 = mh_emu::logic::SCRATCH_FAST_MAX_SLOTS;
    /// Deferred Barrier-Fusion batch admission cap (`32`).
    pub const FUSION_BATCH_CAP: u32 = mh_emu::logic::SCRATCH_FUSION_BATCH_CAP;
    /// Hard ceiling of the lazily grown upload ring (32 blocks x 1 MiB).
    pub const UPLOAD_RING_MAX_BYTES: u64 = 32 << 20;
}

pub mod policy;

pub use mh_abi;
pub use mh_abi::{dxil_cache_dir, dxil_cache_dir_name, DXIL_CODEGEN_REV};
pub use mh_dxil;
pub use mh_d3d12_raw;
pub use mh_emu::{DISPATCH_MESH_SLOT, EMU_CONVERT_ABI, EMU_SCRATCH_SPACE};

pub use cache::{
    init_paths as init, queue_rs_sidecar, queue_shader_sidecar, trace_cl_rs_event,
    trace_host_root_param, trace_root_param, trace_roots_enabled, trace_roots_event,
    trace_roots_line, write_capture_line,
};
pub use engine::{
    cl_emu_active, cl_emu_compute_active, cl_emu_graphics_active, cl_stage_emu_flags,
    debug_indirect_skip_count, debug_inflight_wait_count, debug_max_observed_inflight,
    debug_reset_inflight_stats, debug_reset_scratch_stats, debug_scratch_clamped,
    debug_scratch_fast_slot_count, debug_scratch_fusion_batch_cap, debug_scratch_ranges,
    debug_scratch_total_bytes, debug_topo_cache_stats, debug_topo_fence_queries,
    debug_topo_plan_stats, debug_upload_slots, flush_emu_state_if_active,
    flush_pending_dispatches, get_device_native16, handle_dispatch_mesh,
    handle_dispatch_mesh_reason, handle_execute_command_lists, handle_execute_indirect_mesh,
    is_emu_pso, is_mesh_command_signature, on_cl_destroyed, on_cl_reset, on_device_created,
    on_device_destroyed, prepare_new_compute_root_signature,
    prepare_new_graphics_root_signature, register_command_signature,
    restore_host_compute_state_if_dirty, restore_host_graphics_state_if_dirty,
    set_barrier_fusion_override, set_device_native16, take_scratch_alloc_diag,
    try_handle_execute_indirect_mesh, try_handle_execute_indirect_mesh_reason, EmuClOps,
    EmuDeviceOps, ExecuteIndirectOutcome, PfnQueueExecuteCommandLists, ScratchDebugRange,
};
pub use logic::{
    max_inflight_submissions, set_max_inflight_override, set_scratch_pool_mb_override,
    SCRATCH_FUSION_BATCH_CAP,
};
pub use policy::{
    select_dispatch_mode, topology_cache_budget_bytes, topology_cache_enabled, DispatchHint,
    MeshDispatchMode,
};
pub use root_sig::{
    build_host_root_signature_blob, build_root_signature_variants, canonicalize_root_signature,
    register_root_signature, register_root_signature_ext, set_root_sig_api, RootSigRewrite,
};
pub use stream::{AlignedStreamBuf, StreamView};
pub use topo_cache::{
    debug_reset_topo_analysis_stats, debug_reset_topo_dynamic_stats, debug_topo_active_direct_entries,
    debug_topo_active_entries, debug_topo_analysis_calls, debug_topo_cl_bypass_skips,
    debug_topo_dynamic_skips, debug_topo_inv_queue_pushes, debug_topo_ms_pool_len,
    notify_descriptor_mutated, notify_pso_released, notify_resource_mutated,
    register_tracked_buffer, set_topo_cache_enabled_override, topo_cache_enabled,
    unregister_tracked_buffer,
};
pub use track::{mark_emu_compute_dirty, mark_emu_graphics_dirty};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scratch_bridge_constants_match_engine_contract() {
        assert_eq!(
            scratch::TOTAL_BYTES,
            mh_dxil::meta::K_SCRATCH_TOTAL as u64
        );
        // v0.10.16 compact slot geometry (`SCRATCH_FAST_SLOT_STRIDE=65 792`).
        assert_eq!(scratch::FAST_SLOT_STRIDE_BYTES, 65_792);
        assert_eq!(scratch::FAST_MAX_SLOTS, 765);
        assert_eq!(scratch::FUSION_BATCH_CAP, 32);
        assert_eq!(scratch::UPLOAD_RING_MAX_BYTES, 32 << 20);
        assert_eq!(scratch::MAX_COMMAND_SIGNATURE_ARGS, 64);
        assert_eq!(fast_slot_count(96 << 20), 749);
        assert_eq!(fast_slot_count(128 << 20), 765);
        assert_eq!(DXIL_CODEGEN_REV, "v11_cg14");
    }

    #[test]
    fn variant_classifier_rejects_empty_and_absent_ms() {
        assert!(!variant::classify_ms_fast_eligible(&[], false));
        assert!(!variant::classify_ms_fast_eligible(&[0u8; 16], false));
        assert!(!variant::classify_ms_fast_eligible(&[0u8; 16], true));
        variant::record(0x1234, true);
        assert_eq!(variant::is_fast_eligible(0x1234), Some(true));
        assert_eq!(variant::is_fast_eligible(0x9999), None);
        let cl = 0xBEEF_0001;
        track::on_cmd_reset(cl, 0);
        assert_eq!(pending_dispatch_count(cl), 0);
        assert_eq!(pending_dispatch_count(0), 0);
        track::on_cmd_destroyed(cl);
    }

    #[test]
    fn codegen_revision_and_dxil_cache_dir_are_v11_cg14() {
        assert_eq!(DXIL_CODEGEN_REV, "v11_cg14");
        assert_eq!(dxil_cache_dir_name(), "v11_cg14");
        let dir = dxil_cache_dir(std::path::Path::new("cache-root"));
        assert_eq!(dir, std::path::Path::new("cache-root").join("v11_cg14"));
    }

    #[test]
    fn variant_classifier_follows_v01016_vs_mode_gate_with_dxc() {
        let Ok(dxc) = mh_d3d12_raw::DxcSession::discover() else {
            eprintln!("DXC unavailable; skipping variant gate test");
            return;
        };
        let wave_hlsl = r#"
struct VSOut { float4 pos : SV_Position; };
[numthreads(4,1,1)]
[outputtopology("triangle")]
void main(uint gtid : SV_GroupThreadID, out vertices VSOut v[4], out indices uint3 t[2]) {
    uint lane = WaveReadLaneFirst(gtid);
    SetMeshOutputCounts(4, 2);
    if (gtid < 4u) { VSOut o; o.pos = float4(0, 0, 0.5 + float(lane) * 0.001, 1); v[gtid] = o; }
    if (gtid < 2u) { t[gtid] = uint3(0, 1, 2); }
}
"#;
        let plain_hlsl = r#"
struct VSOut { float4 pos : SV_Position; };
[numthreads(4,1,1)]
[outputtopology("triangle")]
void main(uint gtid : SV_GroupThreadID, out vertices VSOut v[4], out indices uint3 t[2]) {
    SetMeshOutputCounts(4, 2);
    if (gtid < 4u) { VSOut o; o.pos = float4(0, 0, 0.5, 1); v[gtid] = o; }
    if (gtid < 2u) { t[gtid] = uint3(0, 1, 2); }
}
"#;
        let Ok(wave_ms) = dxc.compile_hlsl(wave_hlsl, "ms_6_5", "main") else {
            return;
        };
        let Ok(plain_ms) = dxc.compile_hlsl(plain_hlsl, "ms_6_5", "main") else {
            return;
        };
        assert!(
            !variant::classify_ms_fast_eligible(&wave_ms, false),
            "wave op MS must be routed to FALLBACK"
        );
        assert!(
            variant::classify_ms_fast_eligible(&plain_ms, false),
            "plain static MS must be FAST-eligible"
        );
        assert!(
            !variant::classify_ms_fast_eligible(&plain_ms, true),
            "AS+MS always stays FALLBACK"
        );
    }

    #[test]
    fn track_bridge_helpers_follow_active_state() {
        let cl = 0xA701_E002usize;
        track::on_cmd_reset(cl, 0);
        track::on_cmd_set_pso(cl, 0x2222);
        track::on_cmd_set_root_signature(cl, true, 0x1111);
        assert_eq!(track::tracked_pso(cl), 0x2222);
        // Host owns the stage -> never skipped.
        assert!(!track::root_signature_unchanged_while_active(
            cl, true, 0x1111
        ));
        // Emulation-only (graphics) dirty -> same RS is skip-eligible.
        mark_emu_graphics_dirty(cl);
        assert!(track::root_signature_unchanged_while_active(
            cl, true, 0x1111
        ));
        assert!(!track::root_signature_unchanged_while_active(
            cl, true, 0x2222
        ));
        // Compute stage is untouched by a graphics-only dirty flag.
        assert!(!track::root_signature_unchanged_while_active(
            cl, false, 0
        ));
        mark_emu_compute_dirty(cl);
        assert!(track::root_signature_unchanged_while_active(
            cl, false, 0
        ));
        track::on_cmd_destroyed(cl);
        assert_eq!(track::tracked_pso(cl), 0);
    }

    #[test]
    fn barycentrics_bridge_rejects_empty_and_falls_back_to_mh_dxil() {
        assert!(!cache::ps_requires_barycentrics(&[]));
        let fallback = cache::fallback_ps_barycentrics_bytes();
        assert!(fallback.is_none() || fallback.as_ref().is_some_and(|b| !b.is_empty()));
    }
}
