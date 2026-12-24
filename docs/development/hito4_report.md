# Hito 4 Report — mesh-hybrid hot path on Tier-0 / no-DXR

- **Branch:** `feat/hito5-playable-vega8` (Hito 2–4 changes in one working tree; audited and committed as one atomic signed handoff commit, see `HANDOFF.md`)
- **Base:** `main` @ `ece7426` (Hito 2 + Hito 3 + Hito 4 in the same pending commit)
- **Target:** AMD Vega 8 (GCN 5, wave64, MeshShader Tier-0, no hardware DXR, 32 GiB UMA), Windows 10, Agility SDK `1.620.2`
- **Date:** 2026-12-24

## Objective

Backport `mesh-hybrid-rs v0.10.9` into `crates/atole-mh`, wire `atole-core` in-process (no external `d3d12.dll` proxy) to `atole-mh` for mesh PSOs / `DispatchMesh` / `ExecuteIndirect`, then verify on the target title and record performance/visual evidence.

## What was implemented

### 1. Upstream v0.10.9 backport (`crates/atole-mh`)

- Ported the full `v0.10.9` delta into `mh-dxil` and `mh-emu` (`ps_sanitize.rs`, `convert_ms.rs`, `dxbc.rs`, `lib.rs`, `cache.rs`, `engine.rs`, `logic.rs`, `root_sig.rs`, `topo_cache.rs`, `track.rs`).
- Kept the local `policy.rs` facade.
- Added local regression tests for scratch-ring reuse across 32 draws with variable counts and for disjoint per-command-list scratch windows.
- `mesh-hybrid` C++ proxy was not copied; binary contracts remain ABI 11 / MHMI v1 / MHPL v1 / `pso_cache` v2.

### 2. Direct in-process bridge (`atole-core`)

- Added `mh_bridge.rs`, `console_list.rs`, `console_queue.rs`, `console_heap.rs` and wired them into `d3d12_host.rs`.
- No external DLL proxy: all `atole-shader`/`atole-mh` calls are direct Rust calls from the host device/queue/list objects.
- Preserved `#![forbid(unsafe_code)]` in `mh-abi`/`mh-dxil`; no forbidden static imports.
- Kept the UMA plan in `mesh.rs`: 32 scratch-ring slots (339 MiB), 32 MiB upload ring, 64 MiB `TopologyCache`, 435 MiB total (<512 MiB cap).
- Kept deferred `TopologyCache` retirement (`last_used_fence` / `topo_fence`) and graphics-only dirty tracking on Tier-0 cache hits.

### 3. Console D3D12/ABI bring-up fixes (needed to reach resource creation)

- Extended the private device vtable to all 160 console slots with a fail-closed logging stub for unknown hooks.
- Added console hooks/handling for:
  - `GetResourceAllocationInfo` (console `(out, this, visible_node_mask, count, descs)` ABI → PC `(this, sret, count, 0, descs)`, console resource flags masked).
  - `CreateCommittedResource3` (slot 127; sanitized resource flags, console heap flags masked, enhanced-barrier layout mapped to legacy initial state).
  - `CreateCommittedResourceX` (slot 76; sanitized flags).
  - `CreateResourceAtAddress` (slot 133; host-backed committed resource + title-VA backing registry).
  - Console descriptor heap wrapper (return-by-value CPU/GPU descriptor handles, placement-address CPU base, placement→PC CPU handle translation on view/copy methods).
  - Console queues (38-slot wrapper) and command lists (160-slot console COM object with newer/older layout tables).
  - Console-only slots 61 (`CreateSamplerX`), 62 (`CreateComputePipelineStateX`), 70/71 (`CreatePlacedShaderResourceView`/`UAV`) with logged fallbacks (not yet translated to host views).
