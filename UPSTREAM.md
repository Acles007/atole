# Upstream Attribution & Port Tracking

`atole` builds upon open-source research and GPL-3.0 compatibility work from the community plus our own `mesh-hybrid-rs` Tier-0 mesh shader emulation engine.
Every borrowed patch, shader workaround, or architectural component MUST be logged below with upstream repository, commit/tag, license, and local destination.

## Reference Repositories (cloned locally in `refs/`, gitignored)

| Alias | Repository | License | Intended Role in `atole` |
| :--- | :--- | :--- | :--- |
| `vodka` | `https://github.com/skuza-oss/vodka` | GPL-3.0 | Base Rust runtime architecture, WriteWatch/page-fault UMA sync, HLSL replacement pipeline |
| `vodka-rdna` | `https://github.com/VGLALALA/vodka-rdna` | GPL-3.0 | 12 AMD guarded shaders (`LARP_GUARDED_SHADERS`), Adrenalin stability fixes, runtime fetcher pattern |
| `pascalvodka` | `https://github.com/CheatoOfficial/pascalvodka` | GPL-3.0 | Non-DXR fallback (`indirect-light stand-in` / miss path), Agility SDK 1.620.2 integration |
| `larp-no-rtx-fix` | `https://github.com/gleb4456/LARP-no-rtx-fix` | Check repo | `LARP_SKIP_SHADOW_MESH=far`, soft shadows without DXR, low-VRAM profiles |
| `victory-rx580` | `https://github.com/bymsec/victory-rx580` | Check repo | GCN / AMD fixes and ~32 GB RAM memory watchdog pattern |
| `xcl` | `https://github.com/Sicaduj/XboxCompatLayer` | Check repo | Clean-room GFX10 texture/shader reference and GPU test ideas |
| `mesh-hybrid-rs` | `https://github.com/Acles007/mesh-hybrid-rs` | Own repo | Tier-0 Indexed + VRAM `TopologyCache` + offline PSO warmer (`mh-emu`) |

## Ported Commits / Components Log

| Date | Upstream | Ref / Commit | Local Path | Notes |
| :--- | :--- | :--- | :--- | :--- |
| — | — | — | — | (Log first ported commit here) |
