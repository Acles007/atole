# Testing & Visual Verification

## Automated Tests
- Run `cargo test --workspace` after every code change.
- Add regression tests for every bug fixed in memory sync, topology caching, or shader routing.

## Visual Verification Protocol
1. Never mix frame capture with scored performance timing.
2. Compare a fixed scene/camera between **control** (previous known-good commit) and **candidate**.
3. Check for:
   - Missing meshes or corrupted index buffers (`TopologyCache` regressions)
   - Black frames / broken post-processing (GCN root-constant regressions)
   - NaN/firefly artifacts in non-DXR fallback lighting
