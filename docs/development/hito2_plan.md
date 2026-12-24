# Hito 2 — Runtime base Rust desde `refs/vodka` v0.9.2

- **Upstream:** `refs/vodka` tag `v0.9.2` @ `330ec3044bb28214297d22537148ecd81efd78fd` (GPL-3.0, mirror `git.gtahub.st/skuza/vodka`).
- **Destino:** `crates/atole-core` (módulos base) + `crates/atole-cli` (`--boot-probe`).
- **Objetivo:** bootstrap PE + shims OS/Xbox mínimos + memoria UMA segura (32 GiB) + validación Agility SDK `1.620.2` y dispositivo D3D12 anfitrión, hasta la frontera de traducción de shaders / creación de pipelines (Hito 3).

## 1. Inventario y recorte

### 1.1 Portar ahora (base mínima para arrancar)

| Origen en `refs/vodka` | Responsabilidad | Destino en ATOLE | Notas de port |
| :--- | :--- | :--- | :--- |
| `crates/larp-core/src/{config,policy,switch,logging}.rs` | Configuración de rutas (`cache`/`data` fuera del repo), switches `LARP_*`→`ATOLE_*`, política anti-fugas y logging | `atole-core::{config,policy,switch,logging}` | Sin `anyhow`/`tracing`: `std` + sink de log propio. `LARP_*` queda como fallback legacy. |
| `crates/larp-pe/src/{image,layout,lib}.rs` | Parseo PE32+ AMD64: secciones, imports, delay imports, TLS, exports, CodeView | `atole-core::pe` | Reescrito sin crate `object` (solo `std`), aritmética checked y tests sintéticos. `implib.rs` (`.lib` COFF) diferido. |
| `crates/larp-loader/src/{prepare,resolve,thunks,windows,tls}.rs` | Copia parcheada del ejecutable (DLL sin entry/imports/TLS callbacks), mapeo con `LoadLibraryExW`, binding de imports, stubs deterministas, arranque del entrypoint | `atole-core::loader` | Subconjunto sin hooks/detours/diagnósticos. Stubs `UnimplementedPolicy::{Trap,ReturnZero}` reportan `dll!symbol` una vez sin `panic!` silencioso. |
| `crates/larp-hle/src/{lib,host,registry,modules/kernel,modules/xmem,modules/d3d12x}.rs` | Resolución HLE→host, política de pass-through, shims mínimos de kernel/archivos/hilos/memoria y frontera `d3d12_xs.dll` | `atole-core::hle` | `XMem*` básico con watchdog; kernel (`GetModuleHandle*`, `GetModuleFileName*`, `LoadLibrary*`, `GetProcAddress`) y `d3d12x` registran eventos de frontera. Módulos completos de audio/entrada/storage/red quedan para Hito 3/4. |
| `crates/larp-gpu/src/{watch,memory,ram,vram,cardmem}.rs` | Observación de escrituras (`GetWriteWatch`), fallback `PAGE_READONLY` + VEH, contabilidad de presión UMA | `atole-core::memory` | `MemoryWatchdog` (límite 28 672 MiB, aviso/trim al 85 %, aborto limpio si el commit amenaza el pagefile), `WriteWatchRegion` y `ReadOnlyWatch`. |
| `crates/larp-gpu/src/{device,dxgi,host}.rs` (solo sondeo) | Selección de adaptador y creación de dispositivo D3D12 con Agility SDK `1.620.2`; consulta `MeshShaderTier`/`RaytracingTier` | `atole-core::gpu` | Carga dinámica vía `mh-d3d12-raw` (`RealDxgi`/`RealD3D12`), 0 imports estáticos prohibidos. |
| `apps/larp/src/{agility,run}.rs` (bootstrap) | Validación de runtime Agility y arranque controlado | `atole-core::{agility,boot}` + `atole-cli --boot-probe` | Logs solo en `logs/` (gitignored), resumen sanitizado, timeout por proceso hijo. |

### 1.2 Diferir a Hito 3

