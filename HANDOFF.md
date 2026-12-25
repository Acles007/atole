# HANDOFF

- **Última sesión:** 2026-12-25 | Harness: OpenCode | Modelo: `deepseek-v4.1-flash` (Hito 4B + cierre de auditoría; commit atómico, sin push)
- **Rama y commits:** `feat/hito4a-swapchain-descriptors` sobre `main` @ `ece7426`; **HEAD:** `e381b10` (Hito 4B DEVICE_HUNG); base `10cc9c9` / `5d761d3` (Hito 4A + auditoría). **Sin push**
- **Objetivo activo:** **Hito 4B** — aislar/corregir el `DEVICE_HUNG` de los frames 2–3. **Resuelto:** frames 1–3+ presentan ya sin cuelgue ni `memory_watchdog_abort`; sin embargo el contenido presentado sigue siendo **negro** (0.00 % nonblack) y no hay aún `DispatchMesh`/PSOs mesh.
- **Chequeo obligatorio `mesh-hybrid`:** `mesh-hybrid-rs` `refs/`/portado = `v0.10.9` @ `52e6e77`; el checkout local declara `v0.10.10` @ `8e6ee29` (fix visual regression, ExecuteIndirect scratch, 25+ submission DEVICE_HUNG) → `check-mesh-sync.ps1` = **OUTDATED**, delta **no portado** (`refs/` sin tocar); `mesh-hybrid` `refs/`/local = `v0.10.7` @ `ab75d3e` (SYNCED). ABI 11 / MHMI v1 / MHPL v1 / `pso_cache` v2.

## Causa raíz y corrección (commit `e381b10`)

- **Causa raíz:** el título construye sus descriptor tables copiando bloques de 32 bytes en su propia memoria de placement heap (`descriptor_table_fill`-style), y crea algunas vistas en heaps no-placement (PC) cuyos bytes de descriptor PC copia luego a esas tablas en memoria del título. La ruta Hito 4A resolvía `Set*RootDescriptorTable` contra el rango del PC heap del título (vacío en las entradas copiadas) y no enlazaba los CBV/SRV de tabla estática promovidos a root descriptors (`promoted_cbvs`/`promoted_srvs`) ni inicializaba las root constants de user data (`USER_PROMOTED_SRV_SHIFTS`…). El primer draw con esos PSO (shaders leyendo `b128`/`t128`/`b0 space0` desde table slot 0) ejecutaba con parámetros root sin bindear → `queue_idle_wait_timed_out` + `0x887a0006` DEVICE_HUNG.
- **Bisección:** saltar todos los `DrawInstanced` o sólo los draws con PSOs con CBV/SRV promovidos eliminó `queue_idle_wait_timed_out`/device removal (25–30 s); bindear esos parámetros al zero buffer interno y poner a cero el user data también eliminó el cuelgue (26 s trace: 0 timeouts, 4 draws, 3 presents).
- **Fix (`d3d12_host.rs`, `console_heap.rs`, `console_list.rs`):**
  - Registros de descriptor: al crear vista/CBV/sampler se escribe una cabecera de 16 bytes (magic `ATOL`, tipo, id) al inicio del slot de título y se guarda `HostRecord { kind, src_pc_cpu, aux_va, aux_size }`; en heaps no-placement (CPU handle título == CPU handle PC) se registra además el hash BLAKE3 de los 32/16 bytes del descriptor PC para reconocer copias de memoria del título.
  - `CopyDescriptors`/`CopyDescriptorsSimple` propagan cabeceras/registros; `record_for_table_entry()` resuelve por cabecera, hash de contenido o registro directo.
  - `Set*RootDescriptorTable` enlaza CBV/SRV promovidos desde su entrada (VA de CBV; VA alineado a 16 + bias 2-bit en `USER_PROMOTED_SRV_SHIFTS`; fallback a zero buffer si falta/está truncado), copia las tablas promovidas space-2 SRV/UAV y sampler a un anillo interno desde sus registros (null por entrada si falta), y materializa las entradas de `SLOT_TABLES` en los slots del PC heap del título.
  - `init_host_user_data()` pone a cero las root constants de user data (param 0) al enlazar la root signature host; en table bind se escriben los dwords de tabla y el dword empaquetado de shifts.
  - Cierre de auditoría: comentarios `// SAFETY:` añadidos a los 5 `unsafe` nuevos sin justificar (3 `bind_recorded_table` y 2 lecturas de rangos en `hook_copy_descriptors`), sin cambios de comportamiento.
- **`UPSTREAM.md`:** fila 2026-12-25 para la referencia conceptual `refs/vodka` (`descriptor.rs`, `tablefill.rs`, `descriptor/host.rs`); `docs/development/hito4_report.md` actualizado con sección Hito 4B y estado de commit.

## Verificación ejecutada (árbol final = commit `e381b10`)

