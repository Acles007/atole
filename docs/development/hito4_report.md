# Hito 4 Report — mesh-hybrid hot path on Tier-0 / no-DXR (Hito 4A update)

- **Branch:** `feat/hito4a-swapchain-descriptors` — Hito 4A + audit fixes committed in `5d761d3` and handoff docs in `10cc9c9`; **Hito 4B committed on top** (no push)
- **Base:** `main` @ `ece7426`; audited Hito 2–4 commit `18461f6` + handoff doc `da6c357`; Hito 4A baseline `5d761d3`/`10cc9c9`
- **Target:** AMD Vega 8 (GCN 5, wave64, MeshShader Tier-0, no hardware DXR, 32 GiB UMA), Windows 10, Agility SDK `1.620.2`
- **Date:** 2026-12-25
- **Previous baseline:** `18461f6` brought up the in-process `atole-core` + `atole-mh` bridge (Hito 4 `mesh-hybrid-rs v0.10.9` backport), reaching a headless draw loop with a deferred descriptor-table stub and no visual output.

## Objective (Hito 4A)

Continue Hito 4 bring-up: replace the headless present with a real DXGI swap chain, virtualize descriptor tables and placed views for native PSOs so draws keep their bindings, eliminate `MAP_INVALIDHEAP`, reduce/eliminate failed PSOs, and verify on the Vega 8 target with separate capture-off and capture passes.

## Hito 4B — DEVICE_HUNG isolation and fix (2026-12-25)

- **Branch/base:** `feat/hito4a-swapchain-descriptors` at `10cc9c9` (Hito 4A + audit handoff); Hito 4B changes are committed on top, no push.
- **Root cause (isolated by bisection):**
  - The title builds its descriptor tables in its own placement-heap memory by copying whole 32-byte descriptor slots itself, and creates some views in non-placement (PC heap) heaps whose 32-byte PC descriptor bytes it copies into those title-memory table slots. Hito 4A resolved `Set*RootDescriptorTable` against the title's PC heap slot range (empty for copied entries) and never bound static-table CBVs/SRVs promoted to host root descriptors (`promoted_cbvs`/`promoted_srvs`) or initialized host user-data root constants (`USER_PROMOTED_SRV_SHIFTS`, etc.).
  - The first draw using such a PSO (vertex/pixel shaders reading `b128`/`t128`/`b0 space0` from table slot 0: handles `0x100e5ff00`/`0x100e5eea0`) ran with unbound root parameters; the GPU never completed the submission (`queue_idle_wait_timed_out`, `0x887a0006` DEVICE_HUNG).
  - Bisection evidence: skipping all `DrawInstanced`, or skipping only draws whose PSO had promoted CBVs/SRVs, removed `queue_idle_wait_timed_out`/device removal in 25–30 s probes; binding promoted parameters to the internal zero buffer and zeroing host user data also removed the hang (`queue_idle_wait_timed_out = 0`, 4 draws, 3 presents in a 26 s trace).
- **Fix (`crates/atole-core/src/d3d12_host.rs`, `console_heap.rs`, `console_list.rs`):**
  - Per-descriptor host records (`HostRecord { kind, src_pc_cpu, aux_va, aux_size }`): view/CBV/sampler creation writes a 16-byte record header (magic, kind, record id) at the start of its title descriptor slot and registers the host descriptor handle and buffer VA/size. Views created in non-placement heaps (title CPU handle == PC CPU handle) also register a BLAKE3 hash of their 32-byte (16-byte sampler) PC descriptor bytes, so table entries later copied from them by the title's memory copies are recognized.
  - `CopyDescriptors`/`CopyDescriptorsSimple` hooks mirror record headers and registry entries; `record_for_table_entry()` resolves entries by record header, content hash, or direct-handle registry.
  - `Set*RootDescriptorTable` binds promoted table CBVs/SRVs from entry records: root CBV host VA; root SRV 16-byte-aligned VA with the 2-bit bias packed into `USER_PROMOTED_SRV_SHIFTS`; internal zero-buffer fallback when the record is missing, invalid, unaligned or shorter than `max_bytes`. Promoted space-2 SRV/UAV tables and sampler tables copy recorded descriptors into the internal dynamic ring (per-entry null fallback); planned `SLOT_TABLES` table lists materialize their recorded entries into the title PC heap slots.
  - Host user-data root constants (parameter 0) are zero-initialized when the host root signature is bound (`init_host_user_data`), then table user-data dwords and the packed shift dword are written on table binds.
