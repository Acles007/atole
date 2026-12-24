# HANDOFF

- **Última sesión:** 2026-12-24 | Harness: OpenCode | Modelo: `deepseek-v4.1-flash` (sesión auditora independiente)
- **Rama y commit base:** `feat/hito5-playable-vega8` sobre `main` @ `ece7426`; **HEAD de código:** `18461f6` (commit atómico firmado; el commit de handoff lo sigue; **sin push**)
- **Objetivo activo:** **Hito 4** — bring-up del título sobre `atole-core` + `atole-mh` (Tier-0, no-DXR, Vega 8). Se alcanzó un **frame loop headless** con PSOs, root signatures, barriers y `DrawInstanced`, pero **aún no hay `DispatchMesh`, PSOs mesh ni evidencia visual/timing real**.
- **Chequeo obligatorio `mesh-hybrid`:** `mesh-hybrid-rs` local/`refs/` = `52e6e77` (`v0.10.9`, SYNCED); `mesh-hybrid` local/`refs/` = `ee06a9c` (`v0.10.6`, SYNCED). ABI 11 / MHMI v1 / MHPL v1 / `pso_cache` v2 sin cambios.

## Verificación ejecutada (sesión auditora)

- `cargo test --workspace`: **PASS** — 827 passed, 0 failed, 9 ignored (40 suites).
- `cargo clippy --workspace --all-targets -- -D warnings`: **PASS**.
- `scripts/verify-run.ps1 -Mode smoke`: **PASS** (`ATOLE_CAPTURE=0`, Agility `1.620.2`, `wave_lanes=64..64`, `highest_shader_model=0x67`, `no_dxr=true`, `wave64_native=true`).
- `scripts/check-mesh-sync.ps1`: **PASS** (ambos repos SYNCED, registrados en `UPSTREAM.md`).
- Real-title boot probe **sin `ATOLE_D3D12_DEBUG`** (`ATOLE_CAPTURE=0`, `MESH_HYBRID_CAPTURE=0`, 60 s): **PASS sin fallo fatal** — 50,968 PSOs (50,466 graphics / 502 compute), 6 shaders traducidos / 101,438 hits de caché, 4 PSOs fallidos conocidos (2 compute wave32, 2 graphics topología 19), 0 `CreateResourceAtAddress` fallidos, 1 llamada a slot de consola 103 ignorada (E_NOTIMPL), `console_pso_topology=2`, `console_root_table_deferred=1`, `memory_watchdog_trim` alcanzado, sin `0x80000003`/AV fatal; proceso vivo hasta timeout. Sin captura visual ni `DispatchMesh` todavía.
- El bring-up ya **no depende de `ATOLE_D3D12_DEBUG=1`**: el fallo previo sin debug layer (`GetResourceAllocationInfo` devolvía `UINT64_MAX` para el formato consola 86 `B5G5R5A1_UNORM` con flags RT/UAV, disparando el slot consola 103 y un `int3` en el título) quedó corregido en esta auditoría.

## Correcciones de auditoría (esta sesión)

- **UAF de root signature sintetizada:** `PsoRootBinding` retiene el `ComPtr<ID3D12RootSignature>` con un keepalive `Arc` (`HostRootSignatureKeepAlive`), de modo que `rebind_root_after_pso`/`note_list_root_signature` nunca devuelven un puntero liberado.
- **Ciclo de vida de command lists:** `Reset` borra el contexto raíz nativo y anota el PSO inicial real; `SetPipelineState` de un PSO emulado limpia el binding nativo; `on_cl_destroyed` olvida el contexto (`forget_list_root_context`).
- **Refcounts fail-closed:** `console_heap::heap_release`, `hle/stubs::acp_release` y `hle/xg::release` usan CAS y no liberan con contador 0; `events` VEH comprueba `writable()` y `context_record` no nulo antes de reparar; `Table` es `repr(transparent)`; `xg::tiling` rechaza `out` nulo cuando hay entradas.
- **`shadow_cbv_buffer`:** libera el recurso COM si `gpu_va == 0` y resuelve la inserción concurrente bajo un solo lock.
- **`wait_all_queues_idle`:** captura las colas PC con `AddRef` bajo el lock del registro (guarda RAII que hace `Release`) y libera la referencia de `GetDevice` tras `CreateFence`.
- **`GetResourceAllocationInfo`:** reenvía `visible_node_mask`, rechaza `UINT64_MAX` en `resource_allocation_info` y reintenta con flags=0 en `hook_get_resource_allocation_info`, `resource_allocation_info` y `hook_console_get_resource_allocation_info2` cuando PC rechaza flags de consola (formato 86 + RT/UAV). `mh_bridge::probe_native16` consulta el feature real `D3D12_FEATURE_D3D12_OPTIONS4 = 23` con test actualizado.
- **DStorage/barriers:** `DSTORAGE_OPTION_ZLIB` limita `source_size` a `DSTORAGE_MAX_COPY`; la traducción enhanced→legacy mapea RENDER_TARGET/DEPTH/STREAM_OUT/RESOLVE y emite barrera UAV en mismos layouts UAV de textura.
- **Atribución:** filas nuevas/corregidas en `UPSTREAM.md` (`shaders/replace` 205+parcheado, `threads.rs`, `larp-formats::texture`→`xg_texture.rs`/`xg.rs`, COM consola `larp-gpu`→`console_*.rs`, `mh-proxy/hooks.rs`→`mh_bridge.rs`, `larp-hle` audio→`stubs.rs`, cherry-pick `trace_shadow_rays.hlsli`), atribución en `xg_texture.rs`, `architecture.md` a `v0.10.9`, y `shader-cache.md` actualizado (`+wave32cap1` e invalidación segura de claves).

