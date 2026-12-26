//! ATOLE integration policy on top of the pinned `mesh-hybrid-rs` (`mh-emu`) engine.
//!
//! Keeps the original ATOLE dispatch-mode facade (`DispatchHint` /
//! `ATOLE_SKIP_SHADOW_MESH` far-shadow skip flags) while the `mh-emu` crate
//! provides the native runtime.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MeshDispatchMode {
    /// Fast path: cached topology in VRAM + indexed draw (Tier-0 Indexed)
    Tier0Indexed,
    /// Dynamic path: full compute-to-VS fallback when topology is uncached
    DynamicFallback,
    /// Culled (e.g. far shadow cascade skipped on iGPU)
    Skipped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DispatchHint {
    pub is_far_shadow_cascade: bool,
    pub topology_cached: bool,
}

/// Selects the Tier-0 dispatch route. Far shadow cascades may be culled on Vega 8.
pub fn select_dispatch_mode(hint: DispatchHint, skip_far_shadows: bool) -> MeshDispatchMode {
    if skip_far_shadows && hint.is_far_shadow_cascade {
        return MeshDispatchMode::Skipped;
    }
    if hint.topology_cached {
        MeshDispatchMode::Tier0Indexed
    } else {
        MeshDispatchMode::DynamicFallback
    }
}

/// Effective `TopologyCache` VRAM budget (defaults to 64 MiB, hard-capped at 2048 MiB).
pub fn topology_cache_budget_bytes() -> u64 {
    crate::topo_cache::topo_cache_budget_bytes()
}

/// Whether the `TopologyCache` is enabled (`MESH_HYBRID_TOPO_CACHE`, default on).
pub fn topology_cache_enabled() -> bool {
    crate::topo_cache::topo_cache_enabled()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::topo_cache::DEFAULT_TOPO_CACHE_BYTES;

    #[test]
    fn selects_tier0_indexed_when_cached() {
        let mode = select_dispatch_mode(
            DispatchHint {
                is_far_shadow_cascade: false,
                topology_cached: true,
            },
            true,
        );
        assert_eq!(mode, MeshDispatchMode::Tier0Indexed);
    }

    #[test]
    fn skips_far_shadow_cascades_when_enabled() {
        let mode = select_dispatch_mode(
            DispatchHint {
                is_far_shadow_cascade: true,
                topology_cached: true,
            },
            true,
        );
        assert_eq!(mode, MeshDispatchMode::Skipped);
    }

    #[test]
    fn topology_cache_budget_is_within_hard_caps() {
        let budget = topology_cache_budget_bytes();
        assert!(
            ((1 << 20)..=(2048 << 20)).contains(&budget),
            "budget={budget} must stay within 1..=2048 MiB"
        );
        assert_eq!(DEFAULT_TOPO_CACHE_BYTES, 64 << 20);
    }
}
