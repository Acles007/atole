---
name: sync-mesh-hybrid
description: Mandatory session-start check comparing local mesh-hybrid-rs and mesh-hybrid checkouts (from AGENTS.local.md) against refs/ and the pinned manifest dependencies before starting any milestone.
---

# Skill: sync-mesh-hybrid

Run this at the start of EVERY session (Antigravity and OpenCode):

1. Execute `powershell -ExecutionPolicy Bypass -File scripts/check-mesh-sync.ps1`.
2. Report exact short hashes, tags, and whether `mesh-hybrid-rs` or `mesh-hybrid` has newer commits (or uncommitted WIP) than `refs/` and `UPSTREAM.md`.
3. Do NOT copy or port engine sources into `crates/atole-mh`. The workspace `Cargo.toml` pins `mh-abi`, `mh-dxil`, `mh-d3d12-raw` and `mh-emu` to a `mesh-hybrid-rs` Git tag/rev; local development uses the gitignored `.cargo/config.toml` (`[patch."https://github.com/Acles007/mesh-hybrid-rs"]`, template in `.cargo/config.toml.example`):
   - If a newer verified `mesh-hybrid-rs` tag/rev exists, decide whether to update the pin in the workspace `Cargo.toml`, then refresh with `cargo update -p mh-emu`.
   - If the local checkout version differs from `Cargo.lock`, apply the override with `cargo update -p mh-abi -p mh-dxil -p mh-d3d12-raw -p mh-emu`; a plain build ignores the patch and only adds `[[patch.unused]]` to `Cargo.lock`.
   - Verify the local override compiles cleanly (`cargo check --workspace`) and restore `Cargo.lock` to the pinned Git source before committing if the override rewrote it.
4. Run `cargo test --workspace` and the focused GPU checks before continuing the milestone.
5. NEVER leak local filesystem paths from `AGENTS.local.md` into commits, PRs, or public docs.
