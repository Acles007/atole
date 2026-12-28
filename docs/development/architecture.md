# Architecture Map (Producer -> Consumer)

## Target Hardware Envelope

Primary target: **AMD Ryzen 7 7730U + Radeon Vega 8 (GCN 5, wave64 native, MeshShader Tier-0, no hardware DXR, 32 GiB UMA)** on Windows 10 with **D3D12 Agility SDK `1.620.2`** (`D3D12SDKVersion = 620`, `D3D12SDKPath` beside the runtime). Every producer -> consumer path below must keep a Vega 8-compatible fallback and must never require hardware mesh shaders, hardware DXR, or an NVIDIA-only path.

## High-Level Data Flow

```text
[User-supplied console title image + assets (never in repo)]
        │
        ├── PE image / imports / TLS / threads / Xbox-Win32 API calls
        │       └── refs/vodka: larp-pe + larp-loader + larp-hle
        │               └──► crates/atole-core (runtime base, HLE, UMA memory sync)
        │
        ├── GFX10 shader programs
        │       └── refs/vodka: larp-shader + larp-gpu::shader_replace
        │               ├──► shaders/replace/ (204 HLSL/sidecar files + README/.gitattributes from vodka v0.9.2)
        │               └──► crates/atole-amd-fallback (AMD guarded shaders, no-DXR routing)
        │
        ├── D3D12.X device / queues / lists / descriptors / roots / pipelines
        │       └── refs/vodka: larp-gpu (host D3D12 implementation)
        │               └──► crates/atole-core (host device, queue/list hooks, shader/pipeline cache)
        │
        └── DispatchMesh / Amplification Shaders / ExecuteIndirect(DISPATCH_MESH)
                └── pinned mesh-hybrid-rs: crates/mh-emu v0.10.16 (Cargo Git dep)
                        └──► crates/atole-mh (thin adapter, in-process engine, NO d3d12.dll proxy)
                                │
                                ▼
                    Agility SDK 1.620.2 -> AMD Vega 8 (GCN 5 / wave64)
```

## Crate Ownership

| Crate | Responsibility | Key consumers |
| :--- | :--- | :--- |
| `atole-core` | Hito 2 runtime base ported from `refs/vodka` v0.9.2: config/switches/policy/logging, PE parser, loader/import stubs/TLS, minimal HLE (`kernel`, `xmem`, `d3d12x` boundary, `files` virtual drives, `xgameruntime` areas + GameInput/DStorage objects), 32 GiB UMA WriteWatch/VEH watchdog, Agility `1.620.2` host GPU probe, controlled boot probe | `atole-cli`, `atole-mh`, `atole-amd-fallback` |
| `atole-mh` | Thin ATOLE adapter over the pinned `mesh-hybrid-rs` `mh-emu` (Cargo Git dependency `v0.10.16`): typed `MeshTuning` (`TOPO_CACHE=auto`, `BARRIER_FUSION=on`, `MAX_INFLIGHT=12`, `SCRATCH_MB=96`, `CAPTURE=0`), `DispatchHint`/far-shadow skip policy, Mesh PSO FAST/FALLBACK classification, bridge helpers and minimal re-exports; engine provides Tier-0 Indexed routing, VRAM `TopologyCache` with deferred retirement, strict VRAM admission, Root Signature isolation/restore, `vs_mode_blocker` FAST gating, `align_vs_output_signature` FALLBACK linkage, barrier-ordered cross-CL scratch reuse and PSO cache | `atole-core` host list/device hooks, `atole-cli` |
| `atole-amd-fallback` | Vega 8 / GCN 5 guardrails: no-DXR path, `LARP_AMD_GLASS_PREPASS=0`, AMD guarded shaders, `ATOLE_SKIP_SHADOW_MESH=far`, 32 GB UMA memory watchdog | `atole-core`, `atole-mh`, shader replacement layer |
| `atole-cli` | Headless launcher, smoke runner, diagnostics and runtime verification entry point | Users, `scripts/verify-run.ps1` |
| `shaders/replace` | Replacement HLSL + sidecars (`.views`, `.interface`, `.cbvs/.srvs/.tsrvs/.tuavs`) | `atole-core` replacement loader, `atole-amd-fallback` |

