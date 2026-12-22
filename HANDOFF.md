# HANDOFF

- **Última sesión:** YYYY-MM-DD HH:MM | Harness: Human (Bootstrap) | Modelo: N/A
- **Rama y commit base:** `main` @ `initial` (pendiente primer commit tras inicializar Git)
- **Objetivo activo:** Fase 0 — Inicializar workspace `atole`, clonar referencias en `refs/`, descargar Agility SDK `1.620.2` e integrar `mh-emu` desde `mesh-hybrid-rs` dentro de `crates/atole-mh`.
- **Última verificación ejecutada:** Pendiente (`cargo test --workspace` tras setup inicial).
- **Siguiente tarea atómica (1 solo foco):**
  1. Verificar que `cargo test --workspace` compila y pasa en verde en el esqueleto inicial.
  2. Inspeccionar `refs/vodka` y `refs/mesh-hybrid-rs` para mapear las interfaces mínimas de `DispatchMesh` hacia `crates/atole-mh` en `docs/development/architecture.md`.
- **No tocar / Pausado:**
  - Launcher gráfico (Tauri/UI)
  - DLSS / Streamline / Frame Generation propietario
  - Optimizaciones específicas de NVIDIA RTX

## Registro breve de relevos
| Fecha | Harness | Modelo | Commit | Resumen |
| :--- | :--- | :--- | :--- | :--- |
| Inicial | Human | N/A | — | Bootstrap de estructura ATOLE |