## Bloqueos/limitaciones conocidas

- **Descriptor tables nativas diferidas:** `SetGraphicsRootDescriptorTable` de PSOs nativas se ignora con log único en vez de fallar; faltan vistas consola colocadas (slots 70/71/61), buffers de listas/promoted tables y reflejo de descriptores. Los draws que usan tablas pierden bindings → visual incompleto.
- **`Map` en recursos DEFAULT:** 2 errores D3D12 `MAP_INVALIDHEAP` por frame; faltan wrappers de `ID3D12Resource`/`ID3D12Heap` o recursos CPU-visibles/shadows.
- **PSOs fallidos (4 en 60 s):**
  - 2 compute: `CreateComputeShader` rechaza wave lanes 32 con mínimo 64 (shaders compute wave32 sin lowering compatible);
  - 2 graphics: topología de stream consola con valor `19` (`Invalid primitive topology type`), pendiente de mapear a topología PC.
- **Sin `DispatchMesh`/mesh PSO todavía:** el título sigue en precarga/precompilación (~50,968 PSOs; compute en curso) y los `present` son no-ops headless; sin captura visual ni métricas de frame reales.
- **TopologyCache:** invalidación no cableada en `atole-core` (`register_tracked_buffer`/`unregister_tracked_buffer`/`notify_descriptor_mutated` y mutaciones en `CopyTextureRegion`/`ResolveSubresource`); riesgo de servir topología obsoleta cuando `DispatchMesh` use la caché. Se mantiene paridad upstream `mesh-hybrid-rs v0.10.9` (incluidos `fail_topo_submission`/`hold_retired` en casos límite no parcheados localmente).
- **Memoria/UMA:** `title_resource_allocations` y `title_va_map` nunca se liberan (faltan wrappers de recursos); `ListState.uploads` no se limpia en `Reset`; `XMemMapPhysicalPages`/`Scatter` sin admisión explícita; `ApuAlloc`/`AcpHalAllocateShapeContexts` sin cap watchdog; `XMemVirtualAlloc` enmascara `MEM_RELEASE`/`MEM_DECOMMIT` (el título usa `XMemVirtualFree`); commit contiguo de ~6.2 GiB en `XMemMapPhysicalPages` (commit perezoso pendiente).
- **Diagnósticos temporales/reparaciones:** `console_pso_topology` (útil), `ATOLE_D3D12_DEBUG` en fallos PSO, `alloc_info_flags_stripped` (trace), logs xmem/barrier gated por trace; reparación título-específica del VEH para RVA `0x4dbdde0` sigue activa (ahora con comprobación de escritura).
- **Deuda `unsafe`:** ~256 bloques `unsafe` heredados de la sesión previa sin `// SAFETY:` en línea inmediata (muchos con comentario cercano); no se tocó en masa para no inflar el commit; los parches de esta sesión sí están documentados.
- No modificar pagefile; no tocar saves/cachés del título; `refs/` intacto; no hacer push sin instrucción humana.

## Siguiente tarea atómica (continuar Hito 4, aún no Hito 5)

Implementar la virtualización mínima de descriptor tables para PSOs nativas: materializar vistas consola colocadas (`CreatePlacedShaderResourceView`/`UAV`, `CreateSamplerX`), construir/actualizar el buffer de listas/promoted tables y traducir `SetGraphicsRootDescriptorTable(slot, handle)` al root signature host (sustituir el defer). En paralelo resolver `MAP_INVALIDHEAP`, la topología `19`, los PSOs compute wave32 y cablear la invalidación de `TopologyCache`; después ejecutar un probe capture-off más largo hasta obtener `DispatchMesh`/mesh PSO y evidencia visual real (solo entonces reportar median/p95/p99).

## Historial de handoff

| Fecha | Sesión | HEAD | Resultado |
| :--- | :--- | :--- | :--- |
| 2026-12-24 | Auditoría independiente OpenCode `deepseek-v4.1-flash` | `18461f6` | Auditoría completa, correcciones de seguridad/UMA/ABI, verificación PASS y commit atómico firmado (sin push). |