## 1. Base Rust Runtime: `refs/vodka` v0.9.2 -> `crates/atole-core`

Source revision: `330ec3044bb28214297d22537148ecd81efd78fd` (GTAHub mirror `git.gtahub.st/skuza/vodka`, tag `v0.9.2`, GPL-3.0).

### 1.1 Hito 2 actual ported layout (`crates/atole-core`)

| Module | Files | Implemented in Hito 2 | Deferred to Hito 3 |
| :--- | :--- | :--- | :--- |
| `config` / `switch` / `policy` / `logging` | `src/{config,switch,policy,logging}.rs` | `Config` paths outside repo, `ATOLE_*` + legacy `LARP_*`, policy markers, std logger | — |
| `pe` | `src/pe/{mod,image,layout}.rs` | Pure PE32+ parser (headers, sections, imports/delay imports, exports, TLS, CodeView) | `implib` COFF `.lib` parser |
| `loader` | `src/loader/{mod,prepare,resolve,thunks,windows,tls}.rs` | Prepared image, deterministic import binding + reporting stubs, TLS redirect, title DLL recursion, entry thread | detours/hooks/crash diagnostics/diagnostics switches |
| `hle` | `src/hle/{mod,host,registry,runtime,events,kernel,xmem,d3d12x,stubs,files,xgameruntime,xasync,xuser,xnetworking,xsystem,xgame,xpackage,storage,display}.rs` | Host policy/resolver, kernel/OS shims, simplified XMem, `d3d12x` frontier (`D3D12ConfigureVirtualMemoryX` OK, `D3D12XboxCreateDevice` boundary), virtual drives `G:`/`T:`, xgameruntime areas + minimal GameInput/DStorage COM objects, exception logger | full audio/input/storage/network modules, full DirectStorage scheduler/compression, full GameInput, `lifecycle`, complete `xgameruntime` title id/relaunch, device/queue/list HLE |
| `memory` | `src/memory.rs` | 32 GiB UMA watchdog (`28_672 MiB`, 85 % trim, clean abort; 256 GiB virtual-reserve cap), `WriteWatchRegion`, `ReadOnlyWatch` VEH fallback, pagefile probe | title-memory copy-back/watch journal integration with GPU resources |
| `gpu` | `src/gpu.rs` | Dynamic DXGI/D3D12 adapter + Agility `1.620.2` host device probe (`MeshShaderTier`/`RaytracingTier`) | full D3D12.X host device/queues/lists/resources/pipelines + shader translation |
| `boot` | `src/boot.rs`, `crates/atole-cli/src/main.rs` | `--boot-probe --timeout-secs`, child logs in gitignored `logs/`, sanitized summary, stops cleanly at `D3D12XboxCreateDevice` | shader/pipeline translation frontier (Hito 3) |

Boundary confirmed by local boot probe: PE mapped → 587 imports bound (`hle=60 host=455 title=72 missing=0`) → entry thread → `D3D12ConfigureVirtualMemoryX` → 2×24 GiB virtual reserves + 4 large D3D allocations + 20 MiB commit → `xgameruntime` / GameInput / DStorage staging+file reads → **`D3D12XboxCreateDevice`** (`last_stage=boundary_stop`, child exit 0).

Upstream producer table (full mapping and Hito 3 deferrals):

