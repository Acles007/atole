# HANDOFF

- **Última sesión:** 2026-12-26 | Harness: Antigravity | Modelo: Gemini Neon (High) (cierre y commit del Hito 4D follow-up implementado con Gemini Neon (Medium) en `c814f5a`; pendiente `git push` humano).
- **Rama y base:** `feat/hito4d-vram-local-and-first-3d` en `c814f5a` (base `0a17785`/`bade9c1`); árbol de trabajo limpio tras commit de handoff; `refs/` sin tocar; `opencode.jsonc`/`.opencode/` preservados; pendiente de `git push` humano.
- **Objetivo activo:** Hito 4D completado hasta primer render 4K nítido y completo (**99.90 % no-negro**, `SELECTOR DE PERFIL  (Y)  PLAYER  (A)`, **5,585 MiB `DEFAULT` / 6,680–6,757 MiB DXGI local**, 0 crashes/`DEVICE_REMOVED`/`pso_failed`). Listo para abrir Hito 5 (`feat/hito5-playable-and-release`).
- **Chequeo `mesh-hybrid`:** `scripts/check-mesh-sync.ps1` = **SYNCED** en ambos: `mesh-hybrid-rs` `v0.10.12` @ `5ed1d7e` en `refs/` y local (`crates/atole-mh` en `v0.10.11` @ `2ddbe9f` incl. `v0.10.10` @ `8e6ee29`; portar `v0.10.12` como primer paso de Hito 5); `mesh-hybrid` `v0.10.7` @ `ab75d3e` (sin deltas Vega 8 faltantes).
- **ABI / versiones:** ABI 11 / MHMI v1 / MHPL v1 / `pso_cache` v2; `TRANSLATOR_VERSION=atole-shader-v0.9.2+miss1+wave32cap1`; Agility `1.620.2`; pagefile 6,511 MiB (recomendado 24,576 MiB).

## Cambios aplicados en Hito 4D follow-up (commit `c814f5a`)

- **Fix `0xC0000005` @ title RVA `0x5ebea38` (`mh_bridge.rs`, `d3d12_host.rs`):** `register_title_va_backing` consulta slot 11 (`GetGPUVirtualAddress`) solo para buffers; `wrap_title_va_mapped_resource` y `wrap_mapped_texture` acotan el override de slot 11 a texturas lineales no-buffer (sin filtrar VAs de CPU en texturas `DEFAULT` tiled).
- **Mirror de fences GPU (`console_fence.rs`, `console_queue.rs`):** hilo daemon `atole-fence-mirror` con `SetEventOnCompletion` que sincroniza `ConsoleFence::value_mirror` en cada `signal()`, eliminando el stall `mwaitx` de 30 s @ title RVA `0x4fb0c03`.
- **Estabilidad VEH y pausa del hang detector (`hle/events.rs`, `d3d12_host.rs`):** `RtlLookupFunctionEntry` recibe `NULL` como tabla de historial, guarda de re-entrada `thread_local!`, sonda opt-in `ATOLE_DUMP_THREADS_ON_AV` / `ATOLE_DUMP_THREADS_AT_SECS`, y RAII `TitleHangDetectorPauseGuard` alrededor de traducción de shaders y creación de PSOs.
- **Watchdog UMA y caché de snapshot OS (`memory.rs`):** compara `process_commit_mb` (`K32GetProcessMemoryInfo`) contra el techo UMA manteniendo intacta la guardia global `commit_headroom_mb`, throttle de 5 s en `trim`, y caché conservadora de 100 ms / 32 MiB sin locks durante llamadas OS (elimina falsos `memory_watchdog_abort` y el stall de 42 s en `XMemMapPhysicalPages`).
- **Shadowing VB/IB en `XMem` crudo y harvest (`console_list.rs`, `d3d12_host.rs`, `presenter.rs`):** permite sombrear VB/IB respaldados en `XMem` crudo (validados por `readable_range` y topes acotados), eleva `TitleShadowCache` acotado a `256 MiB` / `8,192` entradas con harvest seguro tras GPU-idle en `Present`, y añade contadores atómicos `draw_summary` / `dispatch_mesh_summary`.
- **Expansión `RECTLIST` (`d3d12_host.rs`, `UPSTREAM.md`):** sintetiza y adjunta `larp_shader::emit::rect_list_gs` en PSOs gráficos y de stream con `CONSOLE_TOPOLOGY_TYPE_RECTANGLES` (`19`), reemplazando subobjetos `GS` vacíos in-place y con reintento seguro sin GS.

## Verificación final (sobre `c814f5a`)