- `cargo build --release --workspace`: **PASS** (re-verificado en cierre; sin cambios de comportamiento posteriores a la sesión Hito 4B).
- `cargo test --workspace`: **PASS** — 851 passed, 0 failed, 9 ignored (40 suites) (re-ejecutado tras los comentarios SAFETY).
- `cargo clippy --workspace --all-targets -- -D warnings`: **PASS**.
- `scripts/verify-run.ps1 -Mode smoke`: **PASS**.
- **Pasada A** (`ATOLE_CAPTURE=0`, `MESH_HYBRID_CAPTURE=0`, sin `ATOLE_D3D12_DEBUG`, sin trazas, 120 s): **0 `queue_idle_wait_timed_out`, 0 `present_failed`, 0 `device_removed_reason`, 0 `memory_watchdog_abort`**; 5 PSOs compute fallidos de siempre (`hr=0x80070057`, `GFX10_code_at_…:_a_descriptor_read_only_as_data_is_not_supported`); 75 shaders nuevos traducidos, 102,715 hits de caché; vivo hasta timeout.
- **Traza diagnóstica** (`ATOLE_TRACE_MESH_HOOKS=1`, capture-off, 26 s, caché caliente): 4 frame schedules/waits, 4 `draw_instanced` (vc=3), 3 presents, **0 `queue_idle_wait_timed_out`**; `native_promoted_cbv` 2 (record=true, VA `0x31d17d000` y `0x31d17f000`), `native_promoted_srv` 1 (record=true, VA `0x31d17e000`, bias 0), `native_root_table_promoted` recorded_tables=1 (PSO C entry 1), user_dwords=12.
- **Pasada B** (`ATOLE_CAPTURE=1`, `--dump-frame-on-present 1,2,3,4`, 30 s): frames 1–3 presentados y volcados como BMP 3840×2160 24-bit en `captures/`, **todos negros** (`nonblack_pct=0.00`, mean `0,0,0`); 0 `present_failed`/device removal.

## Bloqueos/limitaciones conocidas

- **Frames negros:** el contenido real aún no se renderiza; las vistas colocadas de textura suelen quedar `result=null` (búsqueda `title_va_backing` fallida) y el título sigue mayormente en precompilación de compute PSOs (~52k PSOs; ~70 shaders nuevos por corrida de 120 s).
- **5 compute shaders rechazados por el traductor** (`a_descriptor_read_only_as_data_is_not_supported`, hashes `002e93a6cc2aa355`, `96ccb14ef981fd85`, `0e64f14fae060d04`, `07c93bfb77fecebb`, `dbdbf36298727135`); requiere cambio en `atole-shader` (fuera de `d3d12_host`/`console_list`).
- **Sin `DispatchMesh`/PSOs mesh** todavía (57 `mesh_root_sig` registrados, 0 PSOs mesh).
- **Límites del fix:** `ResourceDescriptorHeap` indexado directamente (fuera de listas de tabla) no se materializa si la entrada fue copiada en memoria del título; los mapas de registros/hashes no tienen tope; los límites estructurales de Hito 4A siguen vigentes (zero buffer para pseudo-root, snapshots de views de buffer, title-VA registry sin poda, subresource >0 aliasa 0, cachés sin tope).
- `cargo fmt --all -- --check` sigue fallando por deuda preexistente del workspace (no se reformateó en masa). No se tocó `refs/`, pagefile ni saves/cachés del título; sin push.

## Siguiente tarea atómica

Diagnosticar y corregir los **frames negros** (frame 2+): inspeccionar los 4 draws (RTVs/píxel shaders y valores de user data), las texturas colocadas `result=null` (`title_va_backing`), y verificar que el copy del plano consola al back buffer lee el recurso renderizado; después continuar la precompilación de compute PSOs hasta observar pases de render reales / `DispatchMesh`/PSOs mesh (calentar caché entre corridas) y revisar los 5 compute shaders rechazados; sólo entonces medir capture-off (median/p95/p99) con evidencia visual emparejada y, en paralelo separado, valorar portar `mesh-hybrid-rs v0.10.10`.

## Historial de handoff

| Fecha | Sesión | HEAD | Resultado |
| :--- | :--- | :--- | :--- |
| 2026-12-24 | Auditoría independiente OpenCode `deepseek-v4.1-flash` | `18461f6` | Auditoría completa, correcciones de seguridad/UMA/ABI, verificación PASS y commit atómico firmado (sin push). |
| 2026-12-24 | Hito 4A OpenCode `deepseek-v4.1-flash` | `da6c357` | SwapChain DXGI real, descriptor tables/vistas colocadas, 0 MAP_INVALIDHEAP, Pasada A/B y traza; bloqueo: DEVICE_HUNG en frames 2–3; docs actualizados. |
| 2026-12-24 | Auditoría independiente Hito 4A OpenCode `deepseek-v4.1-flash` | `5d761d3` | Correcciones de auditoría (memoria/vida UMA, placement, heap/estado, root UAV null, arenas/colas ociosas, title-VA, presenter fallback, seguridad/SAFETY), docs y atribución corregidas; build/test 848/0/9/clippy/smoke PASS; probe final 120 s con 1 present y 5 PSOs compute sin traducir; DEVICE_HUNG en frames 2–3 sigue como siguiente bloqueo; sin push. |
| 2026-12-25 | Hito 4B + cierre OpenCode `deepseek-v4.1-flash` | `e381b10` | Aislado y corregido DEVICE_HUNG (registros de descriptor, CBV/SRV promovidos, user data, tablas space-2/listas); Pasada A 120 s sin cuelgue/abort, traza con 3 presents y records resueltos, Pasada B frames 1–3 aún negros; 5 compute PSOs rechazados; SAFETY en nuevos `unsafe`; tests 851/0/9, build release, clippy y smoke PASS; commit atómico firmado, sin push. |