| Producer in `refs/vodka/` | Data / contract produced | Consumer in `crates/atole-core` | Port notes |
| :--- | :--- | :--- | :--- |
| `apps/larp/src/main.rs`, `run.rs`, `agility.rs`, `hooks.rs` | Process bootstrap, run/translate commands, Agility `D3D12SDKVersion`/`D3D12SDKPath` exports, fault/loader hooks | `atole-core::runtime` + `atole-cli` | Keep headless only; no Tauri/UI. `agility.rs` becomes the single Agility `1.620.2` selector. |
| `crates/larp-core/src/{config,policy,switch,logging,pad}.rs` | Cache/data path policy, `LARP_*` switch parsing, tracing setup, policy guard that refuses writes inside the repo | `atole-core::config`, `atole-core::switch`, `atole-core::logging` | Map `LARP_*` reads to `ATOLE_*` where ATOLE already owns the switch (`ATOLE_CAPTURE`, `ATOLE_SKIP_SHADOW_MESH`, guarded shaders). Preserve "never write title-derived data into repo". |
| `crates/larp-pe/src/{image,layout,implib,lib}.rs` | Console PE image parsing, sections/layout, import library resolution | `atole-core::pe` | Pure format parsing; tests stay synthetic and never read a title image from the repo. |
| `crates/larp-loader/src/{relocate,callhook,detour,hooks,resolve,thunks,tls,stacks,threads,crash,prepare,replay,script_guard,...}.rs` | Image relocation, import/call hooks, detours, thunk tables, TLS/thread setup, crash capture | `atole-core::loader` | Producer of the in-process hook points consumed by `atole-mh` and `atole-amd-fallback`. |
| `crates/larp-hle/src/modules/{xmem,xg,xgame,xsystem,files,dstorage,d3d12x,lifecycle,waits,xasync,xpackage,xstore,...}.rs` | Xbox/Win32 HLE syscalls, `XMem` virtual/physical mappings, D3D12.X object translation, async/waits, files/storage | `atole-core::hle` | `xmem` UMA mappings are the producer for WriteWatch/ReadOnly page-fault synchronization. `d3d12x` forwards translated objects to `atole-core::gpu`. |
| `crates/larp-gpu/src/{device,dxgi,queue,queues,list,host,resource,heaps,heapfeed,poolheap,descriptor,root,rootsize,sampler,signature,query,fence,pipeline/*}.rs` | Host D3D12 device (Agility `1.620.2`), queues, command lists, resources/heaps, descriptors, root signatures, pipelines/PSO cache, fences/queries | `atole-core::gpu` | Host command-list methods must call `atole-mh` engine callbacks in-process; no proxy DLL between runtime and D3D12. |
| `crates/larp-gpu/src/{watch,writers,memory,ram,vram,cardmem,copyback,cache_gc,residency,vmcalls,texevents,byteviews}.rs` | UMA page-fault/watch tracking, title-memory copy-back and refresh, VRAM pressure/card-memory accounting, byte-view safety | `atole-core::memory` + `atole-core::gpu` | Producer of memory-pressure signals consumed by the 32 GB UMA watchdog in `atole-amd-fallback`. |
| `crates/larp-shader/src/{gfx10,ir,dxbc,dxil,native,resource,structure,spill,bvh}.rs`, `crates/larp-shader/src/emit/*` | GFX10 -> DXIL translation, shader interface (`PSV0`, user data, root bindings, raw/typed views, samplers) | `atole-core::shader` | Consumer of `shaders/replace/` and AMD guardrails. |
| `crates/larp-gpu/src/{shader_replace,shader_cache}.rs`, `crates/larp-pipeline/src/{cache,pack}.rs` | Replacement shader loader/validator (`<hash>.<stage>` contract, `.views`, `.interface`), shader/pipeline cache identity and eviction | `atole-core::shader_replace`, `atole-core::cache` | Cache keys must include replacement digests and guardrail state; warm restart must reuse caches. |
| `crates/larp-gpu/src/{vendor,draw,indirect,rt,shadow}.rs` | GPU vendor policy, draw/dispatch routing, indirect dispatch, ray-tracing structure calls, shadow pass routing | `atole-core::gpu` + `atole-amd-fallback` | Vendor detection drives `LARP_AMD_GLASS_PREPASS`, guarded shaders, far-shadow skip and no-DXR miss paths. |
| `crates/larp-game/src/*`, `crates/larp-formats/src/*`, `crates/larp-deflate`, `crates/larp-opus` | Title hooks/settings/manifests, formats, compression/audio decoding | `atole-core` modules only when required by runtime base | Port minimally; keep title-specific data out of docs/tests. `larp-overlay`, `larp-ultrawide`, `larp-tracy` and the Tauri launcher are out of scope. |

### Runtime Producer -> Consumer Chain

1. `larp-pe` + `larp-loader` map the title image and install hooks -> `larp-hle` serves Xbox/Win32/D3D12.X calls -> `larp-gpu` translates them into host D3D12 calls on Agility SDK `1.620.2`.
2. `larp-hle::xmem` maps title memory -> `larp-gpu::watch`/`copyback` tracks writes and page faults -> refreshed bytes are copied to host resources before GPU use.
3. `larp-shader` translates GFX10 programs -> `shader_replace` checks `<hash>.<stage>` against `shaders/replace/` and validates bindings against `PSV0` -> `larp-gpu::pipeline` compiles/caches host PSOs.

