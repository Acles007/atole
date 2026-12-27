# HANDOFF

- **Última sesión:** 2026-12-26 | Harness: Antigravity | Modelo: `gemini-4-neon-medium` (`Gemini Neon (Medium)`) — **Sesión Auditora independiente** de Hito 6 (sobre WIP de OpenCode `deepseek-v4.1-flash` + Antigravity). Commit firmado **`4920987`**. Listo para `git push` humano (sin push ejecutado).
- **Rama y base:** `feat/hito6-dstorage-pager-and-dispatchmesh` (base `d65a289`, commit auditado `4920987`). `refs/` intacto y limpio. `Cargo.lock`: pin `mesh-hybrid-rs v0.10.12` + `opus-pure 0.2.7` (sin `[[patch.unused]]`).
- **Compuertas:** Gate 1 (DirectStorage/pager, pasar `0x4ffd879`) y Gate 3 (resolución real) **cumplidas**; Gates 2 (`DispatchMesh > 0`) y 4 (visual 3D + captura) **no**. Detalle en `docs/development/hito6_report.md`.

## Auditoría independiente (`4920987`)

- **`scripts/check-mesh-sync.ps1`:** `mesh-hybrid-rs` (`refs/` `v0.10.13` @ `b4b3e8f`, pin `v0.10.12` @ `5ed1d7e`) y `mesh-hybrid` (`v0.10.7` @ `ab75d3e`) ambos `SYNCED` y registrados en `UPSTREAM.md`; los 8 clones en `refs/` están limpios.
- **Seguridad y anti-DMCA:** 0 rutas privadas, 0 referencias al nombre comercial del título, 0 dumps/shaders compilados (`bcpack-tables.bin` es la tabla de 77,982 B whitelisted en `.gitignore` y atribuida a VODKA `v0.9.2` en `UPSTREAM.md`); paridad completa en `UPSTREAM.md` para los 36 archivos.
- **Hallazgos corregidos (0 Crítico/Alto, 3 Medio + 1 Bajo):**
  1. **Medio — carrera en test (`console_list.rs`):** `refcount_add_ref_and_release_reach_zero_and_unregister` falló en el primer `verify-run -Mode smoke` por reutilización de dirección de heap en el registro global bajo ejecución paralela. Corregido con `TEST_WRAPPER_LOCK` en los 4 tests que usan `TestWrapper::new`.
  2. **Medio — FFI sin `catch_unwind` (`console_queue.rs`):** `copy_page_mappings` (slot 29) envuelto en `catch_unwind(AssertUnwindSafe(...))` devolviendo `E_FAIL` con `stage=console_queue_panic slot=29`.
  3. **Medio — `Cargo.lock` con `[[patch.unused]]`:** eliminadas las 4 entradas locales `[[patch.unused]]` de `0.10.13`, dejando solo la adición de `opus-pure 0.2.7` y el pin Git `v0.10.12`.
  4. **Bajo — `// SAFETY:` faltantes:** añadidos en `memory.rs` (`GetCurrentProcess`), `title_probe.rs` (`note_state_change`), `pager_trace.rs` (`install_one`) y `hle/xgamesave.rs` (test `count_blobs`).
- **Nota no bloqueante (deuda previa):** existen bloques `unsafe` heredados de ports de `refs/vodka` (`bcpack.rs`, `console_list.rs`, `pager_trace.rs`, `resolution.rs`) sin `// SAFETY:` por cada línea interna; los 4 puntos recién añadidos quedaron cubiertos.
- **Vega 8 / UMA:** `Tier0Indexed`, Agility `1.620.2`, `wave_lanes=64..64`, `no_dxr=true`, `glass_prepass=false`, `skip_shadow_mesh=far`, watchdog `Normal`; ciclo de vida de páginas físicas XMem (`XMemFreePhysicalPages`, `detach_views_in_range`) y COM `Release` verificados.

## Cambios clave incluidos en `4920987`

