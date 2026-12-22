//! Embedded Tier-0 Mesh Shader emulation bridge (target home for mesh-hybrid-rs `mh-emu`).
//!
//! Integrates Tier-0 Indexed routing, VRAM `TopologyCache`, and offline PSO prewarming
//! directly inside the ATOLE workspace without external `d3d12.dll` proxy indirection.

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

#[cfg(test)]
mod tests {
    use super::*;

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
}
