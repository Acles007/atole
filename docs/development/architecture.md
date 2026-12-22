# Architecture Map (Producer -> Consumer)

## High-Level Data Flow

```text
[Console .exe (x86_64)]
        │
        ├── OS / Win32 / Xbox API calls ──► crates/atole-core (UMA WriteWatch + Page-Fault Sync)
        │
        ├── GFX10 Shaders ────────────────► Shader Translator (GFX10 -> DXIL)
        │                                       ├── shaders/replace/ (VODKA HLSL overrides)
        │                                       └── crates/atole-amd-fallback (AMD Guarded + No-DXR stand-in)
        │
        └── DispatchMesh / Indirect ──────► crates/atole-mh (mesh-hybrid-rs mh-emu: Tier-0 Indexed + TopologyCache)
                                                │
                                                ▼
                                    [D3D12 Agility SDK 1.620.2 -> AMD Vega 8 (GCN 5 / Wave64)]
```

## Crate Ownership

| Crate | Responsibility | Key Consumers |
| :--- | :--- | :--- |
| `atole-core` | Runtime lifecycle, memory sync (WriteWatch + ReadOnly fault trap), config env vars | `atole-cli`, `atole-mh`, `atole-amd-fallback` |
| `atole-mh` | Embedded `mesh-hybrid-rs` Tier-0 mesh shader emulation (`TopologyCache`, `R16_UINT`, `PSO` prewarm) | `atole-core` |
| `atole-amd-fallback` | AMD Adrenalin guarded shaders list, No-DXR indirect-light stand-in, shadow cascade culling, RAM watchdog | `atole-core`, `atole-mh` |
| `atole-cli` | Headless launcher, smoke runner, diagnostics and runtime verification entrypoint | Users, `scripts/verify-run.ps1` |
