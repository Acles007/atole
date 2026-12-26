# HANDOFF

- **Última sesión:** 2026-12-26 | Harness: OpenCode | Modelo: `deepseek-v4.1-flash` (auditoría independiente + commit Prompt B).
- **Rama y base:** `fix/startup-432mb-race-and-black-flicker` (creada desde `5bf7335`). Trabajo de código+docs en `43b029f` y `HANDOFF.md` en `b06aa04`; **rama publicada** en `origin/fix/startup-432mb-race-and-black-flicker` (push 2026-12-26). `refs/` sin tocar; `Cargo.lock` restaurado al pin `mesh-hybrid-rs v0.10.12`.

## Cambios aplicados (commiteados)

- `crates/atole-core/src/d3d12_host.rs`:
  - `hook_frame_wait`: reloj de eventos de frame simplificado según invariante de VODKA; solo el poll de origen (`kind=0`) emite/avanza el token de frame (respetando `TOKEN_ON_TIMEOUT`), los demás tipos conservan el token recibido. Eliminado el drenaje síncrono `wait_all_queues_idle()` por frame desde el hook.
  - Hot path de PSO: `stage=shaders_summary` pasa a periódico (primeros 4 y luego cada 256 PSOs); `stage=shader_cached` muestreado (primeros 8 y luego cada 1024) para dejar de serializar los workers en el mutex global de runtime + log síncrono.
- `crates/atole-core/src/presenter.rs`:
  - Timeout de espera del fence ya no reutiliza allocator/command list ni reintenta Present en esa llamada: se omite el Present y se reintenta la espera en la siguiente.
  - El recurso fuente del plano se mantiene con `AddRef` hasta confirmar el fence de la copia GPU; el presenter sigue la cola de consola pasada a Present; validación de `sample_desc.count`/array/mips y del slot de `ExecuteCommandLists`; reset de arenas y cosecha de shadows retiradas movidos a Present tras fence + colas idle.
  - Auditoría: `AddRef` del recurso fuente **antes** de `ExecuteCommandLists` (si falta el slot se libera sin enviar nada) y barrera `needs_idle_drain` si falla `Signal` para no reciclar allocator/command list ni liberar la fuente hasta drenar todas las colas; sin cambios en shaders, Tier-0, wave64 ni `TopologyCache`.
- `docs/development/hito4_report.md`, `UPSTREAM.md`: nueva sección/fila con evidencia, cambios y resultados (sin rutas locales ni nombres privados; tabla y guiones normalizados).

## Evidencia y verificación (capture-off salvo indicación)

- Causa raíz observada: en ejecuciones malas el título se detenía en el mismo límite de lote de PSOs (~53,700 graphics / ~180 mesh), con los 5 workers aparcados en semáforos del título y sin hilo dentro del hook host; el hilo de frame/present dejaba de despertar los semáforos de PSOs y en el dump quedaba dentro de `hook_frame_wait -> wait_all_queues_idle`. Además los workers se serializaban en el mutex global del hook (4/5 bloqueados en `Mutex::lock_contended` en dumps buenos).
- `cargo test --workspace`: **743 passed, 0 failed, 9 ignored**.
- `cargo clippy --workspace --all-targets -- -D warnings`: **PASS** (0 warnings).
- `cargo build --release --workspace`: **PASS**.
- `scripts/verify-run.ps1 -Mode smoke`: **PASS** (`Tier0Indexed`, Agility `1.620.2`, wave64 `64..64`, `no_dxr=true`, `skip_shadow_mesh=far`, watchdog `Normal`).
- 10/10 probes consecutivos de 29 s cruzaron la barrera de PSOs (`pso_created` 57,035-57,099).
- **5/5 arranques consecutivos de 80 s:** `pso_created=57,823` en todos, `draw_indexed=748-3,962`, `draw_instanced=3,348-4,368`, `default_local_mb=1,961`, 0 `present_fence_timeout`, 0 `present_skipped`, 0 `queue_idle_wait_timed_out`, 0 `present_failed`/`pso_failed`.
- **Pasada visual separada (`ATOLE_CAPTURE=1`, frames `1300..1304`, 80 s):** 5 frames consecutivos 3840x2160 con `nonblack_pct=99.90%` y `mean_rgb=(32.33,32.33,44.30)` idéntico, 0 frames negros, 0 esperas/saltos de dump; `draw_indexed=3,864`, `pso_created=57,823`.
- **Auditoría independiente (2026-12-26):** `scripts/check-mesh-sync.ps1` con `mesh-hybrid-rs` (`refs/` `v0.10.13`, pin Cargo `v0.10.12`) y `mesh-hybrid` (`v0.10.7`) en estado `SYNCED` y registrados en `UPSTREAM.md`; escaneo de privacidad/anti-DMCA limpio y `refs/` intacto; 0 hallazgos Crítico/Alto, 1 Medio (reciclado del allocator/fuente si falla el `Signal` del fence) y 1 Bajo (formato de tabla/guiones en docs) corregidos y re-verificados: `cargo test --workspace` **743 passed / 0 failed / 9 ignored**, `cargo clippy --workspace --all-targets -- -D warnings` **PASS**, `scripts/verify-run.ps1 -Mode smoke` **PASS** (`Tier0Indexed`, Agility `1.620.2`, wave64 `64..64`, `no_dxr=true`, watchdog `Normal`).
- **Prueba de arranque (release, capture-off, `--boot-probe --preset vega8-playable --timeout-secs 60`, 2026-12-26):** `pso_created=57,823`, 1,140 `present` (`hr=0`), `draw_indexed=841`, `draw_instanced=3,255`, `default_local_mb=1,961`, `shaders translated=212 cached=112,232`, 0 `present_fence_timeout`/`present_skipped`/`queue_idle_wait_timed_out`/`present_failed`/`pso_failed`; `timed_out=true` por el límite acotado de 60 s (`last_stage=present`).

## Limitaciones / notas

- Menú/UI alcanzados en 80 s; streaming de mundo abierto, resolución interna real, BCPack y `DispatchMesh > 0` siguen pendientes.
- `wait_all_queues_idle` sigue ejecutándose dentro de Present antes del reset de arenas; los tipos bloqueantes de espera de frame se pacen en Present, no con el reloj completo de VODKA.
- La instrumentación temporal de diagnóstico (wrappers `hle/waits.rs`, trazas en `xasync/xuser/console_fence/console_queue/events`) fue revertida; solo quedan los dos archivos de código y los tres docs modificados.

## Siguiente tarea atómica

**Prompt C: DirectStorage streaming pager + BCPack + resolución real + DispatchMesh > 0.**
