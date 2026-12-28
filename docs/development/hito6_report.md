# Hito 6 Report — DirectStorage pager, BCPack, real resolution, DispatchMesh (world pipeline reached, in-game entry interrupted)

- **Branch:** `feat/hito6-dstorage-pager-and-dispatchmesh` (created from `d65a289`; **no commits/pushes**, all changes uncommitted for audit)
- **Base:** `d65a289` (`fix/startup-432mb-race-and-black-flicker`)
- **Target:** AMD Radeon Vega 8 iGPU (GCN 5, wave64, MeshShader Tier-0, no hardware DXR, 32 GiB UMA), Windows 10, Agility SDK `1.620.2`, pagefile 24 GiB (≥ 20 GiB)
- **Date:** 2026-12-26 | Harness: OpenCode (`deepseek-v4.1-flash`) + Antigravity (`Gemini Neon (Medium)`)
- **Status:** **Gate 1 and Gate 3 met; Gates 2 and 4 not met.** (2026-12-27 update: the title now leaves `state=13`, creates its render phases and runs `ingame_tick`, but `DispatchMesh` is still 0 and a new D3D12 device removal stops the in-game entry; see the latest section.) (2026-12-26 later update: the first-boot wizard now completes reproducibly to `state=13 → 0`; the next load triggers a D3D12 device removal `DXGI_ERROR_INVALID_CALL`, see the latest section below.) `speech` and `xgamesave` are now ported from `refs/vodka`, eliminating all remaining `xgameruntime_query ... implemented=false` warnings. We confirmed the `state=13` screen after the intro video is an **interactive 3-page first-boot setup wizard** (not a deadlocked loader), and verified **7/7 consecutive non-black frames** (`2198..2204`) on Page 1 with zero flicker when `ATOLE_TRACE_TITLE=0`. However, stepping through the wizard (`A #1..#3`) transitions into a solid gray (`63,63,63`) then black (`0,0,0`) screen without yet exiting `state=13` into `frame_render_phases_create` / `DispatchMesh > 0`.

## Gate checklist

| Gate | Status | Evidence |
| :--- | :--- | :--- |
| 1. DirectStorage pager: 0 `dstorage_unsupported`, pass title RVA `0x4ffd879` after sending (A) | **Met** | Console allocation footprint wired into `GetResourceAllocationInfo` (slot 25), `GetResourceAllocationInfo2` (slot 108), title allocator reservations and `CreateResourceAtAddress` lazy-commit/backing sizes; `0x4ffd879` `int3` no longer occurs. Observed: 19,032 DStorage requests, `failed=0`, `zlib_short=0`, `page_destination=0x1d7` (627 requests), `bcpack=0x5b` (126), `pending=0`; 576 page writes (43.9 MB), `CopyMemoryX` and `CopyPageMappingsBatchX` (49 calls, `mapped=1017`, `ok=true`). No `dstorage_unsupported`. |
| 2. `DispatchMesh > 0` real via `mh-emu`, 0 `DEVICE_HUNG`, 0 `pso_failed` | **Not met** | Title creates 2,930 mesh PSOs via `mh-emu` (57,823 PSOs total, 0 `pso_failed`, 0 `device_removed`). World is not reached (`render_phases_create`/`ingame_tick` never execute, `draw_summary ... dispatch_mesh=0`). |
| 3. Main RTs at real scaled resolution (`--preset vega8-playable`) | **Met** | `resolution_apply request=1280x720`, 1280×720 render targets and swapchain, 853×480 targets for the 540p case. |
| 4. Visual pass (`nonblack_pct > 0%` in world) + timed capture-off run | **Not met** | First-boot setup wizard Page 1 verified non-black with 0 flicker across 7 consecutive frames (`2198..2204`, `nonblack_pct=99.60`, `mean=35.79,35.79,47.49`) when `ATOLE_TRACE_TITLE=0`. No world/3D frame captured yet. Capture-off runs remain stable (30 fps cap: med 33.33 ms, p95 33.74 ms, p99 34.10 ms, prep 0.14–0.16 ms; 0 `device_removed_reason`, 0 `queue_idle_wait_timed_out`). |

