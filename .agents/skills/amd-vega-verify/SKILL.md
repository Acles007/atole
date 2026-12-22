---
name: amd-vega-verify
description: Run build, unit tests, capture-off performance checks, and separate visual checks tailored for AMD Vega 8 (Tier-0, No-DXR, 32 GB UMA).
---

# Skill: amd-vega-verify

Use this skill before claiming any graphics, shader, memory, or mesh-emulation change works on the target laptop.

## Checklist

1. **Unit & ABI checks**
   - Run `cargo test --workspace`.
   - Ensure zero forbidden static imports or missing Agility SDK exports.

2. **Memory & Guardrails**
   - Verify memory watchdog thresholds in `crates/atole-amd-fallback` remain enabled (32 GB UMA protection).
   - Confirm `ATOLE_SKIP_SHADOW_MESH=far` and AMD guarded shader flags are respected.

3. **Two-pass runtime verification**
   - **Pass A (Timing only):** Run with `ATOLE_CAPTURE=0` and overlays disabled. Record median, p95, and p99 frame/dispatch timings.
   - **Pass B (Visual only):** Run separately to capture matched control vs. candidate frames and inspect for missing geometry, black frames, or NaN artifacts.
   - Never treat a speedup with broken rendering as a pass.

4. **Report**
   - Output concise evidence table + explicit list of untested hardware/paths.
