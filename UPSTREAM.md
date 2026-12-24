# Upstream Attribution & Port Tracking

`atole` builds upon open-source research and GPL-3.0 compatibility work from the community plus our own `mesh-hybrid-rs` Tier-0 mesh shader emulation engine.
Every borrowed patch, shader workaround, or architectural component MUST be logged below with upstream repository, commit/tag, license, and local destination.

## Reference Repositories (cloned locally in `refs/`, gitignored)

| Alias | Upstream repository | `refs/` remote (GTAHub mirror where used) | Exact revision in `refs/` | License | Intended role in `atole` |
| :--- | :--- | :--- | :--- | :--- | :--- |
| `vodka` | `https://github.com/skuza-oss/vodka` | `https://git.gtahub.st/skuza/vodka.git` (GTAHub mirror) | `v0.9.2` @ `330ec3044bb28214297d22537148ecd81efd78fd` | GPL-3.0 | Base Rust runtime architecture, PE/HLE loader, WriteWatch/page-fault UMA sync, HLSL replacement pipeline, Agility SDK selection |
| `vodka-rdna` | `https://github.com/VGLALALA/vodka-rdna` | `https://git.gtahub.st/github/VGLALALA--vodka-rdna.git` (GTAHub mirror) | HEAD `db1ed58ba9722d07f4e670d4fdbfeedeedbbf8ff` (latest tag in clone `v1.5.0-pre.2`) | GPL-3.0 | 13 AMD guarded shaders (`LARP_GUARDED_SHADERS`), AMD glass-prepass skip policy, Adrenalin stability fixes |
| `pascalvodka` | `https://github.com/CheatoOfficial/pascalvodka` | `https://github.com/CheatoOfficial/pascalvodka.git` | HEAD `9ec61884483809882a041b3d0c6aa05a8f141210` (README release `v0.9.16`; shallow clone has no tag at HEAD) | GPL-3.0 | Non-DXR fallback (`indirect-light stand-in`, `LARP_RT_MISS` miss forms, host RT-tier detection), `LARP_SKIP_SHADOW_MESH=far`, Agility SDK `1.620.2` selection |
| `larp-no-rtx-fix` | `https://github.com/gleb4456/LARP-no-rtx-fix` | `https://github.com/gleb4456/LARP-no-rtx-fix.git` | HEAD `98e1e6f9ea656d064002103481ab87e53d761d2e` | GPL-3.0 | Soft ray-tracing / no-DXR translation reference (`LARP_SOFT_RT`, `LARP_ALLOW_NO_RT`, read-only research) |
| `victory-rx580` | `https://github.com/bymsec/victory-rx580` | `https://github.com/bymsec/victory-rx580.git` | `v0.3.5` @ `533901a4adc77b69e80072069e4e6e82f380f445` | GPL-3.0 | GCN / AMD iGPU stability notes and 27–32 GB RAM memory-watchdog pattern |
| `xcl` | `https://github.com/Sicaduj/XboxCompatLayer` | `https://github.com/Sicaduj/XboxCompatLayer.git` | HEAD `dd2ae9a70af5eb5aad60f02d86e386b72abe1e95` | GPL-2.0 | Clean-room GFX10 texture/shader reference and GPU test ideas (reference only) |
| `mesh-hybrid-rs` | `https://github.com/Acles007/mesh-hybrid-rs` | `https://github.com/Acles007/mesh-hybrid-rs.git` | `v0.10.8` @ `131259b119e0261776764e97c66218af7a66fc81` | GPL-3.0-or-later | Own Rust Tier-0 Indexed + VRAM `TopologyCache` + offline PSO warmer (`mh-emu`, `mh-abi`, `mh-dxil`, `mh-d3d12-raw`), root-signature isolation/restore, strict VRAM admission |
| `mesh-hybrid` | `https://github.com/Acles007/mesh-hybrid` | `https://github.com/Acles007/mesh-hybrid.git` | `v0.10.6` @ `ee06a9ce8e551ef57b44abf0c22f9a0ea0291bca` | GPL-3.0 | C++ reference implementation for cross-validation of `mesh-hybrid-rs` ABI and benchmarks |

## Ported Commits / Components Log

| Date | Upstream | Ref / Commit | Local Path | Notes |
| :--- | :--- | :--- | :--- | :--- |
| 2026-12-23 | `vodka` | `v0.9.2` @ `330ec3044bb28214297d22537148ecd81efd78fd` | `shaders/replace/` | Byte-identical copy of `refs/vodka/shaders/replace/` (206 files: 111 `.hlsl`, 7 `.hlsli`, 64 `.views`, 6 `.interface`, 16 `.cbvs/.srvs/.tsrvs/.tuavs` sidecars, `README.md`, `.gitattributes`). Replacement contract is documented in `shaders/replace/README.md`; attribution to VODKA (skuza and contributors), GPL-3.0. |
| 2026-12-23 | `vodka`, `vodka-rdna`, `pascalvodka`, `larp-no-rtx-fix`, `victory-rx580`, `mesh-hybrid-rs` | Revisions listed in the table above | `docs/development/architecture.md`, `HANDOFF.md` | Phase 0 master plan: producer → consumer map, milestone order (Hito 1–Hito 4), and guardrails for Vega 8 / GCN 5. No runtime code ported yet. |
