# HANDOFF

- **Última sesión:** 2026-12-26 | Harness: Antigravity | Modelo: `gemini-4-neon-medium` (Sesión Auditora independiente sobre Hito 5: 0 hallazgos Crítico/Alto/Medio; commit atómico firmado `03ec5dd`).
- **Rama y base:** `feat/hito5-playable-and-release` @ `03ec5dd` (sobre `426b79c`, `feat/hito4d-vram-local-and-first-3d`); árbol de trabajo limpio y listo para `git push` / `git tag v0.1.0-alpha.1` / `gh release create`. `refs/` intacto y limpio (8 repos); `opencode.jsonc`/`.opencode/`/`AGENTS.local.md` preservados.
- **Objetivo activo:** Hito 5 auditado y commiteado para release pública `v0.1.0-alpha.1` (`Cargo.toml` en `0.1.0-alpha.1`, `dist/atole-v0.1.0-alpha.1-win64.zip` listo). **Sin `git push`, `git tag` ni `gh release create` aún.**
- **Chequeo `mesh-hybrid`:** `scripts/check-mesh-sync.ps1 -AutoSync` = **SYNCED** en ambos: `mesh-hybrid-rs` `v0.10.12` @ `5ed1d7e` en `refs/`, local **y portado a `crates/atole-mh`**; `mesh-hybrid` `v0.10.7` @ `ab75d3e` (sin deltas Vega 8 faltantes).
- **ABI / versiones:** ABI 11 / `DXIL_CODEGEN_REV="v11_cg12"` / MHMI v1 / MHPL v1 / `pso_cache` v2; `TRANSLATOR_VERSION=atole-shader-v0.9.2+miss1+wave32cap1`; Agility `1.620.2`; workspace `0.1.0-alpha.1`; pagefile local `6,511 MiB` (recomendado `24,576 MiB`).

## Cambios aplicados en Hito 5 (commiteados en `03ec5dd`)

- **Fase 0 — Port `mesh-hybrid-rs v0.10.12` (`5ed1d7e`) -> `crates/atole-mh`:**
  - `mh-abi/src/codegen.rs` (`DXIL_CODEGEN_REV = "v11_cg12"`, `dxil_cache_dir*`), `mh-dxil` (arena compacta 48 MiB, `K_EMU_VS_PARAMS_OFFSET`, escritura de magics por `tid==0`, guarda `od3` sin OOB), `atole-mh` (pool compacto 96/128 MiB `MESH_HYBRID_SCRATCH_MB`, rutas O(1) `rs_dynamic`, `zero_blob` 512 B, `bundle_dir_for_parity` sobre `dxil_cache_dir`), 2 tests locales en `logic.rs` adaptados al layout 48 MiB/4 MiB/64 KiB, re-exports `mh_abi`/`dxil_cache_dir*` desde `atole-mh`.
- **Bloque 1 — Input, Audio y Flat Frame Pacing:**
  - `crates/atole-core/src/hle/gameinput.rs`: `gameinput.dll` funcional (carga dinámica `xinput1_4.dll`/`xinput9_1_0.dll`, **0 imports estáticos `xinput*.dll`**, fallback teclado/ratón Win32 con foco, `ATOLE_INPUT_SCRIPT`/`LARP_INPUT_SCRIPT` inline + archivo, logging acotado `stage=gameinput_action`).
  - `crates/atole-core/src/hle/audio.rs`: `AcpHal.dll` real (heap APU 32-bit, `SHAPE_CONTEXTS`, cola acotada de comandos/mensajes con ACK inmediato y notificaciones APU seguras; detector `acphal_xma_cmd` — 0 comandos XMA emitidos en arranque/menú).
  - `crates/atole-core/src/frame_clock.rs`: `FrameClock` con `CreateWaitableTimerExW` de alta resolución + spin margin (`600 us`/`1500 us`), `ATOLE_FPS_CAP`, ring fijo de 8,192 muestras (`avg_fps`, `low1_fps`, `med_ms`, `p95_ms`, `p99_ms`, `prep_ms`), conectado a slots 78/80 (`d3d12_host.rs`) y `Present` (`presenter.rs`).
  - Eliminados stubs obsoletos de `acphal`/`gameinput` en `crates/atole-core/src/hle/stubs.rs`.
- **Bloque 2 — Preset y Prewarmer:**
  - `crates/atole-cli/src/main.rs`: `--preset vega8-playable`, `--fps-cap <N>`, `--res <540p|720p|1080p|native>`, `warm-cache`, `--timeout-secs` hasta `1200`, y tests unitarios CLI.
  - `crates/atole-core/src/warm_cache.rs`: valida `<cache_root>/mh_cache/v11_cg12`, headers `MHMI v1`/`pso_cache v2`/`MHPL v1` y `atole_shaders.bin`.
