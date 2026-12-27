# Hito 6 Report — DirectStorage pager, BCPack, real resolution, DispatchMesh (partial, world not reached)

- **Branch:** `feat/hito6-dstorage-pager-and-dispatchmesh` (created from `d65a289`; **no commits/pushes**, all changes uncommitted for audit)
- **Base:** `d65a289` (`fix/startup-432mb-race-and-black-flicker`)
- **Target:** AMD Radeon Vega 8 iGPU (GCN 5, wave64, MeshShader Tier-0, no hardware DXR, 32 GiB UMA), Windows 10, Agility SDK `1.620.2`, pagefile 24 GiB (≥ 20 GiB)
- **Date:** 2026-12-26 | Harness: OpenCode (`deepseek-v4.1-flash`) + Antigravity (`Gemini Neon (Medium)`)
- **Status:** **Gate 1 and Gate 3 met; Gates 2 and 4 not met.** `speech` and `xgamesave` are now ported from `refs/vodka`, eliminating all remaining `xgameruntime_query ... implemented=false` warnings. We confirmed the `state=13` screen after the intro video is an **interactive 3-page first-boot setup wizard** (not a deadlocked loader), and verified **7/7 consecutive non-black frames** (`2198..2204`) on Page 1 with zero flicker when `ATOLE_TRACE_TITLE=0`. However, stepping through the wizard (`A #1..#3`) transitions into a solid gray (`63,63,63`) then black (`0,0,0`) screen without yet exiting `state=13` into `frame_render_phases_create` / `DispatchMesh > 0`.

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
