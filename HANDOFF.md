# HANDOFF

- **Última sesión:** 2026-12-25 | Harness: OpenCode | Modelo: `deepseek-v4.1-flash` (Hito 4C: shadows de memoria de título, replay de vistas colocadas y fallback RT-miss del traductor; commit atómico, sin push)
- **Rama y commits:** `feat/hito4a-swapchain-descriptors` sobre `main` @ `ece7426`; **HEAD:** `59e9a2f` (Hito 4C) sobre `538d305`/`e381b10` (Hito 4B). **Sin push**
- **Objetivo activo:** **Hito 4C** — diagnosticar/corregir frames negros. **Resuelto:** 0 `DEVICE_HUNG`/device removal (incluido el `0x887a0001` introducido y corregido durante la sesión), shadows de memoria de título en root CBV/SRV, vertex/index, CBV views y SRV de buffer promovidos; replay de vistas colocadas de textura con VA base exacta; 4 de los 5 compute shaders `CS_TraceShadowRays*` ya traducen. **Pendiente:** los frames presentados (1–4) siguen **negros** (`nonblack_pct=0.00`).
- **Chequeo obligatorio `mesh-hybrid`:** `mesh-hybrid-rs` `refs/`/portado = `v0.10.9` @ `52e6e77`; el checkout local declara `v0.10.10` @ `8e6ee29` (fix visual regression, ExecuteIndirect scratch, 25+ submission DEVICE_HUNG) → `check-mesh-sync.ps1` = **OUTDATED**, delta **no portado** (`refs/` sin tocar); `mesh-hybrid` `refs/`/local = `v0.10.7` @ `ab75d3e` (SYNCED). ABI 11 / MHMI v1 / MHPL v1 / `pso_cache` v2.

## Causa raíz y cambios (commit `59e9a2f`)

- **Datos de buffers ausentes (frames negros):** los recursos host creados por `CreateResourceAtAddress` nunca se rellenaban desde la memoria de título (el `clear` de `CreateCommittedResource` es `pOptimizedClearValue`), así que root CBV/SRV, vertex/index buffers, CBV views y SRV de buffer promovidos leían ceros. Nuevo cache UPLOAD acotado (`MAX_TITLE_SHADOW_BYTES=128 MiB`, `1024` entradas, `32 MiB`/entrada, `64 KiB` CBV) refrescado en cada bind, cableado en `set_root_va_core` (CBV/SRV; UAV nunca), `list_ia_set_vertex_buffers`/`list_ia_set_index_buffer` con validación de rango, `hook_create_constant_buffer_view` y `buffer_view_record_aux` (SRV no-UAV).
- **Vistas colocadas `result=null`:** se crean antes de registrar su backing y quedaban nulas para siempre. Cola pendiente acotada (256, dedup por slot) con replay al registrar. El replay exige **VA base exacta** y recurso no-buffer: la coincidencia por rango re-ejecutaba vistas de textura sobre el rango de un buffer ajeno y provocaba `CreateShaderResourceView` inválido + `device_removed_reason hr=0x887a0001` (detectado y corregido en la sesión). Las vistas cuya VA está en memoria virtual de título y nunca pasa por `CreateResourceAtAddress` siguen `null` (4 vistas observadas).
- **5 compute shaders rechazados (`a_descriptor_read_only_as_data_is_not_supported`):** son las variantes `CS_TraceShadowRays*` leyendo un descriptor de vista de estructura de `ResourceHeap` como dato (walk BVH software). Bajo política sin DXR/RT-miss (`sites::missed()`), `descriptor_data` (`atole-shader/src/emit/lower.rs`) pone a cero los SGPR destino en vez de rechazar. 4 de 5 traducen ya; `Full` (`dbdbf36298727135`) pasa a un rechazo posterior (`a_lane_mask_holding_lanes_elsewhere_read_as_data_is_not_supported`, `0xae80`). Caché existente válida (antes fallaban y no se cacheaban); `TRANSLATOR_VERSION` sin cambios.
- **Diagnóstico (sólo con `ATOLE_TRACE_MESH_HOOKS`, acotado):** color de `clear_rtv` (`[0,0,0,0]`), viewport/scissor (3840×2160 completos), `clear_dsv` (0 llamadas), dirección/dim/fmt de vistas colocadas y pendientes, primeras palabras de los shadows de memoria de título, trazas `root_va_shadow`/`vb_shadow`/`ib_shadow`, `texture_replayed` en el resumen.
- **Verificado en traza:** el presenter copia el mismo recurso 3840×2160 que reciben los draws; los shadows copian datos reales no nulos (vértices full-screen -1/1, matrices 1.0); desenlazar el DSV en prueba temporal no cambió el resultado negro; tras 4 offsets rotatorios de 32 MiB el presupuesto de shadows de root SRV se agota (fallback a VA host sin datos).
- **Docs:** `docs/development/hito4_report.md` (sección Hito 4C), `docs/development/shader-cache.md` (cambio de traductor y validez de caché), `UPSTREAM.md` (fila 2026-12-25 local).

## Verificación ejecutada (árbol final = commit `59e9a2f`)