## 2. Native Mesh Emulation: pinned `mesh-hybrid-rs` `v0.10.16` -> `crates/atole-mh`

Source revision: `016c66291c07eed67da0e327cc4f22c9712737be` (tag `v0.10.16`, GPL-3.0-or-later; `DXIL_CODEGEN_REV = "v11_cg14"`). Target: a **native in-process crate** in `crates/atole-mh`; **no `d3d12.dll` proxy layer and no double proxy**.
Dependency layout: workspace `Cargo.toml` pins `mh-abi`, `mh-dxil`, `mh-d3d12-raw` and `mh-emu` directly to `https://github.com/Acles007/mesh-hybrid-rs` tag `v0.10.16`; `crates/atole-mh` keeps only the ATOLE policy, typed tuning, bridge helpers and minimal re-exports. Never copy engine sources: use the gitignored `.cargo/config.toml` (`[patch."https://github.com/Acles007/mesh-hybrid-rs"]`, template `.cargo/config.toml.example`) for a local checkout. `crates/atole-core/src/{agility.rs,mesh.rs}` validates `runtime/D3D12/` (Agility SDK `1.620.2`), exports `D3D12SDKVersion=620`/`D3D12SDKPath=.\D3D12\`, applies `MeshTuning` and resolves the mesh cache strictly outside the repository (`<ATOLE_CACHE_DIR>/mh_cache`, or `MESH_HYBRID_CACHE_DIR` when explicitly set), and initializes `atole-mh` paths; `crates/atole-cli/build.rs` stages the Agility runtime beside the executable.

| Producer in `refs/mesh-hybrid-rs/` | Data / contract produced | Consumer in `crates/atole-mh` / `atole-core` | Port notes |
| :--- | :--- | :--- | :--- |
| `crates/mh-emu/src/engine.rs` | `handle_create_mesh_pipeline_state`, `handle_dispatch_mesh`/`handle_dispatch_mesh_reason`, `handle_execute_indirect_mesh`/`try_handle_execute_indirect_mesh_reason`, `handle_execute_command_lists`, `on_cl_reset`, `on_cl_destroyed`, `on_device_created`, `on_device_destroyed`, `restore_host_compute_state_if_dirty`, `restore_host_graphics_state_if_dirty`, `prepare_new_compute_root_signature`, `prepare_new_graphics_root_signature`; `v0.10.15/v0.10.16` `vs_mode_blocker` FAST gate, `align_vs_output_signature` FALLBACK linkage and barrier-ordered cross-CL FALLBACK scratch reuse | `atole-mh` public API; called directly by `atole-core::gpu` command-list/device hooks | Hooks are wired in-process. `atole-mh` never exports/loads `d3d12.dll`. Internal engine `CreateFence` calls receive raw PC `ID3D12Fence` objects; console-list IB/VB/root VAs and root-table handles are tracked in host space for emulation restore; console Mesh PSO streams translate stages and register the host-planned root signature before reaching the engine. |
| `crates/mh-emu/src/topo_cache.rs` | `TopologyCache`, `TopologyCacheKey`, monotonic `entry_id`, per-entry `last_used_fence`/`pending_uses`, `PendingRelease`, `seal_submission`, `mark_used`, `cancel_pending_use`, `force_retire_id`, `drain_released`, `can_admit_batch`, `topo_cache_budget_bytes` | `atole-mh::topo_cache`; invalidation hooks fed by `atole-core` resource/barrier/PSO mutations | Preserve v0.10.8 semantics: retire only after `topo_fence` completes; strict admission `active_bytes + pending_bytes + new_bytes <= max_bytes`; default cache 64 MiB, `MESH_HYBRID_TOPO_CACHE_MB` hard-clamped `1..=2048`. |
| `crates/mh-emu/src/track.rs` | `ClState`, `compute_state_dirty`/`graphics_state_dirty`, `topo_used`/`topo_created` accounting, `mark_emu_compute_dirty`/`mark_emu_graphics_dirty`, lazy restore | `atole-mh::track`; consumed by `engine` and `atole-core` list hooks | Root Signature state isolation/restore is mandatory on Vega 8: host compute/graphics RS + bindings must be restored before host commands execute. |
| `crates/mh-emu/src/root_sig.rs` | `space 999` root-signature rewriting, 56–64 DWORD variants/canonicalization, `build_host_root_signature_blob`, `register_root_signature`, `set_root_sig_api` | `atole-mh::root_sig`; called from `atole-core` root-signature creation | Internal auxiliary root signatures never leak to the host; host receives original/sanitized RS. |
| `crates/mh-emu/src/stream.rs`, `logic.rs` | `D3D12_PIPELINE_STATE_STREAM_DESC` parser + 8-byte-aligned builder, variant selection, chunk plans, `ExecuteIndirect` signature parsing (up to 64 args) | `atole-mh::stream`, `atole-mh::logic` | Keep pure validation and fail-safe `indirect_skip` behavior. |
| `crates/mh-emu/src/cache.rs`, `standin.rs` | `mesh_registry.bin` ABI 11, `meta_index.bin` MHMI v1, `pso_cache.bin` v2, `pipeline_lib.bin` MHPL v1, stand-in PSOs, persistent `capture.jsonl` writer, negative PSO `E_INVALIDARG` cache, PSO cache identities | `atole-mh::cache`, `atole-mh::standin` | Capture writer has zero cost with `MESH_HYBRID_CAPTURE=0`; diagnostics only. Caches live under `<cache_root>/mh_cache/<DXIL_CODEGEN_REV>` (`v11_cg14`); old `v11_cg12`/`v11_cg13` directories are ignored and never reused. |
| `crates/mh-abi`, `crates/mh-dxil`, `crates/mh-d3d12-raw` | Binary formats/hashes/CRC, DXIL LLVM 3.7 parser/rewriter, COM vtables/GUIDs and runtime loaders | Pinned Cargo Git dependencies (`mesh-hybrid-rs` `v0.10.16`); re-exported by `crates/atole-mh` | Keep `#![forbid(unsafe_code)]` in `mh-abi` and `mh-dxil`; dynamic `LoadLibraryExW`/`GetProcAddress` only, no static `d3d12.lib`/`dxcompiler.lib` imports. |
| `crates/mh-proxy/src/hooks.rs` + `.def`/thunks | Former `d3d12.dll` proxy vtable hooks: the 12 `Set{Compute,Graphics}Root*` setters, `SetPipelineState`, `SetDescriptorHeaps`, `IASet*`, `Close`, `Draw*`, `Dispatch`, `ExecuteIndirect`, `ExecuteCommandLists`, `Reset`/`Destroy`, device create/release, `QueryInterface` re-hooking | **Not** a DLL: hook behavior is re-implemented in `atole-core::gpu` list/device dispatch calling `atole-mh` APIs | Single D3D12 path from `atole-core` to Agility SDK `1.620.2`. Do not copy `d3d12.def`, thunks or `mh-proxy` cdylib. |
| `crates/mh-warmer` (`mesh_warmer.exe`) | Offline PSO warm/prepare CLI; emits normalized sidecars and `pso_cache.bin` v2 / `pipeline_lib.bin` MHPL v1 / `meta_index.bin` MHMI v1 | Offline tool (optional `atole` warmer binary); outputs consumed by `atole-mh::cache` | No runtime dependency on `mesh_warmer.exe`; keep benchmark/tooling separate from the in-game path. |

