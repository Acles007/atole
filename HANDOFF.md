# HANDOFF

- **Última sesión:** 2026-12-23 | Harness: OpenCode | Modelo: `deepseek-v4.1-flash`
- **Rama y commit base:** `main` @ `8206f20` (commit de sesión: ver `git log -1`)
- **Objetivo activo:** Fase 0 — Plan maestro completado (mapa productor -> consumidor en `docs/development/architecture.md`, hashes y lote de shaders en `UPSTREAM.md`). Iniciar Hito 1.
- **Última verificación ejecutada:** `cargo test --workspace` (2026-12-23): PASS — 4 tests (atole-amd-fallback 1, atole-core 1, atole-mh 2), 0 fallidos, 0 ignorados; 1 warning de Cargo (`workspace.package.authors` sin usar). Sin prueba de runtime/título en esta sesión.
- **Hitos ordenados (Fase 0):**
  1. **Hito 1 — Portar el runtime base Rust de `refs/vodka` v0.9.2 a `crates/atole-core`:** config/switches (`larp-core`), PE/loader (`larp-pe` + `larp-loader`), HLE (`larp-hle`) y host D3D12.X (`larp-gpu` mínimo), con selección de Agility SDK `1.620.2`; mantener `cargo test --workspace` en verde y sin doble proxy.
  2. **Hito 2 — Integrar `mh-emu` de `refs/mesh-hybrid-rs` v0.10.8 como crate nativo en `crates/atole-mh`:** `TopologyCache` con retiro diferido por `entry_id`/`topo_fence`, presupuesto estricto de VRAM (`active + pending + nuevo <= max`), aislamiento/restauración de Root Signatures; sin `d3d12.dll` proxy.
  3. **Hito 3 — Aplicar guardrails de Vega 8 / GCN 5 en `crates/atole-amd-fallback`:** sin DXR (miss forms / indirect-light stand-in), `LARP_AMD_GLASS_PREPASS=0`, guarded shaders de AMD, `ATOLE_SKIP_SHADOW_MESH=far` y memory watchdog de 32 GB UMA; cablear `shaders/replace/`.
  4. **Hito 4 — Verificación integral en Vega 8:** build release, tests, smoke run, warm restart de caché de shaders/pipelines, mediciones capture-off (`ATOLE_CAPTURE=0` / `MESH_HYBRID_CAPTURE=0`) y comprobación visual separada.
- **Siguiente tarea atómica (1 solo foco):** **Hito 1 — Portar el runtime base Rust de `refs/vodka` v0.9.2 a `crates/atole-core`.**
  - Empezar por `larp-core` (config/switch/policy/logging), `larp-pe` + `larp-loader` y el mínimo de `larp-hle`/`larp-gpu` necesario para el bootstrap; conservar la selección de Agility SDK `1.620.2`.
  - Criterio de aceptación: módulos base portados en `crates/atole-core`, `cargo test --workspace` en verde, sin rutas locales ni datos privados en el repo, y `docs/development/architecture.md` actualizado si cambia la estructura real de módulos.
- **No tocar / Pausado:**
  - Launcher gráfico (Tauri/UI)
  - DLSS / Streamline / Frame Generation propietario
  - Optimizaciones específicas de NVIDIA RTX
  - Hitos 2–4 (esperar al cierre del Hito 1)

## Registro breve de relevos
| Fecha | Harness | Modelo | Commit | Resumen |
| :--- | :--- | :--- | :--- | :--- |
| Inicial | Human | N/A | — | Bootstrap de estructura ATOLE |
| 2026-12-23 | OpenCode | `deepseek-v4.1-flash` | `8206f20` + commit de sesión | Fase 0: UPSTREAM con hashes/mirrors y lote `shaders/replace/`, mapa productor -> consumidor, hitos Hito 1–4 |