- `cargo build --release --workspace`: **PASS**.
- `cargo test --workspace`: **PASS** — 239 en `atole-core` (+tests nuevos), 345+34 en `atole-shader`, resto de suites ok; 0 fallos.
- `cargo clippy --workspace --all-targets -- -D warnings`: **PASS**.
- `scripts/verify-run.ps1 -Mode smoke`: **PASS**.
- **Pasada A capture-off 60 s** (`ATOLE_CAPTURE=0`, `MESH_HYBRID_CAPTURE=0`, sin traza ni debug): **0 `device_removed_reason`, 0 `queue_idle_wait_timed_out`, 0 `present_failed`, 0 `memory_watchdog_abort`**; 27 shaders nuevos traducidos, 102,837 hits de caché; 1 PSO failure (`dbdbf36298727135`, lane-mask); ~52,393 PSOs creados; vivo hasta timeout.
- **Traza** (`ATOLE_TRACE_MESH_HOOKS=1`, capture-off, 10–30 s): 7 presents, 6 `DrawInstanced` (vc=3), viewports/scissors 3840×2160, 0 `clear_dsv`, shadows con datos reales; 0 device removal/timeouts; `title_shadow_root_srv_capped`/`title_shadow_capped` tras 4 offsets; 4 vistas de textura pendientes sin backing.
- **Pasada B** (`ATOLE_CAPTURE=1`, `--dump-frame-on-present 1,2,3,4`, 20 s): frames 1–4 volcados 3840×2160 24-bit en `captures/`, **todos negros** (`nonblack_pct=0.00`, mean `0,0,0`); 0 device removal/timeouts/present failures.

## Bloqueos/limitaciones conocidas

- **Frames negros:** el título sigue en precompilación de compute PSOs (~52k PSOs; ~27 shaders nuevos por corrida de 60 s) y los draws full-screen de arranque al recurso presentado producen negro. Sospechas siguientes: (a) texturas colocadas en memoria virtual de título sin recurso host (nunca pasan por `CreateResourceAtAddress`); (b) agotamiento del presupuesto de shadows de root SRV con offsets rotatorios; (c) detalles de salida/binding del pixel shader más allá de depth.
- **1 compute shader rechazado:** `CS_TraceShadowRays Full` (`dbdbf36298727135`) por `a_lane_mask_holding_lanes_elsewhere_read_as_data_is_not_supported` en `0xae80`.
- **Límites de los fixes:** el shadow de root SRV trunca a 32 MiB y el presupuesto total de 128 MiB no tiene evicción (fallback a VA sin datos); el replay de vistas colocadas sólo cubre registros de `CreateResourceAtAddress`; los mapas de registros/registrado title-VA siguen sin poda; `cargo fmt --all -- --check` sigue fallando por deuda preexistente. No se tocó `refs/`, pagefile ni saves/cachés del título; sin push.

## Siguiente tarea atómica

1. Resolver los frames negros: (a) dar backing/subida a las vistas colocadas de textura cuya VA vive en memoria virtual de título (sin `CreateResourceAtAddress`); (b) evitar el agotamiento del presupuesto de shadows de root SRV con offsets rotatorios (evicción/estrategia acotada); verificar con muestras de traza y BMPs de Pasada B.
2. Cerrar el rechazo restante `CS_TraceShadowRays Full` (lane-mask como dato) en `atole-shader` y continuar la precompilación de compute PSOs (calentando caché entre corridas) hasta observar render real y `DispatchMesh`/PSOs mesh.
3. Sólo entonces medir capture-off (median/p95/p99) con evidencia visual emparejada y, en cambio atómico separado, valorar portar `mesh-hybrid-rs v0.10.10`.

## Historial de handoff

| Fecha | Sesión | HEAD | Resultado |
| :--- | :--- | :--- | :--- |
| 2026-12-24 | Auditoría independiente OpenCode `deepseek-v4.1-flash` | `18461f6` | Auditoría completa, correcciones de seguridad/UMA/ABI, verificación PASS y commit atómico firmado (sin push). |
| 2026-12-24 | Hito 4A OpenCode `deepseek-v4.1-flash` | `da6c357` | SwapChain DXGI real, descriptor tables/vistas colocadas, 0 MAP_INVALIDHEAP, Pasada A/B y traza; bloqueo: DEVICE_HUNG en frames 2–3; docs actualizados. |
| 2026-12-24 | Auditoría independiente Hito 4A OpenCode `deepseek-v4.1-flash` | `5d761d3` | Correcciones de auditoría (memoria/vida UMA, placement, heap/estado, root UAV null, arenas/colas ociosas, title-VA, presenter fallback, seguridad/SAFETY), docs y atribución corregidas; build/test 848/0/9/clippy/smoke PASS; probe final 120 s con 1 present y 5 PSOs compute sin traducir; DEVICE_HUNG en frames 2–3 sigue como siguiente bloqueo; sin push. |
| 2026-12-25 | Hito 4B + cierre OpenCode `deepseek-v4.1-flash` | `e381b10` | Aislado y corregido DEVICE_HUNG (registros de descriptor, CBV/SRV promovidos, user data, tablas space-2/listas); Pasada A 120 s sin cuelgue/abort, traza con 3 presents y records resueltos, Pasada B frames 1–3 aún negros; 5 compute PSOs rechazados; SAFETY en nuevos `unsafe`; tests 851/0/9, build release, clippy y smoke PASS; commit atómico firmado, sin push. |
| 2026-12-25 | Hito 4C OpenCode `deepseek-v4.1-flash` | `59e9a2f` | Shadows acotados de memoria de título (root CBV/SRV, VB/IB, CBV views, SRV promovidos), replay de vistas colocadas con VA base exacta (corregido device removal 0x887a0001), fallback RT-miss del traductor (5→1 rechazo), diagnósticos de traza; 0 device removal/timeouts/abort; Pasada B frames 1–4 aún negros; tests/clippy/build/smoke PASS; commit atómico firmado, sin push. |