Hard ceilings to preserve from `v0.10.16`:

- Scratch: compact pool `96 MiB` ATOLE/Vega 8 default (`128 MiB` on hosts with enough RAM; `MESH_HYBRID_SCRATCH_MB` or `ATOLE_MH_SCRATCH_MB`, precedence to `ATOLE_MH_*`, clamped `72..512 MiB`), `K_SCRATCH_TOTAL = 72,417,536 B`, compact FAST slot stride `65,792 B` (`749` slots at `96 MiB`, `765` at `>=128 MiB`, `366` at `72 MiB`), deferred Barrier-Fusion batch cap `32`. The ATOLE adapter's `uma_memory_plan` total reservation default is `192 MiB` (`96` scratch + `32` upload + `64` topo), down from the legacy `435 MiB` fixed layout (`saved_mib=243`), logged in `stage=mesh_memory_plan`.
- Upload ring: at most `32` blocks / `32 MiB`, recycled by fence.
- `TopologyCache`: `64 MiB` default, hard max `2048 MiB`, LRU with deferred retirement; admission gate rejects uncached chunks when active + pending + new would exceed the budget.
- Codegen/cache: `DXIL_CODEGEN_REV = "v11_cg14"` shared by `mh-abi`/`mh-emu`/`mh-warmer`; `atole_shaders.bin` `atole_flags` includes `dxil_codegen_rev=v11_cg14`, so old `v11_cg12`/`v11_cg13` entries miss and are retranslated. `CAPTURE=0` is the default and is pinned for timed runs (`ATOLE_CAPTURE=0` + `MESH_HYBRID_CAPTURE=0`).

