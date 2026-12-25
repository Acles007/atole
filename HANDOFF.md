# HANDOFF

- **Última sesión:** 2026-12-25 | Harness: Antigravity | Modelo: Gemini Neon (Medium) (Sesión auditora independiente: Hito 4D auditado limpio y commiteado en `0a17785`, listo para `git push`).
- **Rama y base:** `feat/hito4d-vram-local-and-first-3d` en `0a17785` (base `dfcc969`, Hito 4B follow-up auditado); árbol de trabajo limpio tras commit de handoff; `refs/` sin tocar; `opencode.jsonc`/`.opencode/` preservados.
- **Objetivo activo:** Hito 4D — resolver infrauso VRAM `LOCAL` (logrado: **99.6 % `DEFAULT/LOCAL`, 1784 MiB / DXGI 2535 MiB**), paridad `v0.10.10`/`v0.10.11` (logrado) y alcanzar primer frame no-negro + `DispatchMesh` (bloqueado por un único `0xC0000005`).
- **Chequeo `mesh-hybrid`:** `scripts/check-mesh-sync.ps1` = **SYNCED** en ambos: `mesh-hybrid-rs` `v0.10.12` @ `5ed1d7e` en `refs/` y local (`crates/atole-mh` ya está en `v0.10.11` @ `2ddbe9f` incl. `v0.10.10` @ `8e6ee29`; `v0.10.12` queda pendiente); `mesh-hybrid` `v0.10.7` @ `ab75d3e` (sin deltas Tier-0/Vega 8 faltantes).
- **ABI / versiones:** ABI 11 / MHMI v1 / MHPL v1 / `pso_cache` v2; `TRANSLATOR_VERSION=atole-shader-v0.9.2+miss1+wave32cap1`; Agility `1.620.2`; pagefile 6,511 MiB (recomendado 24,576 MiB).

## Cambios aplicados en Hito 4D (commit `0a17785`)

- **Telemetría DXGI `QueryVideoMemoryInfo` (`gpu.rs`, `d3d12_host.rs`, `lib.rs`, `main.rs`):** `IID_IDXGI_ADAPTER3`, slot 14, `DxgiQueryVideoMemoryInfo` (32 B test), `HostAdapterInfo.video_memory`, `query_host_video_memory_by_luid`, contadores `AtomicU64` por heap y `stage=heap_vram_summary` con throttle 5 s.
- **Política de heaps `LOCAL` (`d3d12_host.rs`):** `ConsoleResourceOrigin` (`CreateAtAddress { linear_texture }` vs `Committed`). Todo `CreateResourceAtAddress` va a `DEFAULT/LOCAL` salvo texturas 2D lineales sin flags (`0x100`/`1` → `CustomUma`). En `Committed`, sólo buffers `COMMON`/`GENERIC_READ` sin flags van a `Upload`.
- **Watchdog UMA+LOCAL (`memory.rs`, `d3d12_host.rs`):** `compute_uma_watchdog_limit_mib` + `configure_global_watchdog_for_uma`. Como Vega 8 reporta pool unificado (`local_budget_mb=19646`, `non_local_budget_mb=0`), usa `dedicated_vram_mb` (8175 MiB) + RAM visible (24478 MiB) → `limit_mb=28734 MiB` (sin doble conteo).
- **Format stand-ins y vistas seguras (`d3d12_host.rs`):** `target_format` (86/115→28, 67→10 vía `CheckFeatureSupport`, `TYPED_UAV=0x0200_0000`) en PSO stream/legacy, `sanitize_resource_desc`, `GetResourceAllocationInfo2`, `AlignedClearValue`, RTV/UAV/SRV y vistas colocadas. `uav_resource_compatible`/`srv_resource_compatible` sustituyen por vista nula cuando falta `ALLOW_UNORDERED_ACCESS`, es depth tipado o tiene `DENY_SHADER_RESOURCE` (**0 `device_removed` `0x887a0001`**).
- **Static samplers y Title-VA `Map`/`Unmap` (`d3d12_host.rs`):** `build_root_signature_plan` divide samplers estáticos en conflicto entre etapas distintas por visibilidad `D3D12_SHADER_VISIBILITY_*` (**`pso_failed=0`**). `wrap_title_va_mapped_resource` (slots 2/8/9) devuelve VA del título en `Map()` para recursos `DEFAULT` de `CreateResourceAtAddress`.

## Verificación final (auditoría independiente sobre `0a17785`)

