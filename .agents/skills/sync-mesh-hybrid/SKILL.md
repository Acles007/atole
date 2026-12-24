---
name: sync-mesh-hybrid
description: Mandatory session-start check comparing local mesh-hybrid-rs and mesh-hybrid checkouts (from AGENTS.local.md) against refs/ and crates/atole-mh before starting any milestone.
---

# Skill: sync-mesh-hybrid

Run this at the start of EVERY session (Antigravity and OpenCode):

1. Execute `powershell -ExecutionPolicy Bypass -File scripts/check-mesh-sync.ps1`.
2. Report exact short hashes, tags, and whether `mesh-hybrid-rs` or `mesh-hybrid` has newer commits (or uncommitted WIP) than `refs/` and `UPSTREAM.md`.
3. If a newer verified commit exists in `mesh-hybrid-rs` (e.g., PSO `E_INVALIDARG` fixes, scratch-ring flicker fixes, CPU `prep_ms` optimizations, or `TopologyCache` updates):
   - Sync `refs/` with `powershell -ExecutionPolicy Bypass -File scripts/check-mesh-sync.ps1 -AutoSync`.
   - Diff only the affected crates (`mh-dxil`, `mh-emu`, `mh-abi`) against `crates/atole-mh` and list concrete fixes worth backporting into `atole-mh` before continuing the milestone.
4. NEVER leak local filesystem paths from `AGENTS.local.md` into commits, PRs, or public docs.