- **Verification observed (final tree):**
  - `cargo build --release --workspace`: **PASS**; `cargo test --workspace`: **PASS** — 851 passed, 0 failed, 9 ignored (40 suites); `cargo clippy --workspace --all-targets -- -D warnings`: **PASS**; `scripts/verify-run.ps1 -Mode smoke`: **PASS**.
  - **Pass A** (capture-off, no debug/trace, 120 s): 0 `queue_idle_wait_timed_out`, 0 `device_removed_reason`, 0 `present_failed`, 0 `memory_watchdog_abort`; 5 compute PSO failures unchanged (`hr=0x80070057`, `GFX10_code_at_…:_a_descriptor_read_only_as_data_is_not_supported`); 75 newly translated compute shaders, 102,715 cache hits; still running at timeout.
  - **Trace probe** (26 s, warm cache): 4 frame schedules/waits, 4 `DrawInstanced` (vc=3), 3 presents, 0 `queue_idle_wait_timed_out`; promoted entries resolved from records: PSO B CBV `record=true` VA `0x31d17d000`, PSO C CBV `record=true` VA `0x31d17f000`, PSO C SRV `record=true` VA `0x31d17e000` bias 0, promoted table SRV recorded entry copied (1).
  - **Pass B** (`ATOLE_CAPTURE=1`, `--dump-frame-on-present 1,2,3,4`, 30 s): frames 1–3 presented and dumped (3840×2160 24-bit BMP) but **all black** (`nonblack_pct=0.00`, mean `0,0,0`); no `present_failed`/device removal.
- **Remaining gaps:** frames 2+ are still black (texture SRVs from placed views mostly log `result=null` from missing title-VA backing, and the title is still mostly precompiling compute PSOs); 5 compute shaders are refused by the translator (`a_descriptor_read_only_as_data_is_not_supported`); no `DispatchMesh`/mesh PSO observed yet; `ResourceDescriptorHeap` direct-indexed slots not bound through a table list are not materialized; descriptor record/registry maps are unbounded; all Hito 4A structural limits remain.

## Hito 4C — placed texture replay, title-memory shadows and RT-miss translator fallback (2026-12-25)

- **Branch/base:** `feat/hito4a-swapchain-descriptors` on top of the Hito 4B commit (hash recorded in `HANDOFF.md`; no push).
- **Root causes and fixes:**
  1. **Black-frame data gap:** host buffers created by `CreateResourceAtAddress` were never filled from title CPU memory, so root CBV/SRV, vertex/index buffers, CBV views and promoted buffer SRVs read zeros. Added a bounded title-memory upload shadow cache (`MAX_TITLE_SHADOW_BYTES=128 MiB`, `MAX_TITLE_SHADOW_ENTRIES=1024`, `MAX_TITLE_SHADOW_ENTRY_BYTES=32 MiB`, `MAX_TITLE_CBV_SHADOW_BYTES=64 KiB`), refreshed on every bind, wired into `set_root_va_core` (CBV/SRV; UAV never shadowed), `list_ia_set_vertex_buffers`/`list_ia_set_index_buffer` with range validation, `hook_create_constant_buffer_view`, and `buffer_view_record_aux` for promoted non-UAV buffer SRVs.
  2. **Placed texture views `result=null`:** views are created before their backing is registered and stayed null permanently. Added a bounded pending queue (256 entries, dedup by descriptor slot) with deferred replay on registration. Replay requires the exact resource base VA and a non-buffer resource: a range match replayed texture views over an unrelated buffer's allocation range and caused an invalid view creation / device removal (`0x887a0001`). Views whose address is never created through `CreateResourceAtAddress` (title virtual-memory textures) remain null; 4 null views observed.
  3. **Five rejected compute shaders (`a_descriptor_read_only_as_data_is_not_supported`):** all are `CS_TraceShadowRays*` variants reading a structure-view descriptor from `ResourceHeap` as data (software BVH walk). Under the no-DXR RT-miss policy (`sites::missed()`), `descriptor_data` now zeroes the destination SGPRs for `ResourceHeap` descriptor-data loads without descriptor use instead of refusing. Four of five now translate and cache; the `Full` variant (`dbdbf36298727135`) advances to a later refusal (`a_lane_mask_holding_lanes_elsewhere_read_as_data_is_not_supported` at `0xae80`).