## 3. Vega 8 / GCN 5 Guardrails: `refs/vodka-rdna`, `refs/pascalvodka`, `refs/victory-rx580` -> `crates/atole-amd-fallback`

| Producer (upstream) | Guardrail / behavior produced | Consumer in `atole` | Notes |
| :--- | :--- | :--- | :--- |
| `refs/vodka-rdna/apps/larp/src/guarded.rs`, `apps/larp/build.rs`, `crates/larp-gpu/src/shader_replace.rs` | 13 built-in guarded replacements (`GUARDED`): 12 from VODKA v0.7.7 plus `02737aba304c298a` (`ComputeClosestDepth`) from VODKA v0.8.x; every read of committed hit data sits behind `[branch] if (CommittedRayT)`; `LARP_GUARDED_SHADERS=0` opt-out | `atole-amd-fallback::guarded_shaders`; consumed by `atole-core::shader_replace` | Keep the exact built-in hash list and hit-test guard invariant; add unit test mirroring `hit_data_is_read_only_behind_the_hit_test`. |
| `refs/vodka-rdna/crates/larp-gpu/src/pipeline/make.rs` (`left_out_on_amd`, hash `cad3ecfdcdcf2a7d`), `refs/vodka/crates/larp-gpu/src/vendor.rs` (`skip_amd_glass_prepass`) | Breakable-glass prepass is skipped on AMD cards except known RDNA3; Vega 8 / GCN 5 must never compile it (`LARP_AMD_GLASS_PREPASS=0`) | `atole-amd-fallback::amd_glass_prepass`; consumed by `atole-core::pipeline` (offline warmer and live PSO creation) | Default forced skip on Vega 8 / GCN 5; honor explicit `LARP_AMD_GLASS_PREPASS` only as documented override. |
| `refs/pascalvodka/crates/larp-gpu/src/ambient.rs` | Indirect-light stand-in (`LARP_AMBIENT`, `LARP_AMBIENT_RT`, specular air handling, scene-bounded neutral fill) | `atole-amd-fallback::no_dxr::ambient`; consumed by `atole-core` after the diffuse resolve pass | No hardware DXR: lighting stays lit without ray-traced indirect light. |
| `refs/pascalvodka/crates/larp-shader/src/emit/sites.rs`, `emit/rayquery.rs`, `crates/larp-gpu/src/host.rs`, `crates/larp-gpu/src/shader_replace.rs` | Device below ray-tracing tier 1.1 -> `set_host_no_rt(true)`; substituted `RayQuery` sites miss; `LARP_RT_MISS` / `<hash>.<stage>.miss.dxil` miss forms; lighting passes are not dropped | `atole-amd-fallback::no_dxr`; consumed by `atole-core` device creation, shader translation/replacement and `atole-mh` dispatch routing | Vega 8 exposes no DXR tier 1.1; never require `RaytracingAccelerationStructure` or inline `RayQuery` in host PSOs. |
| `refs/pascalvodka/apps/larp/src/agility.rs`, `apps/larp/build.rs`, `scripts/get-runtimes.ps1` | Agility SDK `1.620.2` exports (`D3D12SDKVersion=620`, `D3D12SDKPath`), `LARP_AGILITY=0` OS-runtime fallback, `D3D12Core.dll` version validation | `atole-core::agility` + `scripts/get-runtimes.ps1`; runtime files in `runtime/D3D12/` | Keep `runtime/` gitignored; never commit SDK binaries. |
| `refs/pascalvodka/crates/larp-gpu/src/draw.rs` (`far_shadow_keep`, `LARP_SKIP_SHADOW_MESH`), `refs/larp-no-rtx-fix` | Skip far shadow-cascade mesh draws (`far` keeps the two nearest cascades); `ATOLE_SKIP_SHADOW_MESH=far` is the ATOLE switch; soft-RT walk reference (`LARP_SOFT_RT`) remains research-only | `atole-core::config` + `atole-amd-fallback::shadow_skip`; consumed by `atole-core` draw routing and `atole-mh::select_dispatch_mode` (`Skipped` for far cascades) | Default true in `RuntimeConfig`; never skip the nearest shadow cascades (`shadow` pass itself stays enabled). |
| `refs/victory-rx580/docs/IGPU.md`, `rx580/run_rx580.ps1`, `refs/vodka` memory-pressure code | 32 GB UMA memory watchdog: warn at 85% of limit, critical abort at limit; default limit `28_672 MiB`; pagefile >= 24 GB check on shared-memory systems; bounded staging/eviction | `atole-amd-fallback::watchdog` (`evaluate_memory_pressure`); consumed by `atole-core::memory` and `atole-mh` admission/alloc paths | No unbounded staging buffers; keep memory-pressure signals active during dispatch and pipeline creation. |
| `shaders/replace/` batch from `refs/vodka` v0.9.2 | Replacement HLSL + `.views`/`.interface`/sidecars: 206 files total (204 shader/sidecar files + `README.md` + `.gitattributes`) | `atole-core::shader_replace`, `atole-amd-fallback` | Tracked in `UPSTREAM.md`; never add proprietary compiled `.dxil`/`.cso` binaries. |