- `crates/larp-shader/src/**` completo (GFX10→DXIL, IR, emisión, `PSV0`, root bindings).
- `crates/larp-gpu/src/{list,queue,resource,heaps,descriptor,root,pipeline,shader_replace,shader_cache,rt,shadow,draw,indirect,frame,...}`: host D3D12.X completo, PSOs y reemplazos HLSL.
- `crates/larp-hle/src/modules/{audio,apu,dsp,gameinput,dstorage,files(completo),lifecycle(completo),net,xgame,xgameruntime(completo),xg,system(completo),xmem(completo)}` y `larp-core::pad`.
- `crates/larp-game`, `larp-formats`, `larp-deflate`, `larp-opus`, `larp-pipeline`: hooks específicos, formatos/compresión/audio y caché offline de pipelines.
- `apps/larp/src/{hooks,mods,subrender,translate,evidence,...}`: parches por build, UI de prompts, journal de traducción.
- Guardrails de `crates/atole-amd-fallback` cableados a shaders/pipelines y `shaders/replace/`.

### 1.3 Excluir permanentemente en esta fase

- `launcher/` (Tauri/UI) y cualquier instalador gráfico.
- DLSS / Streamline / Frame Generation propietario (`larp-gpu/src/{dlss,dlssfg,streamline,xess,reflex,aftermath}`).
- Overlays propietarios / telemetría NVIDIA (`larp-gpu/src/{nvprofile,overlay,perf_flags}`, `larp-overlay`, `larp-ultrawide`).
- `larp-tracy` (profiler) en el binario de runtime.
- `mh-proxy` / `mh-warmer` (sin proxy `d3d12.dll`, cerrado en Hito 1).

## 2. Dependencias externas y licencias

- **Decisión:** no añadir crates externos nuevos en Hito 2. Se usan:
  - `std` (Rust),
  - `windows-sys = 0.101` (MIT OR Apache-2.0; ya fijado por `atole-mh`/`mh-d3d12-raw`),
  - `atole-mh` / `mh-d3d12-raw` (GPL-3.0-or-later, workspace; cargadores dinámicos ya auditados),
  - `atole-amd-fallback` (workspace; watchdog).
- **Evitados frente a `refs/vodka`:** `object` (parser PE propio), `anyhow`/`thiserror` (errores `std`), `tracing`/`tracing-subscriber` (logger propio), `blake3` (huella FNV local para el nombre de la copia preparada), `iced-x86` (sin parcheo de bucles `clzero` en esta fase), `mimalloc`, `opus-pure`, `zlib-rs`, `fast-bcpack`.
- Todo el código portado conserva GPL-3.0-or-later y se registra en `UPSTREAM.md` con commit exacto.

## 3. Criterios de aceptación y verificación

1. `cargo test --workspace`: 100 % PASS, tests sintéticos para parser PE, resolución de imports/stubs y memoria UMA/WriteWatch/VEH.
2. `cargo clippy --workspace --all-targets -- -D warnings`: 0 warnings.
3. `cargo build --release --workspace`: OK.
4. PE de `atole-cli.exe`: exports `D3D12SDKVersion=620` / `D3D12SDKPath=.\D3D12\`, 0 imports estáticos de `d3d12.dll`, `dxgi.dll`, `dxcompiler.dll`, `dxil.dll`, `MSVCP140.dll`.
5. `scripts/verify-run.ps1 -Mode smoke`: PASS.
6. `atole-cli --boot-probe --timeout-secs 20` contra el directorio privado (solo vía `--game-dir`/`ATOLE_GAME_DIR`/`verify-run.ps1`) con logs en `logs/` y resumen sanitizado sin rutas privadas.

## 4. Frontera conocida hacia Hito 3

El `--boot-probe` debe reportar la etapa alcanzada (PE mapeado, imports enlazados, hilo de entrypoint iniciado, eventos `D3D12ConfigureVirtualMemoryX`/`D3D12XboxCreateDevice`, primer stub faltante o fallo). La traducción de shaders GFX10→DXIL, creación de PSOs y binding de root signatures se implementan en Hito 3; no se simula como éxito en Hito 2.