- **Shader cache:** existing entries remain valid because the translator fallback only changes shaders that previously failed and were never cached; `TRANSLATOR_VERSION` is unchanged (see `docs/development/shader-cache.md`).
- **Diagnostics added (trace-only, bounded):** clear color in `op=clear_rtv`, viewport/scissor summary, `op=clear_dsv`, placed-view address/dim/fmt and pending log, first-dword title-shadow samples, root/VB/IB shadow logs, `texture_replayed` in the placed-view summary.
- **Verification (final tree):**
  - `cargo build --release --workspace`: **PASS**; `cargo test --workspace`: **PASS**; `cargo clippy --workspace --all-targets -- -D warnings`: **PASS**; `scripts/verify-run.ps1 -Mode smoke`: **PASS**.
  - Capture-off 60 s: **0** `device_removed_reason`, **0** `queue_idle_wait_timed_out`, **0** `present_failed`, **0** `memory_watchdog_abort`; 27 compute shaders translated, 102,837 cache hits; 1 PSO failure (`dbdbf36298727135`, lane-mask error); ~52,393 PSOs created; running until timeout.
  - Trace (10–30 s, capture-off): 7 presents, 6 `DrawInstanced` (vc=3), full 3840×2160 viewports/scissors, `clear_rtv` color `[0,0,0,0]`, 0 `clear_dsv`, presenter copies the same 3840×2160 resource the draws target; title-memory shadows copy non-zero data (full-screen vertex positions and constants) and root SRV/vertex shadow binds are traced; root SRV binds beyond four rotating 32 MiB offsets fall back to the zero-data host VA when the 128 MiB budget is exhausted; placed texture views over title virtual memory remain null. Unbinding the DSV in a temporary diagnostic run did not change the all-black result.
  - Visual Pass B (20 s, `--dump-frame-on-present 1,2,3,4`): frames 1–4 dumped (3840×2160 24-bit BMP), all `nonblack_pct=0.00`, mean `0,0,0`; 0 device removal/timeouts/present failures.
- **Remaining blockers:** frames are still black. The title is still in compute-PSO precompilation (~52k PSOs; ~27 new shaders per 60 s) and the early full-screen draws to the presented resource produce black. Suspected causes for the next step: (a) unbacked texture views over title virtual memory (never created as host resources via `CreateResourceAtAddress`); (b) root SRV shadow budget exhaustion across rotating ring offsets; (c) pixel-shader output/binding details beyond depth.
- **Not benchmarked:** no speed or median/p95/p99 claims.

## Hito 4A baseline (committed in `5d761d3`)

### 1. Real DXGI swap chain and presenter (`crates/atole-core/src/presenter.rs`, new)

- Console queue `Present` slot now lazily creates a real `IDXGISwapChain` (preferring `IDXGISwapChain3`) for the title HWND (or a fallback top-level window of this process): 3 buffers, 3840×2160, format 28 (`R8G8B8A8_UNORM`), `tearing=false`, sync interval 0.
- Copies the console presented plane into the current PC back buffer on a dedicated PC command list/fence, then calls `IDXGISwapChain::Present`; errors are logged once and never terminate the title.
- `--dump-frame-on-present N[,N…]` + `ATOLE_CAPTURE=1` diagnostic: readback copy into a READBACK buffer, 24-bit BMP under `captures/` for RGBA8/BGRA8 (raw otherwise) with `nonblack_pct`/`mean` stats. `captures/` is gitignored.
- DXGI/D3D12 are reached only through the dynamic `dxgi.dll` loader and the host COM objects; no static imports.

### 2. Minimal descriptor-table virtualization for native PSOs