- Extended XMem placeholder handling (`MEM_RESERVE_PLACEHOLDER` / `MEM_REPLACE_PLACEHOLDER`, `XMemMapPhysicalPages` split/commit).
- Thread TLS notifications for title threads (`loader/threads.rs`): `DLL_THREAD_ATTACH`/`DETACH` callbacks run for every title image on new threads (fixes the saved-RIP crash in a worker thread TLS object).
- Audio bring-up HLE for `acphal.dll`/`xapu`: real `SHAPE_CONTEXTS` allocation (350 XMA contexts observed), mapped 32-bit APU addresses, `AcpHalCreate` channel vtable with connect/submit/disconnect/pop-message semantics and APU heap idempotency.
- Console command recording for native draws:
  - enhanced-barrier groups are translated to legacy transitions/UAV barriers (the host advertises no enhanced barriers);
  - root/vertex/index title GPU VAs are translated to host resource GPU VAs, with CBV shadow buffers for non-256-aligned title addresses;
  - native PSOs announce their host-combined root signature and a per-PSO mapping from title root descriptor/constant parameters to the host parameters; `SetGraphicsRootSignature`, root constants and root CBV/SRV/UAV calls are remapped accordingly;
  - descriptor CPU handles are translated for `OMSetRenderTargets` and clear-view calls; heap GPU-start queries are skipped on non-shader-visible heaps;
  - descriptor-table bindings are deferred for native PSOs (fail-closed log) until list-buffer/promoted-table virtualization is implemented.
- Headless frame pacing (`WaitFrame` with non-zero timeout) waits for all wrapped host queues to drain through a shared PC fence, so command lists can be reset/reused without debug-layer `COMMAND_LIST_SYNC` errors.
- Host shader cache key now encodes host wave-32 retry capability (`host_wave32_supported`) only when true; wave64-native keys (target Vega 8) stay byte-identical. `larp_shader::emit::EffectiveSettings` also carries the flag.

## Verification observed

| Check | Result |
|---|---|
| `cargo test --workspace` | **PASS** — 827 passed, 0 failed, 9 ignored (40 suites) |
| `cargo clippy --workspace --all-targets -- -D warnings` | **PASS** |
| `scripts/check-mesh-sync.ps1` | **PASS** — `mesh-hybrid-rs` `v0.10.9` (SYNCED), `mesh-hybrid` `v0.10.6` (SYNCED), ABI 11 |
| Real-title boot probe (`ATOLE_CAPTURE=0`, `MESH_HYBRID_CAPTURE=0`, `ATOLE_TRACE_MESH_HOOKS=1`) | **Runs a headless frame loop without fatal crash** — 100 s probe: 50,962 PSOs created, 30 presents, 29 `DrawInstanced`, 147 translated legacy barriers, 4 failed PSOs; no `DeviceRemoved`, no `0x87d`, no `DispatchMesh` yet |
| `cargo build --release --workspace`, `scripts/verify-run.ps1` smoke/bench | `verify-run.ps1 -Mode smoke` PASS; release build not re-run in the auditor session |
| `atole-cli --validate-dxil` (Hito 3 evidence, unchanged) | **PASS** |

No median/p95/p99 or visual comparison numbers are reported because no real captured frame or mesh dispatch exists yet. The presents are headless no-ops.

## Real-title bring-up state and blocker

Using the local target title with `--boot-probe --timeout-secs 100..240` and `ATOLE_TRACE_MESH_HOOKS=1`, the process reaches:

1. Agility `1.620.2` host device (`vendor=0x1002`, `device=0x15e7`, FL `0xc100`, SM `0x67`, wave 64..64, RT tier 0, mesh tier 0).
2. Queue creation and 625 console command-list wrappers; audio (`acphal`/`xapu`) initialization completes.
3. XMem placeholder reservation / physical page mapping.
4. Console descriptor heaps (including one placement-backed view heap) and per-view descriptor creation; the 3840×2160 render targets and additional textures are created and bound.
5. Title root signatures (51 observed in the final run) and ~51k graphics/compute PSOs; the title enters a headless frame loop: 30 presents and 29 `DrawInstanced` calls in the final 100 s probe (45 presents/44 draws in a 150 s probe), with legacy-barrier translation active and no fatal exception or device removal after the queue-fence wait and table-bind deferral.

