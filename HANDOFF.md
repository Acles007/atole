# HANDOFF

- **Última sesión:** 2026-12-28 | Harness: OpenCode | Modelo: `deepseek-v4.1-flash` (`DeepSeek V4.1 Flash`). **Commits `3a24aff` (código+docs) y este commit de HANDOFF publicados con push a `origin/feat/hito6-dstorage-pager-and-dispatchmesh`**.
- **Rama y base:** `feat/hito6-dstorage-pager-and-dispatchmesh` (base `d65a289`, HEAD `3a24aff` + este commit de docs). Dependencia pineada en `Cargo.toml`/`Cargo.lock` a **`mesh-hybrid-rs v0.10.16` @ `016c66291c07eed67da0e327cc4f22c9712737be`** (`opus-pure 0.2.7` intacto, sin `[[patch.unused]]`; `Cargo.lock` restaurado al pin Git y validado con `cargo metadata --locked`). `.cargo/config.toml` local sigue gitignored. **`refs/` intacto** (`v0.10.13` @ `b4b3e8f`): `scripts/check-mesh-sync.ps1` reporta `OUTDATED` únicamente porque `refs/` no se sincroniza; `local HEAD` coincide con el pin `v0.10.16` (`016c662`).

## Progreso de la sesión

1. **Bloque 1 — pin `v0.10.16`:** `Cargo.toml` actualizado al tag `v0.10.16`; `Cargo.lock` regenerado y restaurado a las líneas `source = git+...tag=v0.10.16#016c662...` de los cuatro crates `mh-*`, con `opus-pure 0.2.7` intacto. Auditoría de integración frente a `v0.10.13`–`v0.10.16` (`DXIL_CODEGEN_REV=v11_cg14`, `TOPO_CACHE=auto`, `BARRIER_FUSION=on`, `MAX_INFLIGHT=12`, `SCRATCH_MB=96`, gate `vs_mode_blocker`, `align_vs_output_signature`, scratch `FALLBACK` ordenado por barreras sin sleeps).
2. **Bloque 2 — integración in-process completa (`crates/atole-mh` + `atole-core`):**
   - `atole-mh::tuning::MeshTuning` tipado con defaults de producción (`TOPO_CACHE=auto`, `BARRIER_FUSION=on`, `MAX_INFLIGHT=12`, `SCRATCH_MB=96`, `CAPTURE=0`), precedence `ATOLE_MH_SCRATCH_MB` → `MESH_HYBRID_SCRATCH_MB`, clamp `72..512`. `RuntimeConfig.mesh_tuning` lo expone y `MeshBridge::init` lo aplica antes de `mh_emu::init`.
   - Presupuesto UMA compacto: `uma_memory_plan` usa el pool real de `96 MiB` (`749` slots FAST, `K_SCRATCH_TOTAL=72,417,536 B`), `total=192 MiB` (scratch `96` + upload `32` + topo `64`) frente a `435 MiB` legacy → ahorro `243 MiB`; `stage=mesh_memory_plan` registra `scratch_pool_mb=96 scratch_mib=96 fast_slots=749 total_mib=192 legacy_total_mib=435 saved_mib=243`. Preset `vega8-playable` fija `ATOLE_MH_SCRATCH_MB=96`, `MESH_HYBRID_SCRATCH_MB=96`, `MESH_HYBRID_TOPO_CACHE=auto`, `MESH_HYBRID_BARRIER_FUSION=on`, `MESH_HYBRID_MAX_INFLIGHT=12`, `MESH_HYBRID_CAPTURE=0`, `ATOLE_CAPTURE=0`; `verify-run.ps1` fuerza `MESH_HYBRID_CAPTURE=0` en `smoke`/`bench`.
   - Ciclo de vida/hooks: fences internas del engine (`slot 36`) devuelven `ID3D12Fence` PC crudo dentro de llamadas `mh-emu` (corrige el AV en `ExecuteCommandLists`); `mh_bridge` traduce/registra root signatures generadas por `atole` (variantes `space 999` gfx/compute) y el `pipeline_stream_impl` de consola traduce el stream Mesh (`MS/PS/AS` + root signature host) pasando el PS real a `align_vs_output_signature`; `console_list` rastrea IB/VB/root VA/root tables en espacio host para que la restauración emulada sea válida; `translate_barrier_groups` usa `subresource=0` en buffers (evita `E_INVALIDARG`/retirada); `mh_bridge` mantiene el estado host-space y la restauración tras draws emulados.
   - Caché y arranque offline: `host_flags_digest` incluye `dxil_codegen_rev=v11_cg14` (invalida `atole_shaders.bin` de `v11_cg12`/`v11_cg13`); caché mesh resuelta estrictamente fuera del repo (`<ATOLE_CACHE_DIR>/mh_cache`, o `MESH_HYBRID_CACHE_DIR` validado por `policy::ensure_outside_repo`); `warm-cache --capture-log <DIR> [--shader-dir <DIR>]` precarga PSOs capturados en frío con la API pública `mh-emu::cache::convert_or_load_bundle` en `v11_cg14` sin `d3d12.dll`.
   - Política AMD Vega 8 preservada (`skip_shadow_mesh=far`, `wave64_native=true`, `no_dxr=true`, `glass_prepass=false`, watchdog UMA) y telemetría estructurada `dispatch_mesh_summary` (`dispatch_mesh_total`, `indirect_mesh_total`, `fast_count`, `fallback_count`, `emulated_false`, `scratch_alloc_failed`, `driver_pso_failure`, `topo_cache_hits`, `topo_cache_misses`, `fused_batches`, `codegen_rev=v11_cg14`) volcada en el resumen periódico del presenter; clasificación FAST/FALLBACK por PSO (`atole-mh::variant`) alineada con el gate `v0.10.16`.
   - Diagnósticos temporales de la sesión anterior (hooks/volcados de Hito 6) **preservados** en `d3d12_host.rs`, `console_list.rs`, `mh_bridge.rs`, `presenter.rs`, `hle/events.rs`, `hle/xmem.rs`, `title_probe.rs`, `dxil_validation.rs`. En el cierre 2026-12-28 los sondeos SRV/CBV (`srv_view_removed`/`cbv_view_removed`) quedan gateados por `trace_device_removal_enabled()` (sin llamadas COM cuando `ATOLE_TRACE_DEVICE_REMOVAL` no está activo).
