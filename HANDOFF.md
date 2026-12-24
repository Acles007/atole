# HANDOFF

- **Última sesión:** 2026-12-23 | Harness: OpenCode | Modelo: `deepseek-v4.1-flash`
- **Rama y commit base:** `main` @ `42a3147` (commit de sesión: ver `git log -1`)
- **Objetivo activo:** **Hito 1 completado** — `mh-emu` de `refs/mesh-hybrid-rs` v0.10.8 portado como crate nativo en `crates/atole-mh` (con `mh-abi`, `mh-dxil`, `mh-d3d12-raw` como crates internos), conectado con `atole-core` usando Agility SDK `1.620.2` de `runtime/D3D12/` y ruta de pruebas privada resuelta por `--game-dir` / `ATOLE_GAME_DIR` (sin hardcodear).
- **Última verificación ejecutada:** PASS
  - `cargo test --workspace`: **168 passed, 0 failed, 0 ignored** (1 warning de Cargo: `workspace.package.authors` sin usar).
  - `powershell -ExecutionPolicy Bypass -File scripts/verify-run.ps1 -Mode smoke`: PASS; `atole-cli` confirmó Agility `1.620.2 (D3D12SDKVersion=620)`, runtime files ok, `topology_cache_budget_mib=64`, `test_game_dir_set/present=true`, `memory_watchdog_status=Normal`.
  - `cargo clippy --workspace --all-targets -- -D warnings`: PASS (0 warnings de código; solo warning de `authors` en Cargo.toml).
  - PE check de `target/debug/atole-cli.exe`: exporta `D3D12SDKVersion` y `D3D12SDKPath`; solo imports de sistema (`kernel32/ntdll/bcryptprimitives/VCRUNTIME140/api-ms-win-crt-*`), sin `d3d12.dll`, `dxgi.dll`, `dxcompiler.dll` ni `dxil.dll`.
- **Hitos ordenados (Fase 0):**
  1. **Hito 1 — `mh-emu` nativo en `crates/atole-mh` + puente con `atole-core`:** ✅ completado (portado v0.10.8, `TopologyCache` con retiro diferido por `last_used_fence`/`topo_fence`, presupuesto VRAM estricto, aislamiento/restauración de Root Signatures, sin proxy `d3d12.dll`; Agility `1.620.2` y ruta privada por CLI/env).
  2. **Hito 2 — Portar el runtime base Rust de `refs/vodka` v0.9.2 a `crates/atole-core`:** config/switches (`larp-core`), PE/loader (`larp-pe` + `larp-loader`), HLE (`larp-hle`) y host D3D12.X (`larp-gpu` mínimo).
  3. **Hito 3 — Aplicar guardrails de Vega 8 / GCN 5 en `crates/atole-amd-fallback`:** sin DXR (miss forms / indirect-light stand-in), `LARP_AMD_GLASS_PREPASS=0`, guarded shaders de AMD, `ATOLE_SKIP_SHADOW_MESH=far` y memory watchdog de 32 GB UMA; cablear `shaders/replace/`.
  4. **Hito 4 — Verificación integral en Vega 8:** build release, tests, smoke run, warm restart de caché de shaders/pipelines, mediciones capture-off (`ATOLE_CAPTURE=0` / `MESH_HYBRID_CAPTURE=0`) y comprobación visual separada.
- **Siguiente tarea atómica (1 solo foco):** **Hito 2 — Portar el runtime base Rust de `refs/vodka` v0.9.2 a `crates/atole-core`.**
  - Empezar por `larp-core` (config/switch/policy/logging), `larp-pe` + `larp-loader` y el mínimo de `larp-hle`/`larp-gpu` necesario para el bootstrap; conservar la selección de Agility SDK `1.620.2` ya integrada en `atole-core::agility`.
  - Criterio de aceptación: módulos base portados en `crates/atole-core`, `cargo test --workspace` en verde, sin rutas locales ni datos privados en el repo, y `docs/development/architecture.md` actualizado si cambia la estructura real de módulos.
- **No tocar / Pausado:**
  - Launcher gráfico (Tauri/UI)
  - DLSS / Streamline / Frame Generation propietario
  - Optimizaciones específicas de NVIDIA RTX
  - `mh-proxy` / `mh-warmer` (no portados: no hay proxy `d3d12.dll`)
  - Hitos 3–4 (esperar al cierre del Hito 2)

## Registro breve de relevos
| Fecha | Harness | Modelo | Commit | Resumen |
| :--- | :--- | :--- | :--- | :--- |
| Inicial | Human | N/A | — | Bootstrap de estructura ATOLE |
| 2026-12-23 | OpenCode | `deepseek-v4.1-flash` | `8206f20` + commit de sesión | Fase 0: UPSTREAM con hashes/mirrors y lote `shaders/replace/`, mapa productor -> consumidor, hitos Hito 1–4 |
| 2026-12-23 | OpenCode | `deepseek-v4.1-flash` | `42a3147` + commit de sesión | Hito 1: `mh-emu` v0.10.8 nativo en `atole-mh` (+ `mh-abi`/`mh-dxil`/`mh-d3d12-raw`), puente `atole-core` con Agility `1.620.2`, smoke por `--game-dir`/`ATOLE_GAME_DIR` |