### Guardrail Invariants for Vega 8 / GCN 5

- **No DXR required**: any ray-tracing site must resolve through miss-form/stand-in behavior; a host device with ray-tracing tier `< 1.1` is valid.
- **Glass prepass off**: `LARP_AMD_GLASS_PREPASS=0` for Vega 8 / GCN 5; skip the breakable-glass prepass at PSO creation and warmup.
- **Guarded shaders active**: AMD guarded shader registry enabled by default; all committed-hit reads stay behind the hit test.
- **Shadow budget**: `ATOLE_SKIP_SHADOW_MESH=far` default true; far shadow-cascade `DispatchMesh` returns `Skipped` in `atole-mh`.
- **UMA watchdog**: `memory_watchdog_limit_mb = 28_672` default; `WarningTrimCaches` at 85%, `CriticalAbortAlloc` at/above limit; pagefile check remains operator guidance for the 32 GB UMA host.
- **Capture-off measurements**: `ATOLE_CAPTURE=0` and `MESH_HYBRID_CAPTURE=0` for scored runs; capture/tracing paths must cost zero when disabled.

## 4. Hito 3 Actual Layout: Shader Translation, Replacements, No-DXR and Host Device

Hito 3 implements the previously deferred producer→consumer paths without new crates.io dependencies:

| Crate / Module | Source of truth | Responsibility |
| :--- | :--- | :--- |
| `crates/atole-shader` (lib `larp_shader`) | `refs/vodka` v0.9.2 `crates/larp-shader/src/**` + No-DXR patch from `pascalvodka` / `larp-no-rtx-fix` | Full GFX10→DXIL translation (`gfx10`, `native`, `ir`, `spill`, `structure`, `resource`, `io`, `emit/**`), `HostShader` (PSV0, user data, root bindings, promotions, static samplers), `sites::missed`/`set_host_no_rt`/`soft_rt`, `Lower::synthetic_missed` (no `RayQuery` emission when host has no DXR 1.1). Embedded translation manifest disabled: `manifest() = None`, source-key path only. Feature `host`/`emit::host` not compiled. |
| `crates/atole-shader-replace` | `refs/vodka` v0.9.2 `larp-gpu/src/{shader_replace,retired_shaders}.rs` + `.miss` forms from `pascalvodka` | Directory loader/validator for `shaders/replace/` (`<hash>.<stage>.dxil`, `.views`, `.interface`, `.cbvs/.srvs/.tsrvs/.tuavs`), PSV0 binding-contract validation, promotion validation, miss-form selection when `no_dxr`, guarded-shader gating (`guarded_replacement_allowed`). `build.rs` compiles all 111 HLSL sources + 5 miss forms with DXC into `OUT_DIR/shader-replace` (no binaries in repo). NVIDIA OD/`rrraw`/sampler-bias/vendor/road paths removed. |
| `crates/atole-amd-fallback` | Behavior ported from `refs/vodka-rdna` (guarded list/hash), `pascalvodka` (`far_shadow_keep`/`far_shadow_mesh`), `victory-rx580` (wave64), `larp-no-rtx-fix` (soft-RT semantics); `xcl` reference only (no code) | `AmdPolicy`/`from_env`, 13 guarded compute hashes, `ATOLE_AMD_GLASS_PREPASS=0` default (glass hash `cad3ecfdcdcf2a7d`), `ShadowSkip`/`ATOLE_SKIP_SHADOW_MESH=far` typed parser + atlas cell test, `no_dxr_from_tier`, `wave32_retry_allowed` (false on wave64-native hosts), `root_constant_dwords` rounding, FSR/Frame-Generation default OFF, existing 32 GiB UMA watchdog. |
| `crates/atole-core/src/{d3d12_host,shader_cache,dxil_validation,gpu,lib,boot}.rs`, `hle/d3d12x.rs` | Local integration + adapted root-signature logic from `refs/vodka` `pipeline/host.rs` | `D3D12XboxCreateDevice` creates a real host `ID3D12Device` (Agility `1.620.2`), configures translator host caps (SM/wave/vendor/vertex heap limits/`set_host_no_rt`), loads replacements and `atole_shaders.bin` cache. In-place device vtable patch hooks slots 10/11 (`CreateGraphicsPipelineState`/`CreateComputePipelineState`) to translate stages, apply replacements/miss forms, build multi-stage root signatures and create PSOs; slot 47 (stream/`CreatePipelineState`) is rejected with a clear log (mesh pipeline translation still pending). Root-signature/deserializer exports forward to real `d3d12.dll`. Structured logs (`shaders_summary`, `pso_created`, `pso_failed ... hr=... cause=...`) parse into the boot-probe summary. |
| `crates/atole-core/src/shader_cache.rs` | Local implementation | Versioned `atole_shaders.bin` (header `ATSHCACHE\0` v1, entries keyed by `(shader_hash, stage, driver_version, agility_version, atole_flags)`, payload `HSH1` serialized `HostShader` + DXIL, BLAKE3 trailer, atomic tmp+rename, corruption-safe miss). Policy documented in `docs/development/shader-cache.md`. |
| `crates/atole-{blake3,zlib,tracy}` | Local clean-room shims | Replace crates.io `blake3`, `zlib-rs`, `larp-tracy` used by ported upstream code; BLAKE3/zlib tested against official vectors; Tracy macros are no-ops. |
| `crates/atole-cli` | Local | New `--validate-dxil`: DXC-compiles synthetic SM 6.6/6.7 compute shaders (wave64 + `ResourceDescriptorHeap` + root-constant dword 4/8 dwords, guarded-style, and `LARP_RT_MISS` miss form), creates root signatures/PSOs on a Debug Layer device and asserts `ID3D12InfoQueue` reports 0 errors/E_INVALIDARG. Existing `--smoke`, `--boot-probe`, `--boot-probe-child`, `--timeout-secs`, `--game-dir` retained. |

Key observed host facts on the primary target (`Ryzen 7 7730U` / Vega 8): with Agility `1.620.2` active, `HighestShaderModel = 0x67` (SM 6.7, `supports_sm66 = true`), `WaveLaneCountMin = WaveLaneCountMax = 64` (native wave64), `ResourceBindingTier = 3`, `MeshShaderTier = 0`, `RaytracingTier = 0`. Without Agility active, the OS inbox runtime exposes only SM 6.5 and rejects the SM 6.6 heap-indexed flags, so tests that create D3D12 objects must run through the Agility-enabled `atole-cli` path (`--validate-dxil`) or tolerate that mode.