- `cargo test --workspace`: **PASS** — **953 passed, 0 failed, 9 ignored (41 suites)**.
- `cargo clippy --workspace --all-targets -- -D warnings`: **PASS** (0 warnings).
- `cargo build --release --workspace`: **PASS** (0 warnings).
- `scripts/verify-run.ps1 -Mode smoke`: **PASS** (`ATOLE_CAPTURE=0`, Agility `1.620.2`, `wave_lanes=64..64`, `highest_shader_model=0x67`, `no_dxr=true`, `wave64_native=true`, `memory_watchdog_status=Normal`).
- **Pasada A** (`ATOLE_CAPTURE=0`, `--boot-probe --timeout-secs 120`, `logs/boot-probe-1798238643972.log`):
  - `default_local_mb=1784` (**99.6 %**, 3,536 recursos), `custom_l0_mb=5` (0.3 %, 11), `upload_mb=0` (0.0 %, 3), `other_mb=0` (9).
  - DXGI: `local_usage_mb=2535 / 19646`, `non_local_usage_mb=0`; pico `process_commit_mb=11581 MiB`; watchdog `limit_mb=28734`.
  - **60,164 PSOs** (**2,921 `mesh_pso_created`**), **`pso_failed=0`**, **210 shaders traducidos**, **111,517 hits caché**, `0 device_removed`, `0 MAP_INVALIDHEAP`, `0 memory_watchdog_abort`, `51` fallbacks barycentrics, `1 present hr=0x0`, **`0 DispatchMesh`**.
  - Salió a los **56.7 s** (`0xC0000005`, sin loop de frames; p50/p95/p99 N/A).
- **Pasada B** (`ATOLE_CAPTURE=1`, `--dump-frame-on-present 1,2,3,4,5,10`, 90 s, `logs/boot-probe-1798238722823.log`): 4 BMP 3840×2160 (`captures/frame-1..4-17982387*.bmp`, 24,883,254 B), todos **`nonblack_pct=0.00`**, `mean=0.00,0.00,0.00` (`non_zero_bytes=0`).

## Bloqueador único restante

- **`0xC0000005` en `VCRUNTIME140.dll!memset(0x0, 0, 0x40000)`** (262,144 B) llamado desde **title RVA `0x5ebea38`** (`unwind: 0x5ebea38 -> 0x5b82eb9 -> 0x5b82e26 -> 0x2620a8b`, cadena `water_deferred_draw` en stack) tras superar 60,164 PSOs y `uav_view_incompatible_nulled`. `wrap_title_va_mapped_resource` no lo eliminó, por lo que el `NULL` no proviene de `ID3D12Resource::Map()`.
- Notas secundarias: `nonblack_pct=0.00`, `0 DispatchMesh`, `mesh-hybrid-rs v0.10.12` pendiente, fallback `SV_Barycentrics` real degradado, pagefile bajo recomendación.

## Siguiente tarea atómica

Aislar el único bloqueador restante: **determinar qué llamada previa en title RVA `0x5ebea38` devuelve `NULL` hacia `memset(0x0, 0, 0x40000)`**, corregirlo con test de regresión y desbloquear `DispatchMesh` + primer frame no-negro (`nonblack_pct > 0`).

## Historial de handoff

| Fecha | Sesión | HEAD | Resultado |
| :--- | :--- | :--- | :--- |
| 2026-12-25 | Hito 4B OpenCode `deepseek-v4.1-flash` | `e381b10` | Aislado/corregido DEVICE_HUNG; tests 851/0/9. |
| 2026-12-25 | Hito 4C OpenCode `deepseek-v4.1-flash` | `59e9a2f` | Shadows de título, replay vistas colocadas, fallback RT-miss. |
| 2026-12-25 | Auditoría cierre Hito 4B follow-up OpenCode | `0084837`/`dfcc969` | Correcciones UMA/VEH/caché/descriptores; tests 949/0/9; RTV 67 + `0x887a0001` abiertos. |
| 2026-12-25 | Hito 4D + auditoría independiente Antigravity Gemini Neon (Medium) | `0a17785` | `DEFAULT/LOCAL` 99.6 % (1784 MiB / DXGI 2535 MiB), watchdog 28734, `pso_failed=0` (60,164 PSOs / 2,921 mesh), `0 device_removed`; auditoría independiente limpia (0 Crítico/Alto/Medio), tests 953/0/9, clippy/smoke PASS, `check-mesh-sync.ps1` SYNCED; listo para `git push`; único bloqueo `0xC0000005` en `memset(0,0,0x40000)` @ `0x5ebea38`. |
