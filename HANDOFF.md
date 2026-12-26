# HANDOFF

- **Última sesión:** 2026-12-26 | Harness: OpenCode | Modelo: `deepseek-v4.1-flash` (Sesión Auditora independiente; 0 hallazgos Crítico, 3 Medio corregidos; refactor commiteado en `1316250`).
- **Rama y base:** `refactor/use-mesh-hybrid-rs-crate` creada desde `feat/hito5-playable-and-release` @ `a839b20`; commit auditado `1316250` (`1316250574ff32fb472fcf3f22e0b861d3b859e5`). Árbol de trabajo limpio; `refs/` sincronizado y limpio (8 repos); `.cargo/config.toml` local ignorado.
- **Objetivo activo:** dejar de copiar/portear fuentes de `mesh-hybrid-rs` en `crates/atole-mh`; consumir `mh-abi`, `mh-dxil`, `mh-d3d12-raw` y `mh-emu` como dependencias Git fijadas a `v0.10.12` (`5ed1d7e2cc3a40d577fe2c5edf1b6058d1bc97c0`). **Completado, auditado y listo para `git push` (no ejecutado).**

## Cambios aplicados (commit `1316250`)

- **Bloque 1 — Cargo Git pin + override local:**
  - `Cargo.toml`: miembros `crates/atole-mh/crates/*` eliminados; `[workspace.dependencies]` fija `mh-abi`, `mh-dxil`, `mh-d3d12-raw`, `mh-emu` a `https://github.com/Acles007/mesh-hybrid-rs` tag `v0.10.12` (`5ed1d7e2cc3a40d577fe2c5edf1b6058d1bc97c0`). Sin `mh-proxy`/`d3d12.dll`.
  - `crates/atole-mh/Cargo.toml`: dependencias workspace (sin `windows-sys` directo); `crates/atole-core/Cargo.toml`: `mh-d3d12-raw.workspace = true`.
  - `.gitignore`: ignora `.cargo/config.toml`; `.cargo/config.toml.example` público con placeholder `<PATH_TO_LOCAL_MESH_HYBRID_RS>`.
  - `Cargo.lock` con solo el pin Git `v0.10.12` en los 4 crates (sin `[[patch.unused]]` ni rutas locales).
- **Bloque 2 — `atole-mh` adaptador delgado:**
  - Eliminadas copias de `mh-abi`, `mh-dxil`, `mh-d3d12-raw` (`crates/atole-mh/crates/`) y de `mh-emu` (`crates/atole-mh/src/{cache,engine,logic,root_sig,standin,stream,topo_cache,track}.rs`; ~57k líneas).
  - `crates/atole-mh/src/lib.rs`: re-exports mínimos de `mh-emu`/`mh-abi`, módulos puente `cache` (`ps_requires_barycentrics`, `fallback_ps_barycentrics_bytes`), `track` (`tracked_pso`, `root_signature_unchanged_while_active`), `scratch` (`TOTAL_BYTES`, `SLOT_STRIDE_BYTES`, `RING_MAX_SLOTS`, `UPLOAD_RING_MAX_BYTES`) y 3 tests del puente.
  - `policy.rs` conservado (`DispatchHint`, `MeshDispatchMode`, `select_dispatch_mode`, presupuesto `TopologyCache`).
- **Correcciones de la auditoría (`1316250`):**
  - `Cargo.lock` limpiado: se eliminó el bloque `[[patch.unused]]` (v0.10.13) que Cargo había añadido al estar activo el override local.
  - `UPSTREAM.md`: fila `mesh-hybrid-rs` con `refs/` sincronizado a `v0.10.13` @ `b4b3e8f67a7b28d8d0035ccefbaac95aab914222` y pin Cargo en `v0.10.12`; fila `mesh-hybrid` actualizada (paridad contra el `mh-emu` fijado, ya no "ya en `crates/atole-mh`"); nueva entrada de auditoría en el log.
  - `.cargo/config.toml.example`, `AGENTS.md` §7 y `.agents/skills/sync-mesh-hybrid/SKILL.md`: documentan que si la versión local difiere de `Cargo.lock`, un build normal ignora el patch y solo añade `[[patch.unused]]`; para activar el override hay que ejecutar `cargo update -p mh-abi -p mh-dxil -p mh-d3d12-raw -p mh-emu`.
  - `docs/development/architecture.md`: techos de scratch actualizados a `v0.10.12` (pool compacto 96/128 MiB, stride FAST 4 MiB, `K_SCRATCH_TOTAL = 72,417,536 B`, estimación del adaptador `137,429,248 B`).

## Verificación ejecutada (auditoría independiente, sobre el pin Git `v0.10.12`)

