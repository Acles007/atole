---
name: upstream-cherry-pick
description: Inspect reference repos in refs/ (VODKA, vodka-rdna, pascalvodka, mesh-hybrid-rs, XCL) and port minimal, cleanly attributed changes into atole.
---

# Skill: upstream-cherry-pick

Use this skill when porting a fix, shader workaround, or subsystem from a reference repository in `refs/`.

## Rules

1. **Inspect before copying**
   - Read the target upstream code in `refs/<repo>/` and trace producer -> consumer in `docs/development/architecture.md`.
   - Never copy bulk unrelated files, telemetry, hardcoded local paths, or proprietary assets.

2. **Adapt for Tier-0 / AMD Vega 8**
   - Check whether the upstream change assumes hardware Mesh Shaders, hardware DXR (`TraceRay`), or NVIDIA wave32 behavior.
   - Preserve wave64 compatibility and `atole-mh` Tier-0 routing.

3. **License & Attribution**
   - Verify license compatibility (GPL-3.0 for VODKA derivatives).
   - Record upstream repo, commit hash/tag, and local destination in `UPSTREAM.md`.
   - Credit the upstream author in the commit message and PR description.
