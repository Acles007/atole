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

    /// Total fixed scratch allocation for one ring slot (`K_SCRATCH_TOTAL`).
    pub const TOTAL_BYTES: u64 = mh_dxil::meta::K_SCRATCH_TOTAL as u64;
    /// Fast slot stride (2 MiB per additional ring slot).
    pub const SLOT_STRIDE_BYTES: u64 = 2 << 20;
    /// Hard maximum number of scratch ring slots (engine tries 32 -> 16 -> 8 -> 1).
    pub const RING_MAX_SLOTS: u32 = 32;
    /// Hard ceiling of the lazily grown upload ring (32 blocks x 1 MiB).
    pub const UPLOAD_RING_MAX_BYTES: u64 = 32 << 20;
}

pub mod policy;

pub use mh_abi;
pub use mh_abi::{dxil_cache_dir, dxil_cache_dir_name, DXIL_CODEGEN_REV};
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
    debug_scratch_total_bytes, debug_topo_cache_stats, debug_topo_plan_stats, debug_upload_slots,
    flush_emu_state_if_active, flush_pending_dispatches, get_device_native16,
    handle_create_mesh_pipeline_state, handle_dispatch_mesh, handle_execute_command_lists,
    handle_execute_indirect_mesh, is_emu_pso, is_mesh_command_signature, on_cl_destroyed,
    on_cl_reset, on_device_created, on_device_destroyed, prepare_new_compute_root_signature,
    prepare_new_graphics_root_signature, register_command_signature,
    restore_host_compute_state_if_dirty, restore_host_graphics_state_if_dirty,
    set_barrier_fusion_override, set_device_native16, try_handle_execute_indirect_mesh, EmuClOps,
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
    debug_reset_topo_dynamic_stats, debug_topo_dynamic_skips, notify_descriptor_mutated,
    notify_pso_released, notify_resource_mutated, register_tracked_buffer,
    set_topo_cache_enabled_override, topo_cache_enabled, unregister_tracked_buffer,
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
        assert_eq!(scratch::SLOT_STRIDE_BYTES, 2 << 20);
        assert_eq!(scratch::RING_MAX_SLOTS, 32);
        assert_eq!(scratch::UPLOAD_RING_MAX_BYTES, 32 << 20);
        assert_eq!(scratch::MAX_COMMAND_SIGNATURE_ARGS, 64);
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