## What was implemented and verified

- **Allocation footprint (resolves `0x4ffd879`)** (`hle/xg.rs`, `d3d12_host.rs`): `xg::allocation_footprint`/`place_allocations` wired into slots 25/108, title allocator reservations and `CreateResourceAtAddress` lazy-commit/backing sizes.
- **Copy memory / page mappings** (`console_list.rs`, `console_queue.rs`, `hle/xmem.rs`): real `CopyMemoryX` and `CopyPageMappingsBatchX` (slots 29/31) over XMem physical-page views.
- **Frame performance** (`memory.rs`, `presenter.rs`): fast per-page `K32QueryWorkingSetEx` + `ReadProcessMemory` check (`fast_range_readable`), non-blocking `queues_currently_idle()` check in `Present` (p95 180 ms → 33.7 ms at 30 fps cap).
- **HLE: XStore** (`hle/xstore.rs`, 7 tests): offline `XStore` ported from VODKA (`larp-hle/src/modules/xstore.rs`), registered in `QueryApiImpl`.
- **HLE: XApu Opus decoder** (`hle/apu.rs`, 6 tests; `opus-pure` 0.2.7): full `xapu.dll` port from VODKA with real Opus decoding.
- **HLE: Speech** (`hle/speech.rs`, new; 2 tests; registered in `hle/xgameruntime.rs`): accessibility speech synthesis port from VODKA (`3e241977-...` / `d722b373-...`) returning a valid 44-byte silent 16 kHz mono PCM WAVE stream.
- **HLE: XGameSave** (`hle/xgamesave.rs`, `hle/xgamesave/{layout,order}.rs`, new; 3 tests; `storage::saves_root()` added; registered in `hle/xgameruntime.rs`): offline atomic versioned save containers port from VODKA (`704c3f58-...` / `1bfff3af-...`) with bounded diagnostics (`xgamesave_init`, `xgamesave_enum`, `xgamesave_read`, `xgamesave_submit`).
- **Diagnostics (env-gated, off by default):**
  - `title_probe.rs`: added `ATOLE_TRACE_TITLE=state` mode (read-only state polling + cold entry probes `loading_step_check`/`loading_step_done`/`render_phases_create`/`ingame_tick`, avoiding hot pager/video detours).
  - `presenter.rs`: `stage=frame_dump` now logs `planes={planes} resource=0x{addr:x}` to verify single- vs multi-plane `PresentX`.
  - `api_stats.rs` (`ATOLE_API_STATS=1`), `hle/dstorage.rs` (`dstorage_progress`), `hle/events.rs` (`ATOLE_DUMP_THREADS_AT_SECS`), `resolution.rs` (caller RVA), `hle/xasync.rs` (bounded begin/complete trace).

## New findings this session (wizard / black-frame isolation)

1. **Zero missing `xgameruntime` areas:** With `speech` and `xgamesave` wired into `QueryApiImpl`, boot logs show **0** `xgameruntime_query ... implemented=false` warnings. `xgamesave_init` (`hr=0x00000000`), `xgamesave_enum kind=info` (×2, `count=0`) and `xgamesave_enum kind=containers` (`count=0`) succeed cleanly.
2. **`state=13` is an interactive 3-page first-boot setup wizard, not a deadlocked loader:**
   - Earlier non-black captures show the start screen (`frame=1300`: profile selector `Y` / `A`, `mean=32.33,32.33,44.30`), followed after `A` at 50 s by the intro Bink video (~51–70 s, currently black because placed-texture shadow does not refresh Bink planes), followed at ~70 s by Page 1 of a 3-page first-boot navigation setup wizard (`frame=2200`: 3 dots `• ◦ ◦`, `CONTINUAR (A)`, `mean=35.79,35.79,47.49`).
   - Clean capture (`ATOLE_TRACE_TITLE=0`, `A` stopping at 50 s): **7/7 consecutive frames (`2198..2204`)** rendered Page 1 with `nonblack_pct=99.60`, `mean=35.79,35.79,47.49` (0 flicker).
   - Every `A` press after 70 s triggers a UI Opus click sound (`apu_odd stream=0 count=2..6`) ~280 ms later; `DOWN` triggers a UI move sound ~121 ms later.
