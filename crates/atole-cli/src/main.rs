use std::ffi::OsString;
use std::path::PathBuf;

use atole_amd_fallback::evaluate_memory_pressure;
use atole_core::agility::{self, AGILITY_SDK_RELEASE, AGILITY_SDK_VERSION};
use atole_core::mesh::{resolve_game_dir, DispatchHint, MeshBridge};
use atole_core::RuntimeConfig;

struct CliArgs {
    game_dir: Option<PathBuf>,
    require_game_dir: bool,
}

fn parse_args() -> Result<CliArgs, String> {
    let mut args = std::env::args_os().skip(1);
    let mut game_dir = None;
    let mut require_game_dir = false;
    while let Some(arg) = args.next() {
        let text = arg.to_string_lossy();
        if text == "--smoke" {
            require_game_dir = true;
        } else if text == "--game-dir" {
            let value = args
                .next()
                .ok_or_else(|| "--game-dir requires a path".to_owned())?;
            game_dir = Some(PathBuf::from(value));
        } else if let Some(value) = text.strip_prefix("--game-dir=") {
            if value.is_empty() {
                return Err("--game-dir= requires a path".to_owned());
            }
            game_dir = Some(PathBuf::from(value));
        } else if text == "--help" || text == "-h" {
            println!("Usage: atole-cli [--smoke] [--game-dir <PATH>]");
            println!("  ATOLE_GAME_DIR may be used instead of --game-dir.");
            std::process::exit(0);
        } else {
            return Err(format!("unknown argument: {text}"));
        }
    }
    Ok(CliArgs {
        game_dir,
        require_game_dir,
    })
}

fn run() -> Result<(), String> {
    let args = parse_args()?;
    // Keep the Agility data exports linked into the executable for the D3D12 loader.
    let _sdk_exports = (&agility::D3D12SDKVersion, &agility::D3D12SDKPath);

    let env_game_dir: Option<OsString> = std::env::var_os("ATOLE_GAME_DIR");
    let game_dir = resolve_game_dir(args.game_dir.as_deref(), env_game_dir.as_deref());

    let runtime_dir = agility::resolve_runtime_dir();
    let bridge = MeshBridge::init(&runtime_dir, game_dir.as_deref(), args.require_game_dir)
        .map_err(|e| e.to_string())?;

    let cfg = RuntimeConfig::from_env();
    let sample_mode = bridge.select_dispatch(
        DispatchHint {
            is_far_shadow_cascade: false,
            topology_cached: true,
        },
        cfg.skip_shadow_mesh_far,
    );
    let mem_status = evaluate_memory_pressure(8_192, cfg.memory_watchdog_limit_mb);

    println!("ATOLE v{} bootstrap diagnostics", env!("CARGO_PKG_VERSION"));
    println!("  agility_sdk:                 {AGILITY_SDK_RELEASE} (D3D12SDKVersion={AGILITY_SDK_VERSION})");
    println!("  agility_runtime_files:       ok");
    println!("  test_game_dir_set:           {}", bridge.game_dir.is_some());
    println!("  test_game_dir_present:       {}", bridge.game_dir.is_some());
    println!("  topology_cache_enabled:      {}", bridge.topology_cache_enabled);
    println!(
        "  topology_cache_budget_mib:   {}",
        bridge.topology_cache_budget_bytes >> 20
    );
    println!("  capture_enabled:             {}", cfg.capture_enabled);
    println!("  skip_shadow_mesh_far:        {}", cfg.skip_shadow_mesh_far);
    println!("  enable_amd_guarded_shaders:  {}", cfg.enable_amd_guarded_shaders);
    println!("  enable_dxr_fallback:         {}", cfg.enable_dxr_fallback);
    println!("  default_dispatch_mode:       {:?}", sample_mode);
    println!("  memory_watchdog_status:      {:?}", mem_status);
    Ok(())
}

fn main() {
    if let Err(error) = run() {
        eprintln!("atole-cli: {error}");
        std::process::exit(1);
    }
}
