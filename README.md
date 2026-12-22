# ATOLE

Capa de compatibilidad experimental en **Rust** orientada a ejecutar binarios `.exe` de consola de arquitectura moderna en PCs con GPUs **sin Mesh Shaders por hardware (Tier-0) y sin Ray Tracing (DXR)**, diseñada y probada principalmente sobre **AMD Radeon Vega 8 (Ryzen 7 7730U, 32 GB UMA)** con **Windows 10 + DirectX 12 Agility SDK 1.620.2**.

## Pilares técnicos

- **Base runtime en Rust (`crates/atole-core`)**: sincronización de memoria unificada (`WriteWatch` + fallos de página en solo lectura), traducción de llamadas de sistema y gestión de caché de shaders inspirada en la arquitectura de VODKA.
- **Emulación Mesh Shader Tier-0 integrada (`crates/atole-mh`)**: integración directa del motor `mh-emu` de `mesh-hybrid-rs` (**Tier-0 Indexed + TopologyCache en VRAM + precalentamiento offline de PSOs**) sin la sobrecarga de un proxy `d3d12.dll` externo.
- **Rutas AMD GCN / No-DXR (`crates/atole-amd-fallback`)**: soporte para *guarded shaders* de AMD Adrenalin, reemplazos HLSL sin `TraceRay` (*indirect-light stand-in*), descarte selectivo de sombras lejanas (`ATOLE_SKIP_SHADOW_MESH=far`) y *memory watchdog* para equipos con 32 GB de RAM.

## Inicio rápido

```powershell
# 1. Activar hooks de firma y privacidad
git config core.hooksPath .githooks

# 2. Compilar y ejecutar tests unitarios del workspace
cargo test --workspace

# 3. Descargar DirectX 12 Agility SDK 1.620.2 en runtime/D3D12
powershell -ExecutionPolicy Bypass -File scripts/get-runtimes.ps1
```

## Flujo de trabajo con IA (Antigravity + OpenCode)

Consulta `AGENTS.md`, `HANDOFF.md` y `.agents/skills/` para las reglas de sesión, verificación dual (rendimiento sin captura + validación visual) y firmas obligatorias de commits.

## Aviso legal y atribución

Este repositorio no distribuye ejecutables, assets ni archivos propietarios de ningún título comercial. Consulta `UPSTREAM.md` para los créditos a proyectos comunitarios y licencias aplicables.