3. **Unexplained intermittent black (`0,0,0`) and post-`A #3` solid gray (`63,63,63`):**
   - `planes=1` and the exact same `resource` pointer are presented on every dumped frame (`2220..3500`), ruling out multi-plane `PresentX` or alternating swapchain source pointers.
   - Full `ATOLE_TRACE_TITLE=1` detours consistently produced black `frame=2200` (`0.00%`); `ATOLE_TRACE_TITLE=0` / `state` still showed intermittent `0.00%` on `frame=2180` / `2220` (~0.3–1.0 s apart from the `99.60%` `2198..2204` capture).
   - In **two independent clean runs** (`ATOLE_TRACE_TITLE=0` and `ATOLE_TRACE_TITLE=state`), the **3rd `A` press** (`A #3` on the wizard) reproducibly transitioned the output to **100.00% solid gray `63,63,63`** for ~5–7 s (`frame=2920, 3050` in run 1; `frame=2760` in run 2), then back to `0,0,0` (`frame=3150` / `2940`), while `draw_indexed` continued climbing steadily (`+3,466` per ~5.2 s) and `state=13`, `step=1`, `done_flag=0` never changed (`render_phases_create`/`ingame_tick`/`dispatch_mesh` remained 0).

## Verification

- `cargo test --workspace`: **789 passed, 0 failed, 9 ignored** (`atole-core`: 355 unit tests).
- `cargo clippy --workspace --all-targets -- -D warnings`: **PASS**.
- `cargo build --release --workspace`: **PASS**.
- `scripts/verify-run.ps1 -Mode smoke`: **PASS** (exit 0).
- Clean 110 s capture-off run (`ATOLE_CAPTURE=0`, `ATOLE_TRACE_TITLE=1`, `--preset vega8-playable --res 720p`): 0 `device_removed_reason`, 0 `queue_idle_wait_timed_out`, 0 `pso_failed`, med 33.33 / p95 33.74 / p99 34.10 ms.
- Clean 100 s visual capture (`ATOLE_CAPTURE=1`, `ATOLE_TRACE_TITLE=0`, `A` stopping at 50 s): frames `2198..2204` all `nonblack_pct=99.60`, `mean=35.79,35.79,47.49` (0 flicker).
- Clean 145 s walkthrough (`ATOLE_CAPTURE=1`, `ATOLE_TRACE_TITLE=state`, `A/DOWN/START`): `planes=1` single source resource across all frames; `A #3` → solid `63,63,63` → `0,0,0`, still `state=13`.

## Next steps

1. **Investigate why `frame=2180/2220` intermittently dumps `0,0,0` vs `99.60%` and why `A #3` renders solid `63,63,63` then `0,0,0`** (single-plane, single-resource `PresentX` ruled out; suspect either title-side UI/video shader/constant buffer, `console_placed_view_shadow_capped` / `ps_barycentrics_fallback`, or `ClearRenderTargetView` / render-target write timing before `PresentX`).
2. **Exit `state=13` into the world** (`render_phases_create` / `ingame_tick` > 0) and close Gates 2 (`mesh_dispatch_emulated`/`mesh_indirect_emulated` > 0) and 4 (3D world capture + timed capture-off run).
3. Remaining HLE gaps: `chad.dll` DSP stubs (`XDspConnectWithMaximumStreamLimit` called, no activate/submit yet); placed-texture shadow refresh for Bink planes.

## AI Disclosure