- **`cargo test --workspace --locked`:** PASS — **743 passed, 0 failed, 9 ignored** (repetido en 3 ejecuciones completas con el mismo resultado).
- **`cargo clippy --workspace --all-targets --locked -- -D warnings`:** PASS (0 warnings).
- **`scripts/verify-run.ps1 -Mode smoke`:** PASS (`ATOLE v0.1.0-alpha.1`, `Tier0Indexed`, `Normal`, `wave_lanes=64..64`, `wave64_required=true`, `no_dxr=true`, `skip_shadow_mesh=far`, `topology_cache_budget_mib=64`, `agility_sdk=1.620.2`).
- **`scripts/check-mesh-sync.ps1`:** ambos repos **SYNCED** y `registrado en UPSTREAM.md: True` (`mesh-hybrid-rs` local/`refs/` `v0.10.13` @ `b4b3e8f`; `mesh-hybrid` `v0.10.7` @ `ab75d3e`); los 8 repos de `refs/` limpios.
- **Privacidad / anti-DMCA:** 0 rutas locales (`C:\Users\`, `E:\`, `AGENTS.local.md`), 0 nombres comerciales del título, 0 binarios/dumps/shaders compilados en tracked/diff; `.cargo/config.toml` ignorado (`.gitignore:59`); `cargo metadata --locked` resuelve los 4 `mh-*` desde `git+https://github.com/Acles007/mesh-hybrid-rs?tag=v0.10.12#5ed1d7e2...`.
- **Auditoría técnica:** APIs públicas consumidas por `atole-core`/`atole-cli` presentes en `v0.10.12` y `v0.10.13`; `mh-abi`/`mh-dxil`/`mh-d3d12-raw` y `mh-emu` (`root_sig`, `standin`, `stream`, `topo_cache`) coinciden con `refs/` `v0.10.12`; invariantes Vega 8 (wave64, Tier-0, No-DXR, `TopologyCache` fences/retiro diferido/admisión estricta) conservadas; helpers nuevos sin `unwrap` sobre locks (poison-safe) y sin `unsafe` añadido.

## Hallazgos abiertos / notas

- **Parche local retirado (`s.emu_device = d.key` temprano):** los deltas locales que vivían en `mh-emu` copiado (asociación temprana de `emu_device` en `handle_dispatch_mesh`/`try_handle_execute_indirect_mesh`, colocación fina de dirty flags, `Tier0HitBindingPlan`, tests de scratch adaptados) no existen en `mh-emu` upstream `v0.10.12` ni `v0.10.13`. La ausencia de la asociación temprana solo afecta a la ruta Tier-0 direct (`MESH_HYBRID_TIER0=force/on/1` + root signature compacta `off_is_cbv`), que ATOLE no activa por defecto (`Auto => false`); con esa variable activada podría agotarse el upload ring. **No fijar `MESH_HYBRID_TIER0=force` con este pin**; corregir upstream en `mesh-hybrid-rs` (prohibido copiar fuentes en este repo).
- **Cobertura de tests:** `cargo test --workspace` pasa de 988 a 743 tests porque las suites de `mh-abi`/`mh-dxil`/`mh-d3d12-raw`/`mh-emu` ya no viven en el repo. Ejecutar las de `refs/mesh-hybrid-rs`/checkout local al cambiar el pin.
- **Pin `v0.10.13` pendiente:** es compatible a nivel de API (solo `Cargo.toml` tag + `cargo update` + docs), pero cambia el slot-run scratch allocator (stride 64 KiB) y los fast paths de `TopologyCache` (`TOPO_DYNAMIC_SAME_MISS_THRESHOLD`, cooldown, `ACTIVE_TOPO_ENTRIES`); requiere benchmark capture-off y verificación visual separada en Vega 8 antes de subirlo.
- Constantes legacy del adaptador (`scratch::SLOT_STRIDE_BYTES = 2 MiB`, `RING_MAX_SLOTS = 32`) y comentarios de `mesh.rs` son estimaciones heredadas de v0.10.8; el tope `< 512 MiB` de `uma_memory_plan` sigue cumpliéndose. El test `barycentrics_bridge_*` depende de DXC local (acepta `None` o `Some`).
- Si `.cargo/config.toml` está activo con una versión local distinta del pin, cualquier comando de Cargo puede reescribir `Cargo.lock`; limpiar `[[patch.unused]]`/restaurar el lockfile antes de commitear.

## Siguiente tarea atómica

**Prompt B (erradicar la carrera de arranque `432 MiB` y las pantallas negras parpadeantes).** Rama lista para `git push` (no ejecutado); sin tag ni release.
