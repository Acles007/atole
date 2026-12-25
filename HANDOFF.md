# HANDOFF

- **Última sesión:** 2026-12-25 | Harness: OpenCode | Modelo: `deepseek-v4.1-flash` (Auditoría independiente del árbol Hito 4B follow-up; correcciones VEH/tests/SAFETY y commit atómico firmado, sin push)
- **Rama y base:** `feat/hito4b-dispatchmesh-uma-3d` sobre `main`; **HEAD:** `HASH_PENDING` (base `9efc739`); árbol limpio; `refs/` sin tocar; **sin push**.
- **Objetivo activo:** Hito 4B — primer frame 3D / `DispatchMesh` real en Vega 8 Tier-0/no-DXR. El título ya supera la precompilación inicial y crea PSOs graphics/mesh, pero aún no hay `DispatchMesh` ni frame no-negro.
- **Chequeo `mesh-hybrid`:** `scripts/check-mesh-sync.ps1` = **SYNCED** en ambos: `mesh-hybrid-rs` `v0.10.11` @ `2ddbe9f` (`refs/` y local; incluye `v0.10.10`); `mesh-hybrid` `v0.10.7` @ `ab75d3e`.
- **ABI / versiones:** ABI 11 / MHMI v1 / MHPL v1 / `pso_cache` v2; `TRANSLATOR_VERSION=atole-shader-v0.9.2+miss1+wave32cap1`; Agility `1.620.2`; pagefile ~7,1 GiB (recomendado 24 GiB).

## Fixes aplicados (árbol de trabajo sobre `9efc739`)

- **XMemMapPhysicalPages (lazy/eager):** rangos >= 1 GiB (bloque ~6,2 GiB) se reservan y comprometen por VEH/page commit con `ensure_lazy_commit_range`; los < 1 GiB siguen eager para evitar el busy-spin/`WaitForSingleObjectEx` del título; `ensure_committed_writable` antes de escrituras DStorage; admisión/rollback del watchdog en `ApuAlloc`/`AcpHalAllocateShapeContexts`.
- **`is_valid_pc_cpu_handle` (`console_heap.rs`):** usa el incremento real grabado por heap (32/16/232 normal, 152 con debug layer) en vez del paso fijo 32; valida handles colocados y DSV correctamente.
- **`add_table_range` / root signature (`d3d12_host.rs`):** rangos promovidos por etapa con su visibilidad D3D12 (`VS`/`PS`…); fusiona banderas sólo para `(base,count,visibility)` idénticos y permite solapamiento entre visibilidades disjuntas (arregla `promoted_bundle_SRV_descriptor_ranges_overlap`).
- **`ShaderCache` append-only (`shader_cache.rs`, `docs/development/shader-cache.md`):** main v1 intacto; > 8 MiB escribe `<cache>.journal` (`ATSHJRNL\0`+u32, registros autoverificables, `flush`+`sync_data`, rollback), replay al abrir con cola truncada tolerada y compactación atómica a 16 MiB/256 registros; elimina la reescritura O(caché) de 295 MB por shader nuevo. En disco al cierre: `atole_shaders.bin` 317.996.057 B + `.journal` 12.913.068 B.
- **Formatos PSO/recursos (`d3d12_host.rs`):** `rewrite_console_format_subobject` (stream typ 15/16 y rama mesh) y `rewrite_graphics_pso_formats` (desc legacy) con `pc_format` (118–120→45–47); `sanitize_resource_desc` y `GetResourceAllocationInfo2` remapean `d.format` (arregla el `int3` en `GetResourceAllocationInfo` por formato 118).
- **SV_Barycentrics (`atole-mh/src/cache.rs`, `d3d12_host.rs`):** PS con declaración no usada se sanean (y se persiste el DXIL saneado en caché); PS que realmente usan `SV_Barycentrics` en Vega 8 (p. ej. `2fa687db9a9f04fd`) usan fallback runtime a PS mínimo compilado con DXC (`fallback_ps_barycentrics_bytes`), sin sobrescribir la caché original; 0 fallos de esa familia, 12+ eventos de fallback; emulación visual fiel pendiente.
- **Pulso watchdog del título (`d3d12_host.rs`):** tras cada PSO creado con éxito se escribe el flag de progreso one-shot en **title RVA `0x71b6331`**; mantiene armado el detector de 30 s mientras `amdxc64` compila variantes largas (si no hay PSOs exitosos, no pulsa).
- **Diagnóstico:** `ATOLE_D3D12_DEBUG` silencia breaks/OutputDebugString de la debug layer y vuelca `ID3D12InfoQueue` al retirarse el device; unwind de excepciones para `0x80000003`; retirados `dstorage_pool_window` y `ATOLE_QUIET_D3D12_STRINGS`; quedan `pso_stream_*`/`ATOLE_DUMP_FAILED_DXIL` para el siguiente bloqueo.

## Verificación (árbol final)