- Console observer slots 70/71 (`CreatePlacedShaderResourceView`/`UnorderedAccessView`) and 61 (`CreateSamplerX`) are now materialized into host shader-visible view/sampler allocations, including placed-buffer shadow buffers refreshed from title memory.
- Internal host resources are created on first use (`native_internal_resources_ready`): shader-visible view heap (4096 slots), sampler heap (1024 slots), 8 MiB table-list arena and a 16 MiB zero buffer, plus the synthesized root signature plan.
- `SetGraphicsRootDescriptorTable`/`SetComputeRootDescriptorTable` for native PSOs are translated to the host root signature (`native_root_table` trace since the Hito 4 deferral; `console_root_table_deferred` no longer occurs). Root UAVs below slot 64 (declared as one-view descriptor tables in the synthesized root signature) bind a valid null one-view UAV descriptor table instead of calling `Set*RootUnorderedAccessView`.
- Added a BLAKE3-keyed synthesized root-signature blob cache, placement-heap validation using the real increment/bytes, zero-element buffer SRV/UAV null-view fallbacks, and `WriteToSubresource` uploads without conflicting `Map`/`Unmap`.
- Fixed the PC `D3D12_SHADER_RESOURCE_VIEW_DESC` layout for the internal table-list raw-buffer SRV (8-byte-union padding; `NumElements` in word 6), which previously caused `DXGI_ERROR_INVALID_CALL` device removal on initialization.

### 4. Independent audit fixes (same commit)

- Mapped-texture shadows: full 64-bit span validation (no 32-bit truncation), per-texture cap plus a 256 MiB aggregate budget, shared cached patched resource vtable per original vtable (no per-resource `Box::leak`) with a `Release` hook freeing shadow/state.
- Resource creation: `CreatePlacedResource` forwards to the original device unchanged (keeps placement/alias semantics); upload/UMA heap conversion now applies only to flag-free buffers/textures created in `COMMON`/`GENERIC_READ`; fallback textures wrap `Map` only for UMA conversions (`used_kind == "uma"`).
- Internal resources: COM guards release on all failure paths; descriptor-heap placement tail read range-checked; zero buffer sized to 16 MiB (translator slot reads address up to 16 MiB from it); `WriteToSubresource` PC return ABI fixed to `void`; `CreateSamplerX` CPU destination validated; aligned 8-byte view-desc stack wrappers for the 40-byte PC descriptor structs.
- Concurrency/lifetime: placed-buffer shadow refresh serialized; command arenas reset only when `wait_all_queues_idle()` confirms all wrapped queues idle; title-VA backing registry AddRefs on insert and returns an owning reference with an explicit release path; presenter fallback window can be spawned at most once (atomic guard).

### 3. Topology, wave-size and shader-cache handling

- Console pipeline topology types `19`/`32` (and unknown console-only values) map to triangle (`3`) for graphics PSOs; console IA topologies `6`/`17`/`18`/`19`/`20` map to triangle list (`4`), with command-list topology tracking mirroring the upstream `TopologyCache` consumer.
- `atole-shader-replace` reads the `PSV0` wave requirement and refuses wave32-only replacements on wave64-only hosts, keeping the translator's wave64 translation; refusal is logged once (`replace_refused_wave32`).
- Host shader-cache digest adds `wave32_replacements=refuse` for wave64-only hosts (and keeps `host_wave32_supported=true` only when supported). The translator version remains `atole-shader-v0.9.2+miss1+wave32cap1`; existing wave64-native entries miss once and re-translate safely (see `docs/development/shader-cache.md`).

## Hito 4A verification evidence (committed baseline, pre-Hito 4B fix)