- `cargo test --workspace`: **PASS** — **963 passed, 0 failed, 9 ignored (41 suites)**.
- `cargo clippy --workspace --all-targets -- -D warnings`: **PASS** (0 warnings).
- `cargo build --release --workspace`: **PASS**.
- **Pasada A** (`ATOLE_CAPTURE=0`, `logs/boot-probe-1798261871007.log`, `122,164 ms` limpia):
  - `default_local_mb=5585` (**99.2 %**, 4,582 recursos), `custom_l0_mb=45` (0.8 %), **`dxgi_local_usage_mb=6680 / 19646`**.
  - `6,240+` `Present()` a ~60 FPS (`hr=0x00000000`), `draw_instanced=18,618`, `draw_indexed=42,822`, `dispatch_mesh=0`.
  - `0` excepciones fatales, `0 device_removed`, `0 pso_failed`, `0 memory_watchdog_trim`, `0 memory_watchdog_abort`.
- **Pasada B** (`ATOLE_CAPTURE=1`, `logs/boot-probe-1798264041751.log`, `152,728 ms` limpia):
  - `rect_gs_attached` (`kind=stream`) en **100+ PSOs** (`0 rect_gs_emit_failed`, `0 rect_gs_pso_retry`, `0 pso_failed`, `0 device_removed`).
  - `default_local_mb=5585` (**97.5 %**), `dxgi_local_usage_mb=6757 / 19646`, `4,170+` `Present()`, `draw_instanced=12,219`, `draw_indexed=20,549`.
  - Frames 4K (3840×2160) `2400`, `3000`, `3600`: **`nonblack_pct=99.90%`, `mean=32.33,32.33,44.30`** (salto exacto 2× desde `49.91%` / `16.28,16.28,22.25`). Inspección visual de `frame 2400`: fondo uniforme sin corte diagonal y prompt completo y nítido **`SELECTOR DE PERFIL  (Y)  PLAYER  (A)`**.

## Limitaciones conocidas / no tocar

- Carrera de arranque no determinista (~50 %) alrededor de `+18.5 s` donde el título queda en `432 MiB` / `draw_indexed=0`.
- `DispatchMesh=0` todavía porque el título espera input `(A)` en la pantalla de perfil/inicio (se desbloquea en Hito 5 Bloque 1).
- `mesh-hybrid-rs v0.10.12` (`5ed1d7e`) pendiente de portar a `crates/atole-mh`.
- Pagefile local actual: `6,511 MiB` vs `24,576 MiB` recomendado.
- No tocar `refs/`, `AGENTS.local.md`, `opencode.jsonc`/`.opencode/`.

## Siguiente tarea atómica

Cortar la rama `feat/hito5-playable-and-release` desde `HEAD` (previo `git push` si el usuario lo desea), portar `mesh-hybrid-rs v0.10.12` (`5ed1d7e`) a `crates/atole-mh` (`cargo test --workspace` + `clippy` PASS), y luego arrancar **Hito 5 Bloque 1** (Input `GameInput`/`XInput` + teclado/ratón, Audio WASAPI y `FrameClock` `--fps-cap 30` desde `refs/vodka` v0.9.2) para avanzar con `(A)` al mundo 3D y validar `DispatchMesh > 0`.

## Historial de handoff

| Fecha | Sesión | HEAD | Resultado |
| :--- | :--- | :--- | :--- |
| 2026-12-25 | Hito 4B OpenCode `deepseek-v4.1-flash` | `e381b10` | Aislado/corregido DEVICE_HUNG; tests 851/0/9. |
| 2026-12-25 | Hito 4C OpenCode `deepseek-v4.1-flash` | `59e9a2f` | Shadows de título, replay vistas colocadas, fallback RT-miss. |
| 2026-12-25 | Auditoría cierre Hito 4B follow-up OpenCode | `0084837`/`dfcc969` | Correcciones UMA/VEH/caché/descriptores; tests 949/0/9; RTV 67 + `0x887a0001` abiertos. |
| 2026-12-25 | Hito 4D + auditoría independiente Antigravity Gemini Neon (Medium) | `0a17785` | `DEFAULT/LOCAL` 99.6 % (1784 MiB / DXGI 2535 MiB), watchdog 28734, `pso_failed=0` (60,164 PSOs / 2,921 mesh), `0 device_removed`; auditoría independiente limpia (0 Crítico/Alto/Medio), tests 953/0/9, clippy/smoke PASS, `check-mesh-sync.ps1` SYNCED; único bloqueo `0xC0000005` en `memset(0,0,0x40000)` @ `0x5ebea38`. |
| 2026-12-26 | Hito 4D follow-up Antigravity Gemini Neon (High) | `c814f5a` | Resueltos `0x5ebea38`, stall fence `0x4fb0c03`, falsos aborts/stall `XMemMapPhysicalPages`, VB/IB shadow en `XMem` crudo y `rect_list_gs` en stream PSOs; **99.90 % UI 4K nítida** (`SELECTOR DE PERFIL (Y) PLAYER (A)`), `5,585 MiB DEFAULT` / `6,680–6,757 MiB` DXGI local, tests 963/0/9, clippy/release PASS; listo para `git push` y Hito 5. |