Porting of `speech` and `xgamesave`, `ATOLE_TRACE_TITLE=state` mode, `frame_dump` plane diagnostics, walkthrough captures, and report updates performed by `Gemini Neon (Medium)` via Antigravity on top of the prior Hito 6 WIP by `deepseek-v4.1-flash` via OpenCode.


## Latest update (2026-12-26, OpenCode `deepseek-v4.1-flash`)

- **First-boot wizard completes (`state=13 → 0`).** The AVISOS LEGALES menu starts with focus on «Copyright»: `DOWN`, `DOWN`, `A` opens TÉRMINOS LEGALES; there the required sequence is `A` (Privacidad), `DOWN`, `A` (Términos), `DOWN`, `A` (Confirmar). Verified with screenshots: `state 13→0` at `frame=3324`; `frame=3400/3500` show the plain dark transition screen (`mean=32,32,44`).
- **Root cause of the `0x5661a0000` access violation fixed (`hle/xmem.rs`).** `XMemMapPhysicalPages` checked only the first page's `MEM_COMMIT` and returned early; a later `n=4` mapping from `0x566180000` left pages `0x5661a0000..` in `MEM_RESERVE`, so title decompression faulted on write. It now requires the first MBI region to cover the whole range and commits missing tail pages in place. Regression test `map_physical_pages_commits_tail_when_prefix_is_already_committed` added (`cargo test --workspace`: 0 failed).
- **Shadow budgets no longer thrash.** Bounded caps raised in `d3d12_host.rs` (title shadows 2 GiB / 131 072 entries; placed buffer shadows 512 MiB / 131 072; placed texture shadows 512 MiB / 2048; pending placed texture views 1024); logs show `shadow_retired=0` and stable `shadow_live ≈ 0.9 GiB`.
- **Lifecycle HLE ported** (`hle/lifecycle.rs`, registered in `hle/{mod.rs,registry.rs}`): `RegisterAppStateChangeNotification` / `UnregisterAppStateChangeNotification` from VODKA v0.9.2.
- **Removed** the pending placed-texture replay hook from `Presenter` (it created D3D12 descriptors on the presenting thread and matched the two reported system freezes).
- **Current blocker — D3D12 device removal after `state=13 → 0`.** Pressing `A` to start the world load causes `stage=present_failed hr=0x887a0005 frame=3537`; `device_removed_reason hr=0x887a0001` (`DXGI_ERROR_INVALID_CALL`); D3D12 emits `"D3D12: Removing Device."`; subsequent resource creations return `0x887A0005`. In the captured boot-probe window: PSOs `57826/57827` created with no `pso_failed`; four placed texture SRVs (`256×256`, `mips=7`, formats `80/71`, `flags=0`, addresses `0xd54040000..`) transition from null to bound about 0.3 s before the failure; then a burst of null `fmt=10` views and `console_placed_texture_view_pending_capped cap=1024`. Next step: isolate the malformed D3D12 call / resource binding in this loading phase (DRED or targeted logging) and close Gates 2/4.
- **No `mesh-hybrid-rs` regression observed:** 212 shaders translated, 57 827 graphics PSOs created, 0 `pso_failed`; `scripts/check-mesh-sync.ps1` remains SYNCED. Local diagnostics for the mesh-hybrid team are kept in the gitignored logs directory.
- **Transient driver crash:** one run aborted at 25 s with `0xc0000409` in `amdxc64.dll` during the initial PSO creation burst; not reproduced afterwards.

## AI Disclosure

Latest update (XMem partial-map fix + test, shadow budget changes, lifecycle port, wizard navigation captures, report/HANDOFF updates) by `DeepSeek V4.1 Flash` via OpenCode.


## Latest update (2026-12-27, OpenCode `deepseek-v4.1-flash`)