- **Previo Hito 6:** `xg.rs`/`d3d12_host.rs` (allocation footprint, arregla `0x4ffd879`), `console_list.rs`/`console_queue.rs`/`xmem.rs` (`CopyMemoryX`/`CopyPageMappingsBatchX`), `memory.rs`/`presenter.rs` (`fast_range_readable`, `queues_currently_idle()`), `xstore.rs` (7 tests), `apu.rs` (`opus-pure`, 6 tests), `dstorage.rs`, `bcpack.rs`, `resolution.rs`, `api_stats.rs`.
- **Cierre Hito 6:**
  - `crates/atole-core/src/hle/speech.rs` (2 tests) + `hle/xgamesave.rs` + `hle/xgamesave/{layout,order}.rs` (3 tests) + `storage::saves_root()` + registro en `hle/mod.rs` y `hle/xgameruntime.rs`: **0** warnings `xgameruntime_query ... implemented=false` restantes; `xgamesave_init`/`xgamesave_enum` responden `S_OK`.
  - `crates/atole-core/src/title_probe.rs`: modo `ATOLE_TRACE_TITLE=state` (polling read-only de `state`/`step`/`done_flag` + solo probes fríos, sin detour de pager/video).
  - `crates/atole-core/src/presenter.rs`: `stage=frame_dump` registra `planes={planes} resource=0x{addr:x}`.
  - Docs actualizadas: `docs/development/hito6_report.md`, `UPSTREAM.md`, `HANDOFF.md`.

## Evidencia y verificación (post-parches)

- `cargo test --workspace`: **789 passed, 0 failed, 9 ignored**.
- `cargo clippy --workspace --all-targets -- -D warnings`: **PASS** (0 warnings).
- `scripts/verify-run.ps1 -Mode smoke`: **PASS** (exit 0; `Tier0Indexed`, Agility `1.620.2`, `wave_lanes=64..64`, `no_dxr=true`, watchdog `Normal`).
- **Capture-off 110 s** (previo, sin cambios en hot path): `ATOLE_CAPTURE=0`, `ATOLE_TRACE_TITLE=1`, `--preset vega8-playable --res 720p`: 0 `device_removed_reason`, 0 `queue_idle_wait_timed_out`, 0 `pso_failed`, med 33.33 / p95 33.74 / p99 34.10 ms.
- **Captura visual 100 s** (`ATOLE_CAPTURE=1`, `ATOLE_TRACE_TITLE=0`, `A` hasta 50 s): **7/7 frames consecutivos sin parpadeo** (`2198..2204`, `nonblack_pct=99.60`, `mean=35.79,35.79,47.49`) mostrando la **página 1 de un asistente inicial de 3 páginas** (`• ◦ ◦`, `CONTINUAR (A)`).
- **Walkthrough 145 s** (`ATOLE_CAPTURE=1`, `ATOLE_TRACE_TITLE=state`, `A/DOWN/START`): `planes=1` y mismo `resource` en todos los frames (descarta multi-plane `PresentX`).

## Hallazgo / bloqueo actual (Gate 2/4)

- `state=13` tras el vídeo introductorio **no** es un loader colgado: es un asistente inicial interactivo de 3 páginas (`A` y `DOWN` disparan clics de audio Opus ~120–280 ms después).
- Sin embargo:
  1. `ATOLE_TRACE_TITLE=1` (detours calientes) produjo `frame=2200` negro (`0,0,0`); incluso con `ATOLE_TRACE_TITLE=0`/`state`, corridas idénticas dieron `0,0,0` en `frame=2180/2220` frente a `99.60%` en `2198..2204`.
  2. En 2 corridas limpias independientes, el **3.er `A` (`A #3`)** pasó la salida a **gris sólido `63,63,63`** durante ~5–7 s (`2920/3050` y `2760`) y luego volvió a **`0,0,0`** (`3150`/`2940`), sin salir de `state=13` (`render_phases_create`/`ingame_tick`/`dispatch_mesh` siguen en 0).
- Quedan stubs `chad.dll` (`XDspConnectWithMaximumStreamLimit` llamado, aún sin activate/submit) y el shadow de texturas colocadas no refresca planos Bink.

## Siguiente tarea atómica

Diagnosticar por qué la salida alterna entre `0,0,0`, la página 1 del asistente (`99.60%`) y gris sólido `63,63,63` tras `A #3` (con `planes=1` y mismo `resource` descartados): inspeccionar qué pass/clear o shader (`ps_barycentrics_fallback` / `console_placed_view_shadow_capped` / clear del RT principal) escribe el backbuffer presentado en `state=13`, y comprobar si el asistente ya terminó pero la transición/render falla en vez de seguir esperando input. Luego cerrar Gate 2 (`mesh_dispatch_emulated > 0`) y Gate 4 (frame 3D no negro + corrida capture-off). **Rama limpia y lista para `git push` humano.**