- `cargo test --workspace`: **PASS** — 944 passed, 0 failed, 9 ignored (41 suites).
- `cargo clippy --workspace --all-targets -- -D warnings`: **PASS**; `cargo build --release --workspace`: **PASS**; `scripts/verify-run.ps1 -Mode smoke`: **PASS**.
- Auditoría independiente: 5 corridas paralelas de `atole-core --lib` **283 passed / 0 failed / 1 ignored**; corregida carrera `try_lock` del VEH (`memory.rs`), serialización de tests tracked-release (`d3d12_host.rs`) y `SAFETY` en nuevos `unsafe`; `check-mesh-sync.ps1`: `mesh-hybrid-rs` `v0.10.11` @ `2ddbe9f` y `mesh-hybrid` `v0.10.7` @ `ab75d3e` SYNCED.
- `cargo fmt --all -- --check`: sigue fallando por deuda preexistente (no se tocó).
- **Pasada 240 s** (`--boot-probe --timeout-secs 240`, capture-off, antes de los últimos fixes de formato): **no llegó al timeout**; salió a los 31,1 s con `int3` del título (`0x80000003`, RVA `0x344196`), 56.696 PSOs, 0 shaders nuevos, 110.651 aciertos de caché, 2 fallos de PSO (`2fa687db9a9f04fd`, barycentrics reales), 0 `DispatchMesh`, 1 present.
- **Última pasada extendida (90 s, árbol más reciente):** salió a los 75,2 s por retirada de device (`GetDeviceRemovedReason=0x887a0001`, `DXGI_ERROR_INVALID_CALL`) y `int3` posterior del título (`0x80000003`, RVA `0x2474606`); 57.157 PSOs, 452 shaders traducidos, 111.131 aciertos, **828 mesh PSOs**, **8 PSOs graphics fallidos con RTV format 67** (`R9G9B9E5_SHAREDEXP`, sin `RENDER_TARGET`/`TYPED_UAV` en Vega 8), 12+ fallbacks de barycentrics; 0 `DispatchMesh`, 1 present; sin frame no-negro.

## Bloqueos conocidos

- **RTV format 67 / stand-ins:** Vega 8 no soporta `R9G9B9E5_SHAREDEXP` como render target; hay que aplicar el stand-in de upstream `target_format` (67→10, 86/115→28) de forma coherente en PSO stream, descriptors de recurso/clear value, vistas RTV/UAV/SRV y texturas colocadas. Es la causa probable de los 8 fallos de PSO y de la retirada `0x887a0001` posterior.
- **Frames negros:** sin `DispatchMesh` ni frame no-negro todavía; las pasadas visuales previas (frames 1–4) dieron BMP 3840×2160 negros (`nonblack_pct=0.00`). La pasada visual emparejada queda pendiente.
- **Fallback barycentrics:** los pases full-screen con `SV_Barycentrics` real usan un PS mínimo; la emulación fiel (TEXCOORD) está pendiente. Vistas colocadas 1D/A8, MSAA, cubos y XOR no direccionables siguen sin cubrir; registros/mapas sin poda; pagefile bajo recomendación; watchdog por RVA de título es una compatibilidad temporal.
- **VRAM baja:** observación del usuario pendiente de política; medición previa ~331 MiB DEFAULT y resto de ~13,5 GB en RAM de título + sombras upload (no es VRAM dedicada).

## Siguiente tarea atómica

**Hito 4D** — política VRAM LOCAL 8 GB + backport `mesh-hybrid-rs` `v0.10.10` (el checkout ya está en `v0.10.11` SYNCED) + desbloqueo del primer frame no-negro / `DispatchMesh`. Primer paso: implementar `target_format` (67→10, 86/115→28) en stream/recursos/views/clear y aislar `0x887a0001` con el volcado `ID3D12InfoQueue`.

## Historial de handoff

| Fecha | Sesión | HEAD | Resultado |
| :--- | :--- | :--- | :--- |
| 2026-12-24 | Auditoría independiente OpenCode `deepseek-v4.1-flash` | `18461f6` | Auditoría completa, correcciones seguridad/UMA/ABI, verificación PASS y commit atómico firmado (sin push). |
| 2026-12-24 | Hito 4A OpenCode `deepseek-v4.1-flash` | `da6c357` | SwapChain DXGI real, descriptor tables/vistas colocadas, 0 MAP_INVALIDHEAP; DEVICE_HUNG en frames 2–3; docs. |
| 2026-12-24 | Auditoría independiente Hito 4A OpenCode `deepseek-v4.1-flash` | `5d761d3` | Correcciones auditoría (UMA, placement, heap/estado, root UAV null, colas, title-VA, presenter, SAFETY), docs y atribución; build/tests PASS; sin push. |
| 2026-12-25 | Hito 4B OpenCode `deepseek-v4.1-flash` | `e381b10` | Aislado/corregido DEVICE_HUNG; Pasada A 120 s sin cuelgue, traza con 3 presents, Pasada B negros; tests 851/0/9; commit atómico, sin push. |
| 2026-12-25 | Hito 4C OpenCode `deepseek-v4.1-flash` | `59e9a2f` | Shadows de memoria de título, replay de vistas colocadas, fallback RT-miss; frames 1–4 negros; tests/clippy/build/smoke PASS; commit atómico, sin push. |
| 2026-12-25 | Hito 4C follow-up OpenCode `deepseek-v4.1-flash` | sin commit (base `9efc739`) | Ventana root SRV con presupuesto LRU, shadows de texturas colocadas, fallback `MASK_ELSEWHERE`; tests 870/0/9, Pasada A/B; frames negros; sin commit ni push. |
| 2026-12-25 | Hito 4B follow-up OpenCode `deepseek-v4.1-flash` | sin commit (base `9efc739`) | Caché de shaders append-only, lazy/eager XMem, `is_valid_pc_cpu_handle`, root signature por visibilidad, remapeo de formatos PSO/recursos, fallback SVG_Barycentrics, pulso watchdog título; 0 PSO fallidos de barycentrics; bloqueo actual RTV 67 + retirada `0x887a0001`; tests 944/0/9, clippy/build/smoke PASS; sin commit ni push. |
| 2026-12-25 | Auditoría independiente Hito 4B follow-up OpenCode `deepseek-v4.1-flash` | `HASH_PENDING` | Verificación PASS (tests 944/0/9, clippy, smoke, sync `v0.10.11`/`v0.10.7`); corregidas carrera VEH `try_lock`, tests paralelos de tracked-release y comentarios SAFETY; commit atómico firmado, sin push. |