- **Bloque 3 — Fix Bink2, optimización de log I/O y empaquetado limpio:**
  - Fix crash `0xC0000005` en `bink2scarlett.dll+0xc684` (`d3d12_host.rs::mapped_texture_layout`): alineación de `row_pitch` a `256 B` (`D3D12_TEXTURE_DATA_PITCH_ALIGNMENT`) y redondeo `total` a `4096 B` + test unitario `1920x1080` `R8_UNORM` (`row_pitch == 2048` / `0x800`).
  - Optimización medida (`d3d12_host.rs`): cap de logs síncronos en caliente (`cbv_size_adjusted` <= 8, `cbv_shadow_created` <= 16).
  - `scripts/package-release.ps1` + `LICENSE` (copia estándar GNU GPL v3 de `refs/mesh-hybrid-rs/LICENSE`).
- **Bloque 4 — Cierre y documentación:**
  - `Cargo.toml` subido a `0.1.0-alpha.1`; `UPSTREAM.md` actualizado; `docs/releases/v0.1.0-alpha.1.md` redactado con prosa pública limpia.

## Verificación final (sobre `03ec5dd` / `v0.1.0-alpha.1`)

- **Auditoría independiente (2026-12-26, Antigravity `gemini-4-neon-medium`):**
  - `scripts/check-mesh-sync.ps1`: **SYNCED** (`mesh-hybrid-rs` `v0.10.12` @ `5ed1d7e`, `mesh-hybrid` `v0.10.7` @ `ab75d3e`), ambos registrados en `UPSTREAM.md`; los 8 repos en `refs/` están limpios.
  - **Seguridad y anti-DMCA:** 0 rutas privadas, 0 referencias comerciales al título, 0 binarios/dumps/shaders compilados en los archivos rastreados/nuevos.
  - **Correctitud técnica:** **0 hallazgos Crítico/Alto/Medio**; estructuras UMA/memoria acotadas (`FrameStatsRing`, cola `AcpHal` + `admit_global_allocation`, historial/refcount `gameinput`, `mapped_texture_layout` 256 B/4096 B, `ComPtr::from_raw` en `query_adapter_dedicated_vram`), nuevos bloques `unsafe` con `// SAFETY:`, invariantes Vega 8 intactas (wave64, Tier-0, No-DXR, `TopologyCache` fences).
  - `cargo test --workspace`: **PASS** — **988 passed, 0 failed, 9 ignored (41 suites)**.
  - `cargo clippy --workspace --all-targets -- -D warnings`: **PASS** (0 warnings).
  - `scripts/verify-run.ps1 -Mode smoke`: **PASS** (`ATOLE v0.1.0-alpha.1`, `Tier0Indexed`, `Normal`, `wave_lanes=64..64`, `no_dxr=true`).
- `cargo build --release --workspace`: **PASS** (sesión de implementación).
- **Chequeo PE (`target/release/atole-cli.exe`, `8,494,080 B`):** exports exactos `D3D12SDKPath`, `D3D12SDKVersion`; **0 imports estáticos prohibidos** (`d3d12.dll`, `dxgi.dll`, `dxcompiler.dll`, `msvcp140.dll`, `xinput*.dll`).
- `scripts/verify-run.ps1 -Mode bench`: **PASS** (`ATOLE v0.1.0-alpha.1`, `Tier0Indexed`, `Normal`).
- `scripts/package-release.ps1 -Version v0.1.0-alpha.1`: **PASS** — `dist/atole-v0.1.0-alpha.1-win64.zip` (`8.95 MiB`, 211 archivos + `SHA256SUMS.txt`, **0 matches prohibidos**, SHA-256 `fe21ddf6e5055f56521ba314efc43edcaa825057a44109610957b585aa5e718f`).
- **Pruebas reales (`ATOLE_CAPTURE=0`, AC 100%, `--preset vega8-playable`):**
  - 10 min baseline run 1 (`logs/boot-probe-1798266232289.log`, `601.1 s`): `avg_fps=29.71 low1_fps=27.71 med=33.33 p95=33.59 p99=33.85 prep=0.15 ms`, 0 crashes/`pso_failed`/`device_removed`, `52,765` líneas `cbv_size_adjusted` (carrera `432 MiB`).
  - 10 min baseline run 2 (`logs/boot-probe-1798266846492.log`, `601.1 s`): `avg_fps=29.72 low1_fps=28.23 med=33.33 p95=33.61 p99=33.87 prep=0.13 ms`, 0 crashes/`pso_failed`/`device_removed`, `52,803` líneas `cbv_size_adjusted` (carrera `432 MiB`).
  - Post-fix `bink2` + `cbv` throttle + `warm-cache` (`1.36 s`, `shader_cache_entries=6817`) + warm restart activo (`logs/boot-probe-1798267681024.log`, `123.0 s`): `default_local_mb=5585 (99.2%)`, `dxgi_local_usage_mb=6812 / 19646`, `draw_instanced=6,011`, `draw_indexed=10,373`, `gameinput_action` `Y`/`B` OK, `avg_fps=18.43 med=41.31 p95=82.99 p99=95.65 prep=0.09 ms`, `cbv_size_adjusted=8`, `cbv_shadow_created=16` (~61 líneas en los últimos 55 s), 0 crashes/`pso_failed`/`device_removed`.
  - Pasada visual separada: los 2 reintentos post-build (`logs/boot-probe-1798267812033.log`, `logs/boot-probe-1798268170630.log`) cayeron en la carrera de arranque `432 MiB` (`frame-900`/`frame-1200` = `0%` no-negro); último frame visual activo 4K verificado (`captures/frame-3600-1798264165109.bmp`): **`99.89%` no-negro**, `mean_rgb=(32.33, 32.33, 44.29)`.