| Check | Result |
|---|---|
| `cargo build --release --workspace` | **PASS** |
| `cargo test --workspace` | **PASS** — 848 passed, 0 failed, 9 ignored (40 suites) |
| `cargo clippy --workspace --all-targets -- -D warnings` | **PASS** |
| `scripts/verify-run.ps1 -Mode smoke` | **PASS** (`ATOLE_CAPTURE=0`, Agility `1.620.2`, `wave_lanes=64..64`, `highest_shader_model=0x67`, `no_dxr=true`, `wave64_native=true`) |
| `scripts/check-mesh-sync.ps1` | `mesh-hybrid` `v0.10.7` @ `ab75d3e` SYNCED (registered in `UPSTREAM.md`); `mesh-hybrid-rs` `refs/`/ported `v0.10.9` @ `52e6e77` — the local checkout reports newer `v0.10.10` @ `8e6ee29` (visual regression / ExecuteIndirect scratch / DEVICE_HUNG fixes), delta **not yet ported**; `refs/` untouched |
| `cargo fmt --all -- --check` | Workspace baseline is not rustfmt-clean (≈2,284 pre-existing hunks in ~110 files); new/edited lines of this diff were formatted selectively, and the new `presenter.rs` passes `rustfmt --check` (`mh_bridge.rs` keeps pre-existing import order intentionally) |
| **Audit re-verify probe (final tree)** — capture-off, no debug layer, no trace hooks, 120 s, warm cache (3,291 entries, 102,267 hits) | Real swap chain created (`3840×2160`, format 28, 3 buffers, `swapchain3=true`, `tearing=false`); 1 present `hr=0` at +6.8 s; 0 `MAP_INVALIDHEAP`, 0 `console_root_table_deferred`, `native_internal_resources_ready`; `queue_idle_wait_timed_out` at +12.6 s; 5 compute PSOs fail translation (`hr=0x80070057`, `GFX10_code_at_…:_a_descriptor_read_only_as_data_is_not_supported`, no usable replacement on this Vega 8 config); `memory_watchdog_abort` at +60.8 s (system commit ~28,998 MiB / limit 32,211 MiB); child exited `0x80000003` at 70.3 s (`timed_out=false`); 78 shaders translated, 0 replaced, 0 guarded | 
| **Pass A** — capture-off, no debug layer, no trace hooks, 120 s (audit baseline, pre-fix binary) | Real swap chain created (`3840×2160`, format 28, 3 buffers, `swapchain3=true`, `tearing=false`); 1 present `hr=0`; 51,691 PSOs (50,470 graphics + 1,221 compute); 0 failed PSOs at the point reached, 0 `root_sig_failed`, 0 `MAP_INVALIDHEAP`, 0 `console_root_table_deferred`, 0 zero-element view fallbacks; `native_internal_resources_ready`; after ~12.9 s `queue_idle_wait_timed_out`; at ~68.8 s `memory_watchdog_abort` (commit used 28,867 MiB / limit 32,211 MiB, process commit 16,886 MiB); child exited `0x80000003` at 80.6 s (`timed_out=false`); 2 shaders translated, 102,166 cache hits |
| **Trace diagnostic** — `ATOLE_TRACE_MESH_HOOKS=1`, capture-off, 60 s, warm cache | Title reaches real frame submission: 4 frame schedules/waits, 3 present attempts, 6 `execute_x` (8 executed lists), 6 `set_root_signature_host`, 4 `set_pipeline_state_detail`, **4 `draw_instanced` (vc=3, ic=1)**, 3 `clear_rtv`, 12 legacy barriers + texture/group barriers, 8 placed views and 8 `sampler_x` bound, 4 `native_root_table` slot-0 binds (`bindings=0`/`1`), 2 `mapped_texture_map`/`unmap`; **0 `DispatchMesh`/mesh PSO operations**; `queue_idle_wait_timed_out` at ~12.6 s, `memory_watchdog_abort` at ~44.5 s, exit `0x80000003` at 61.6 s (trace logs are per-stage rate-limited, so hook counts are lower bounds) |
| **Pass B** — `ATOLE_CAPTURE=1`, `--dump-frame-on-present 1,2,3,10,30`, 120 s | Frame 1 BMP `captures/frame-1-1798174603475.bmp` 3840×2160 24-bit: `nonblack_pct=0.00`, `mean=0.00,0.00,0.00`; frame 2 BMP `captures/frame-2-1798174607704.bmp`: also 0.00 % / all pixels zero (independently checked); frames 3/10/30 not reached: `queue_idle_wait_timed_out` (+13.4 s), `memory_watchdog_abort` (+14.1 s), `frame_dump_readback_failed hr=0x8007000e bytes=33177600`, `present_failed hr=0x887a0005 frame=3`, `device_removed_reason hr=0x887a0006` (`DEVICE_HUNG`) at +15.2 s; 0 failed PSOs before removal (2 `root_sig_failed` after), 0 `MAP_INVALIDHEAP`; exit `0x80000003` at 25.5 s |
| Cold-cache probes (previous binaries, same session) | Two 120 s capture-off/capture probes showed 1 real present, no device removal and 0 failures while the title was still in compute-PSO precompile (10 / 116 new compute shaders translated); as the shader cache warmed (~102k hits) the title advanced to actual draw-frame submission and the `DEVICE_HUNG` above reproduced in three consecutive runs (clean, trace, capture) |

