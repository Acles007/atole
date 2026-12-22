use atole_amd_fallback::evaluate_memory_pressure;
use atole_core::RuntimeConfig;
use atole_mh::{select_dispatch_mode, DispatchHint};

fn main() {
    let cfg = RuntimeConfig::from_env();
    let sample_mode = select_dispatch_mode(
        DispatchHint {
            is_far_shadow_cascade: false,
            topology_cached: true,
        },
        cfg.skip_shadow_mesh_far,
    );
    let mem_status = evaluate_memory_pressure(8_192, cfg.memory_watchdog_limit_mb);

    println!("ATOLE v{} — bootstrap diagnostics", env!("CARGO_PKG_VERSION"));
    println!("  capture_enabled:            {}", cfg.capture_enabled);
    println!("  skip_shadow_mesh_far:       {}", cfg.skip_shadow_mesh_far);
    println!("  enable_amd_guarded_shaders: {}", cfg.enable_amd_guarded_shaders);
    println!("  enable_dxr_fallback:        {}", cfg.enable_dxr_fallback);
    println!("  default_dispatch_mode:      {:?}", sample_mode);
    println!("  memory_watchdog_status:     {:?}", mem_status);
}