## Limitaciones conocidas / Hito 6 (`v0.2.0`)

- Al pulsar `(A)` para entrar al mundo abierto el título emite `dstorage_unsupported options=0x200001` (`PAGE_DESTINATION | ZLIB` del streaming pager) seguido de `0x80000003` @ title RVA `0x4ffd879`. Requiere streaming pager + descompresor `BCPack` (fuera del alcance sin detours de `v0.1.0-alpha.1`; **objetivo principal de Hito 6 / `v0.2.0`**).
- Carrera de arranque no determinista (~50%) alrededor de `+18.5 s` (`432 MiB` / `draw_indexed=0`).
- `ATOLE_INTERNAL_RES=720p` exportado como hint de preset; el título aún presenta plano 3840×2160.
- `acphal_xma_cmd=0` en arranque/menú (decodificador XMA diferido hasta que gameplay lo emita).
- `DispatchMesh=0` en pantallas de perfil/menú hasta desbloquear el streaming pager.
- Pagefile local: `6,511 MiB` vs `24,576 MiB` recomendado.

## Siguiente tarea atómica

Hacer `git push` de `feat/hito5-playable-and-release`, crear el tag `v0.1.0-alpha.1` y publicar la release con `gh release create` adjuntando `dist/atole-v0.1.0-alpha.1-win64.zip` + `SHA256SUMS.txt` (usando `docs/releases/v0.1.0-alpha.1.md`). Después abrir **Hito 6** (`v0.2.0`): streaming pager (`PAGE_DESTINATION`) + `BCPack` + resolución interna real + `DispatchMesh > 0` en mundo abierto.

## Historial de handoff

| Fecha | Sesión | HEAD | Resultado |
| :--- | :--- | :--- | :--- |
| 2026-12-25 | Hito 4B OpenCode `deepseek-v4.1-flash` | `e381b10` | Aislado/corregido DEVICE_HUNG; tests 851/0/9. |
| 2026-12-25 | Hito 4C OpenCode `deepseek-v4.1-flash` | `59e9a2f` | Shadows de título, replay vistas colocadas, fallback RT-miss. |
| 2026-12-25 | Auditoría cierre Hito 4B follow-up OpenCode | `0084837`/`dfcc969` | Correcciones UMA/VEH/caché/descriptores; tests 949/0/9. |
| 2026-12-25 | Hito 4D + auditoría Antigravity Gemini Neon (Medium) | `0a17785` | `DEFAULT/LOCAL` 99.6%, watchdog 28734, `pso_failed=0`, `0 device_removed`; tests 953/0/9. |
| 2026-12-26 | Hito 4D follow-up Antigravity Gemini Neon (High) | `c814f5a`/`426b79c` | Resueltos `0x5ebea38`, fence mirror, UMA cache, VB/IB shadow, `rect_list_gs` (**99.90% UI 4K**); tests 963/0/9. |
| 2026-12-26 | Hito 5 Antigravity Gemini Neon (Medium) | `426b79c` + WIP Hito 5 | Port `mesh-hybrid-rs v0.10.12`, `gameinput`/`AcpHal`/`FrameClock`, `--preset vega8-playable`, `warm-cache`, fix 256 B `row_pitch` Bink2, CBV log throttle (>99.98% reducción), `package-release.ps1` (`8.95 MiB`, 0 fugas), PE check 2 exports/0 prohibidos, tests **988/0/9**, `clippy`/`release`/`verify-run bench` PASS. |
| 2026-12-26 | Auditoría Hito 5 Antigravity `gemini-4-neon-medium` | `03ec5dd` | 0 hallazgos Crítico/Alto/Medio; `check-mesh-sync` SYNCED; anti-DMCA/seguridad y 8 `refs/` limpios; tests **988/0/9**, `clippy` 0 warnings, `verify-run -Mode smoke` PASS; listo para `git push`/tag `v0.1.0-alpha.1`. |