- **Status:** Gates 1 and 3 remain met. The title now leaves the first-boot wizard (`state=13 → 0`), creates its render phases (`render_phases_create` enter/exit), and executes `ingame_tick` in state 0. Gates 2 and 4 remain open: `DispatchMesh` is still 0 (no `dispatch_mesh_summary`) and a new D3D12 device removal (`DXGI_ERROR_INVALID_CALL`) interrupts the in-game entry at ~182 s (frame ~4290).
- **Tiled-texture `GetGPUVirtualAddress` and pager-range fix (`d3d12_host.rs`):** the deterministic access violation at title RVA `0x4fd2919` in the pager range helpers came from a streamed tiled texture in GPU window B whose `GetGPUVirtualAddress` returned 0. Non-buffer textures now expose their title virtual address only for linear textures and for addresses inside the pager windows A/B (`title_va_in_pager_window`); buffers and other tiled textures keep the host value. Returning the title VA for all tiled textures had caused an early device removal during boot. Test `wrapped_texture_gpu_va_returns_title_va_only_for_mapped_textures` added; `title_va_mapped_resource_preserves_original_get_gpu_va` updated.
- **`CopyPageMappingsBatchX` destination placeholders (`hle/xmem.rs`):** `map_physical_pages_from_views` now commits/replaces the 64 KiB placeholder pages of the destination range (`ensure_mapped_destination`) before attaching the physical-page views. This cleared the DirectStorage `PAGE_DESTINATION` write failures (`page view … is not writable`). Test `map_destination_commits_placeholder_window_pages` added.
- **Run 1 (capture-off, `--preset vega8-playable --res 720p`, 360 s):** 0 `device_removed`, 0 `pso_failed`; DStorage 66 134 requests completed with `failed=0`, `zlib_short=0`, `page_destination=16 697`, `bcpack=1 163`; frames advanced past 5 160 while the world was still streaming.
- **Run 2 (`ATOLE_TRACE_TITLE=state`, capture-off, 840 s timeout; aborted by device removal at 182 s):**
  - `app_state_change`: `0 → 1 → 3 → 6 → 13 → 0`; `13 → 0` at frame 1668.
  - `render_phases_create` count=1: enter at ~84.8 s (frame ~2040), exit at ~148.6 s (frame ~4000).
  - `ingame_tick` count 1 at the `13 → 0` transition, counts 2–4 at ~148.7 s (state 0).
  - `draw_summary` cumulative at ~128 s: `draw_instanced=13 264 draw_indexed=23 600 execute_indirect=0 dispatch_mesh=0`; no `dispatch_mesh_summary`.
  - Pager at frame 4200: `used=1 051 197 440`, `budget=6 538 919 936`, `starved=0`, window A `0x100000000`, window B `0x700000000`. DStorage at frame 4200: `requests=33 195 done=32 888 pending=307 failed=0 page_destination=1 992 bcpack=223`.
  - Device removal at ~182 s / frame ~4290: `GetDeviceRemovedReason=0x887A0001` (`DXGI_ERROR_INVALID_CALL`), first observed at `placed_srv_pre` with a benign null-resource `NULL_SRV_DESC` on tid 1148; followed by `"D3D12: Removing Device."`, a `0xe06d7363` C++ exception in D3D12Core, and subsequent `Create*` failures with `0x887A0005`. The invalid call itself is not isolated yet.