The 240 s probe remained alive until timeout (no `DeviceRemoved`, no fatal `0x87d`/access violation), but still only produced 26 presents and was translating additional compute shaders/PSOs when killed. No mesh PSO (`AS`/`MS` stream) or `DispatchMesh` has been observed yet, so there is still no visual output.

### Remaining gaps in the console D3D12 path

- Descriptor tables for native PSOs are deferred (`console_root_table_deferred` once): console placed views/UAV/samplers (slots 70/71/61) still are logged no-ops, list buffers/promoted descriptor tables are not materialized, and the title's descriptor handles are not mirrored into host heaps for table bindings. Draws using descriptor tables therefore miss those bindings.
- `Map` on the two affected DEFAULT-heap resources logs D3D12 `MAP_INVALIDHEAP` errors (2 occurrences); CPU visibility / resource wrappers are not implemented (`ID3D12Resource`/`ID3D12Heap` console wrappers pending).
- Two compute PSOs fail with `CreateComputeShader: wave lane count 32, device min 64` (wave32-only compute shaders not lowered for the wave64 host; the shader-cache retry needs a compatible lowering).
- Four graphics PSOs fail with `Invalid primitive topology type` from console stream subobject type 14 value `19` (console-only topology encoding not yet mapped).
- Memory: title process commit is ~14.8 GiB and system commit reaches the trim band (~25.1 GiB; limit 28,672 MiB), producing trim warnings only; the 6.2 GiB contiguous `XMemMapPhysicalPages` commit is the largest avoidable block (lazy commit would help).
- No visual capture or frame timing: presents are headless no-ops, `ATOLE_CAPTURE=0` throughout, and the title still spends most of each run precompiling PSOs/shader variants.

## Performance and visual evidence

- **Capture-off timing:** Not available. Although the title runs a headless present/draw loop, there is no presentable frame or mesh dispatch yet, so no median, p95, or p99 frame-time deltas exist to report honestly.
- **Visual verification:** Not applicable yet (no captured output); no FPS claim is made.
- Any earlier Hito 3 synthetic validation numbers remain as documented in `HANDOFF.md` history; they do not substitute for real-title rendering.

## Limitations / untested hardware

- Only the local Vega 8 / Agility `1.620.2` machine was exercised.
- The local pagefile is below the recommended size for this workload; it was left unchanged and reported as an environment warning only.
- `refs/` is unchanged; `runtime/`, `target/`, `logs/`, `cache/`, and generated `.dxil` remain gitignored.
- No push was made; the audited Hito 3 + Hito 4 edits are committed together in the atomic signed handoff commit documented in `HANDOFF.md`.
- Auditor session also verified a 60 s capture-off probe **without** `ATOLE_D3D12_DEBUG`: 50,968 PSOs, the same 4 known failed PSOs, no fatal exception. This required fixing `GetResourceAllocationInfo` fallback when the PC runtime rejects console flags for a format (e.g. format 86 `B5G5R5A1_UNORM` with RT/UAV flags), which previously forced title fallback to an unimplemented console device slot and an `int3`. Other audit fixes (root-signature lifetime, refcount underflow guards, command-list binding reset, queue-idle references, VEH writability) are listed in `HANDOFF.md`.

## Next atomic task

Continue the Hito 4 real-title bring-up from the active headless draw loop:
1. Implement native-PSO descriptor-table virtualization: materialize console placed SRV/UAV/sampler views, host descriptor table/list buffers, and map `SetGraphicsRootDescriptorTable` to the synthesized host root signature (replace the deferred no-op).
2. Resolve `MAP_INVALIDHEAP` (CPU-visible wrappers/shadow for DEFAULT-heap buffer maps) and sanitize/remap console topology bucket value `19`; handle the wave32-only compute shaders.
3. Run a longer capture-off probe until a mesh PSO/`DispatchMesh` and a real visual capture exist, then record median/p95/p99 and matched visual evidence.