### Hito 4A interpretation (superseded by Hito 4B above)

- The real swap chain, placed-view/sampler virtualization, descriptor-table translation and topology fixes work up to the point where the title submits its first real draw frames (`DrawInstanced` vc=3). `MAP_INVALIDHEAP` and the deferred-table stubs are gone; the final-tree 120 s probe shows 0 `MAP_INVALIDHEAP`, 0 `console_root_table_deferred` and 5 compute PSOs failing translation at the tail (`GFX10_code_at_…:_a_descriptor_read_only_as_data_is_not_supported`, guarded/no usable replacement on this Vega 8 config), so PSO creation is not 100 % clean.
- The current blocker is a **GPU hang (`0x887a0006`, DEVICE_HUNG) on the first real draw-frame submission** (frames 2–3; the trace shows only 3-vertex `DrawInstanced` calls, `bindings=0/1` root-table binds and legacy-barrier translation). It is reproducible with a warm shader cache, leads to `queue_idle_wait_timed_out`, and under memory pressure the UMA watchdog refuses further commits (`memory_watchdog_abort`, process commit ~16.9 GiB, system commit ~28.9–29.0 GiB) and the title exits via `0x80000003`.
- No mesh PSO or `DispatchMesh` has been observed yet, so the Tier-0 mesh emulation path is still untested at runtime.

## Performance and visual evidence

- **Capture-off timings:** not reported. The title does not reach a stable frame loop (hang at frame 2–3), so median/p95/p99 frame-time deltas do not exist to report honestly.
- **Visual:** not validated. Only black frames (0.00 % non-black, all zero bytes) were captured for frames 1 and 2; no geometry or NaN/missing-geometry comparison is claimed.
- No FPS or speedup claim is made.

## Limitations / untested hardware

- Only the local Vega 8 / Agility `1.620.2` machine was exercised.
- Pagefile is below the vendor-recommended size (reported as warning; unchanged).
- The title process commit reaches ~16.9 GiB and system commit ~28.9 GiB near the hang, with the watchdog limit at 32,211 MiB; system memory pressure coexists with the `DEVICE_HUNG` and its causal direction is not isolated yet.
- Trace hook logging is rate-limited per stage, so trace counts under-report total calls.
- `refs/` is untouched; `logs/`, `captures/`, `target/` and runtime caches remain gitignored. Changes are committed atomically and signed on `feat/hito4a-swapchain-descriptors`; no push was made.
- Known structural limits left for follow-up work: the 16 MiB zero buffer backs the translator's pseudo-root buffers with zeros (not real per-slot memory), placed-buffer views refresh UPLOAD-heap snapshots from title memory rather than tracking real GPU writes/UAV stores, the title-VA registry only looks up the predecessor entry and is never pruned, mapped-texture subresource `> 0` aliases subresource 0, and the `pso_root_bindings`/root-signature caches are unbounded.

## Next atomic task

1. Explain and fix the black frames: resolve placed texture views over title virtual memory that never get a host resource via `CreateResourceAtAddress`, and avoid the root SRV shadow budget exhausting after four rotating ring offsets (bounded eviction/refresh strategy); verify with trace first-dword samples and Pass B BMPs.
2. Finish the remaining `CS_TraceShadowRays Full` rejection (`a_lane_mask_holding_lanes_elsewhere_read_as_data_is_not_supported`) in `atole-shader`, then continue the title's compute-PSO precompile (warm cache between runs) until real rendering passes and a mesh PSO/`DispatchMesh` appear.
3. Once non-black frames present, record capture-off median/p95/p99 and matched visual evidence, and port the `mesh-hybrid-rs v0.10.10` delta in a separate atomic change.