- **Risk notes:** `console_placed_texture_shadow_capped` (512 MiB budget) and `console_placed_texture_view_pending_capped` (cap 1024) fired at ~78 s; at the last summary `console_placed_view_summary calls=43008 srv_bound=23913 srv_null=19095`, a visual-correctness risk for world materials once the device removal is fixed.
- **Verification status:** focused `map_destination_commits_placeholder_window_pages` test and `cargo build --release -p atole-cli` passed before the probes. The full `cargo test --workspace`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo build --release --workspace`, `scripts/verify-run.ps1 -Mode smoke`, timed capture-off run, and 3D visual capture were not repeated after these last fixes (session stopped on request); previous full-suite results predate them. Temporary localization diagnostics remain in the working tree for the next session; `Cargo.lock` was restored to the tracked pin (no `[[patch.unused]]`).

## AI Disclosure

Latest update (pager tiled-texture `GetGPUVirtualAddress` fix, `CopyPageMappingsBatchX` placeholder commit fix, run 1/run 2 evidence, HANDOFF/report updates) by `DeepSeek V4.1 Flash` via OpenCode.

## Latest update (2026-12-28, OpenCode `deepseek-v4.1-flash`) — integración nativa `mesh-hybrid-rs v0.10.16`

- **Pin actualizado:** `Cargo.toml`/`Cargo.lock` a `mesh-hybrid-rs v0.10.16` @ `016c66291c07eed67da0e327cc4f22c9712737be` (`DXIL_CODEGEN_REV=v11_cg14`), sin copiar fuentes del engine (`refs/` intacto en `v0.10.13`).
- **Presupuesto UMA compacto:** `MeshTuning` tipado (`TOPO_CACHE=auto`, `BARRIER_FUSION=on`, `MAX_INFLIGHT=12`, `SCRATCH_MB=96` con override `ATOLE_MH_SCRATCH_MB`/`MESH_HYBRID_SCRATCH_MB`, `CAPTURE=0`); `stage=mesh_memory_plan` pasa de `435 MiB` legacy a `192 MiB` (`96` scratch + `32` upload + `64` topo, `749` slots FAST, ahorro `243 MiB`). Preset `vega8-playable` y `verify-run.ps1` fuerzan captura apagada en corridas cronometradas.
- **Integración de hooks corregida:** `mh-emu` recibe fences PC crudas para su submission/TopologyCache; `mh_bridge` registra root signatures host-plan con variantes `space 999`; `pipeline_stream_impl` traduce streams Mesh de consola (`MS/PS/AS` + root signature) con el PS real para `align_vs_output_signature`; `console_list` rastrea IB/VB/root VA/root tables en espacio host; las barreras legacy de buffer usan `subresource=0`.
- **Caché y telemetría:** `host_flags_digest` incluye `dxil_codegen_rev=v11_cg14` (invalida `v11_cg12`/`v11_cg13`), directorio `mh_cache` estrictamente fuera del repo y `warm-cache --capture-log/--shader-dir` precarga offline vía `mh-emu`; resumen `dispatch_mesh_summary` con `dispatch_mesh_total`, `indirect_mesh_total`, `fast_count`, `fallback_count`, `emulated_false`, `scratch_alloc_failed`, `driver_pso_failure`, `topo_cache_hits/misses`, `fused_batches` y `codegen_rev=v11_cg14`.
- **Tests sintéticos reales D3D12 (Debug Layer `0/0`):** linkage `gfx_fallback` con píxeles exactos, scratch cross-CL 96 MiB con 8 CLs sin enviar (`0` `scratch_alloc_failed`), coexistencia draw→mesh FALLBACK→draw→mesh FAST→draw en command list de consola con restauración de estado, invalidación de revisión vieja y warm restart offline.
- **Verificación:** `cargo check --workspace --all-targets` PASS; `cargo test --workspace` **808 passed / 0 failed / 9 ignored**; `cargo clippy --workspace --all-targets -- -D warnings` PASS (0 warnings); `cargo build --release --workspace` PASS; `scripts/verify-run.ps1 -Mode smoke` PASS (exit 0, `codegen_rev=v11_cg14`, `scratch_mb=96`). Gates 2/4 siguen abiertos por la retirada `DXGI_ERROR_INVALID_CALL` a ~182 s (siguiente tarea atómica).

## AI Disclosure

Integración `mesh-hybrid-rs v0.10.16` (pin, tuning/memory plan, hooks/fences/VA/barreras, stream Mesh de consola, caché `v11_cg14`/warm-cache offline, telemetría y tests sintéticos D3D12) y actualizaciones de docs/HANDOFF realizadas por `DeepSeek V4.1 Flash` (`deepseek-v4.1-flash`) vía OpenCode sobre el WIP de Hito 6 existente.