3. **Bloque 3 — tests sintéticos (sin shaders propietarios):**
   - `atole-mh`: 12 tests PASS (tuning, constantes `v11_cg14`/749 slots, clasificación FAST/FALLBACK con DXC, bridge helpers).
   - `atole-core` nuevos tests GPU reales con Debug Layer `0/0`:
     - `gpu_fallback_pso_linkage_and_pixels_v01016`: MS wave-bloqueado + PS con `TEXCOORD9` forzado a `r6.w`; PSO `gfx_fallback` con `driver_pso_failure` delta 0, píxeles exactos `[55,77,99]`, FALLBACK clasificado, además valida registro de root signature host-plan.
     - `gpu_scratch_cross_cl_reuse_96mib_v01016`: 8 CLs cerradas sin enviar × (15 `DispatchMesh` directos + `ExecuteIndirect` max 10) con pool 96 MiB (`749` slots); `scratch_alloc_failed=0`, `emulated_false=0`, `indirect_skip=0`, `scratch_clamped=0`, retiro por fence y Debug Layer `0/0`.
     - `gpu_console_list_coexistence_state_restore_v01016`: en una misma command list de consola `DrawIndexedInstanced → DispatchMesh (FALLBACK) → DrawIndexedInstanced → DispatchMesh (FAST) → DrawIndexedInstanced` con root signature, PSO, topología, descriptor heaps e index buffer; píxeles exactos en 5 columnas, stage flags restaurados a `(false,false)` y Debug Layer `0/0`.
   - Caché: `warm_cache_initializes_cold_dir_and_counts_bundles`/`warm_cache_preserves_existing_old_dirs_and_is_idempotent`/`warm_cache_prepares_captured_shaders_offline_v11_cg14` PASS; invalidación de `v11_cg12`/`v11_cg13` y warm restart offline verificados.
   - Tests Hito 6 preservados: `wrapped_texture_gpu_va_returns_title_va_only_for_mapped_textures`, `map_destination_commits_placeholder_window_pages` y toda la suite PASS; sin `STATUS_ACCESS_VIOLATION` (`0xc0000005`).

## Estado de compuertas y bloqueo actual (Gates 2 y 4)

- Gate 1 (DirectStorage/pager) y Gate 3 (resolución real) **cumplidas**.
- Gates 2 (`DispatchMesh > 0`) y 4 (visual 3D + capture-off) **no cumplidas todavía**: sigue pendiente la retirada de dispositivo D3D12 (`DXGI_ERROR_INVALID_CALL`, `0x887A0001`) a los ~182 s / frame ~4290, ~23 s después de `ingame_tick`, antes del primer `DispatchMesh`. Ahora el árbol queda respaldado por `mesh-hybrid-rs v0.10.16` (fence PC cruda para el engine, VA/handles host-space, barrera legacy de buffer corregida, stream Mesh de consola traducido, root signatures host registradas y tests sintéticos D3D12 `0/0`).
- Diagnósticos de Hito 6 commiteados como opt-in (`ATOLE_TRACE_DEVICE_REMOVAL`/`ATOLE_TRACE_ALLOC_RANGE`/etc.); retirar o podar antes del cierre definitivo del hito y decidir si se conserva la ampliación de `info_queue_messages` en `dxil_validation.rs`.
- Nota: `scripts/check-mesh-sync.ps1` compara contra `refs/` (`v0.10.13`); no se actualizó `refs/` por la regla expresa de no modificarlo.

## Verificación (ejecutada tras los cambios finales)

