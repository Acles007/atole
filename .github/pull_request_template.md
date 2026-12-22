## Problem

Describe the concrete failure, bottleneck, or milestone addressed by this PR. Use "the game" or "the title" in public prose and never paste private paths.

## Changes

- [ ] `crates/atole-core`: ...
- [ ] `crates/atole-mh`: ...
- [ ] `crates/atole-amd-fallback`: ...
- [ ] `shaders/replace`: ...

## Verification

### Automated Checks
- `cargo test --workspace`: PASS / FAIL
- `cargo build --release --workspace`: PASS / FAIL

### Runtime / Performance (`ATOLE_CAPTURE=0`)
- Hardware tested: (e.g., Ryzen 7 7730U / Vega 8 / 32 GB RAM / Win10 + Agility SDK 1.620.2)
- Untested hardware / limitations:
- Timing comparison (control vs. candidate, median + p95/p99):

### Separate Visual Check
- Matched control vs. candidate frames inspected: Yes / No
- Shader cache impact (`docs/development/shader-cache.md`): None / Recompile required

## Upstream Attribution

List any upstream repos or commits referenced (and confirm `UPSTREAM.md` was updated).

## AI Disclosure

- **Implementation:** `<Harness> / <Exact Model ID>` (or `None — human only`)
- **Review:** `<Harness> / <Exact Model ID>` (or `None`)