- `powershell -ExecutionPolicy Bypass -File scripts/check-mesh-sync.ps1`: `mesh-hybrid-rs` local HEAD `016c662` = pin `v0.10.16`, `refs/` `b4b3e8f` → estado `OUTDATED` solo por `refs/` sin tocar (local coincide con el pin y `UPSTREAM.md` registrado).
- `cargo check --workspace --all-targets`: PASS (exit 0).
- `cargo test --workspace`: **808 passed, 0 failed, 9 ignored** (`atole-core`: 367 passed, 1 ignored; sin `0xc0000005`).
- `cargo clippy --workspace --all-targets -- -D warnings`: PASS (0 warnings).
- `cargo build --release --workspace`: PASS.
- `powershell -ExecutionPolicy Bypass -File scripts/verify-run.ps1 -Mode smoke`: PASS (exit 0); bootstrap imprime `mesh_runtime_config topo_cache=auto barrier_fusion=1 max_inflight=12 scratch_mb=96 capture=0 codegen_rev=v11_cg14` y flags `mesh_scratch_mb=96 mesh_codegen_rev=v11_cg14`.
- `git status -s refs/`: vacío.

## Verificación (cierre 2026-12-28, tras el ajuste de gateo de diagnósticos)

- `cargo test --workspace`: **808 passed, 0 failed, 9 ignored** (`atole-core`: 367 passed, 1 ignored; sin `0xc0000005`).
- `cargo clippy --workspace --all-targets -- -D warnings`: PASS (0 warnings).
- `cargo build --release --workspace`: PASS.
- `powershell -ExecutionPolicy Bypass -File scripts/verify-run.ps1 -Mode smoke`: PASS (exit 0; 808 passed / 0 failed / 9 ignored dentro del script; bootstrap con `codegen_rev=v11_cg14`, `scratch_mb=96`, `capture=0`).
- `cargo metadata --locked --format-version 1` sin el override local: PASS (exit 0); `Cargo.lock` con `source = git+https://github.com/Acles007/mesh-hybrid-rs?tag=v0.10.16#016c662...` en los cuatro crates `mh-*`.
- `git status -s refs/`: vacío.

## Cierre de sesión 2026-12-28 (revisión, commit y push)

- Revisión integral del working tree (subagentes `explore` sobre código y docs/build): 0 rutas locales/privadas ni nombres del título en el diff; `refs/` intacto; `Cargo.lock` alineado al pin Git y validado con `cargo metadata --locked`.
- `docs/development/hito6_report.md`: la sección 2026-12-28 se había guardado en Windows-1252; reescrita en UTF-8 estricto (sin U+FFFD) y quitados los nombres de logs locales de las notas de 2026-12-26/27.
- Ajuste de hot path en `d3d12_host.rs`: `srv_view_removed`/`cbv_view_removed` sólo muestrean `GetDeviceRemovedReason`/descripción de recurso si `trace_device_removal_enabled()` (antes hacían llamadas COM por cada SRV/CBV).
- Hallazgos no bloqueantes para la próxima sesión: `atole-mh::variant` crece sin eviction por PSO; `title_va_in_pager_window` lee RVAs fijos sin validar límites del `main_image`; `MeshBridge::init`/tests de `mesh.rs` no toman `TEST_MESH_ENV_LOCK`; `set_root_va_core` resuelve sombras antes del early-out de emulación; fallo parcial posible en `ensure_mapped_destination` si `host_virtual_alloc2` falla tras `VirtualFree`; `warm_cache::prepare_captured_shaders` parsea JSON por subcadenas; los presupuestos de sombras (~3 GiB CPU acumulados) conviene medirlos en UMA.
- Commits: `3a24aff` (feature+docs) y este commit de HANDOFF; push a `origin/feat/hito6-dstorage-pager-and-dispatchmesh` (rama nueva en origin).

## Siguiente tarea atómica

Aislar la llamada D3D12 inválida que retira el dispositivo a los ~182 s (frame ~4290) tras `ingame_tick`, ahora con el árbol respaldado por `mesh-hybrid-rs v0.10.16`: repetir con `ATOLE_D3D12_DEBUG=1` para volcar los mensajes de la debug layer (`info_queue_messages`), y/o ampliar `check_device_removed` alrededor de `ClearRenderTargetView`/`ClearDepthStencilView`/`OMSetRenderTargets`/`ResourceBarrier`/`SetPipelineState`/`SetGraphicsRoot*`/`IASet*`/draws/copias/heaps. Corregir la causa en `atole-core` y verificar `DispatchMesh > 0` (`dispatch_mesh_summary` con `codegen_rev=v11_cg14`), 0 `device_removed`, captura visual 3D no negra y corrida capture-off cronometrada. Después retirar o podar los diagnósticos opt-in, restaurar `Cargo.lock` al pin Git (validando con `cargo metadata --locked`), ejecutar tests/clippy/build/smoke completos y actualizar `docs/development/hito6_report.md`/`UPSTREAM.md`/`HANDOFF.md`. Los diagnósticos de retirada (`check_device_removed`, `srv_view_removed`/`cbv_view_removed`) se activan con `ATOLE_TRACE_DEVICE_REMOVAL=1` y ya no tienen coste COM cuando están apagados. Al cerrar, commit firmado y push a la rama ya publicada (según indicación del usuario).
