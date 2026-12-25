use std::ffi::OsString;
use std::path::{Path, PathBuf};

use atole_amd_fallback::{evaluate_memory_pressure, AmdPolicy};
use atole_core::agility::{self, AGILITY_SDK_RELEASE, AGILITY_SDK_VERSION};
use atole_core::boot::{self, BootProbeOptions, BOOT_LOG_ENV};
use atole_core::gpu::{self, HostGpuProbe};
use atole_core::mesh::{resolve_game_dir, DispatchHint, MeshBridge};
use atole_core::presenter::{parse_frame_list, DUMP_FRAME_ENV};
use atole_core::{amd_policy_summary, gpu_caps_summary, RuntimeConfig};

struct CliArgs {
    game_dir: Option<PathBuf>,
    require_game_dir: bool,
    boot_probe: bool,
    boot_child: bool,
    validate_dxil: bool,
    timeout_secs: u64,
    dump_frame_on_present: Option<String>,
}

fn parse_dump_frames_arg(raw: &str) -> Result<String, String> {
    let frames =
        parse_frame_list(raw).map_err(|error| format!("--dump-frame-on-present: {error}"))?;
    Ok(frames
        .iter()
        .map(u64::to_string)
        .collect::<Vec<_>>()
        .join(","))
}

fn parse_args() -> Result<CliArgs, String> {
    let mut args = std::env::args_os().skip(1);
    let mut game_dir = None;
    let mut require_game_dir = false;
    let mut boot_probe = false;
    let mut boot_child = false;
    let mut validate_dxil = false;
    let mut timeout_secs = 20u64;
    let mut dump_frame_on_present = None;
    while let Some(arg) = args.next() {
        let text = arg.to_string_lossy();
        if text == "--smoke" {
            require_game_dir = true;
        } else if text == "--boot-probe" {
            boot_probe = true;
        } else if text == "--boot-probe-child" {
            boot_child = true;
        } else if text == "--validate-dxil" {
            validate_dxil = true;
        } else if text == "--dump-frame-on-present" {
            let value = args
                .next()
                .ok_or_else(|| "--dump-frame-on-present requires a frame number".to_owned())?;
            dump_frame_on_present = Some(parse_dump_frames_arg(&value.to_string_lossy())?);
        } else if let Some(value) = text.strip_prefix("--dump-frame-on-present=") {
            dump_frame_on_present = Some(parse_dump_frames_arg(value)?);
        } else if text == "--timeout-secs" {
            let value = args
                .next()
                .ok_or_else(|| "--timeout-secs requires a value".to_owned())?;
            timeout_secs = value
                .to_string_lossy()
                .parse::<u64>()
                .map_err(|_| "--timeout-secs requires a positive integer".to_owned())?
                .clamp(1, 600);
        } else if let Some(value) = text.strip_prefix("--timeout-secs=") {
            timeout_secs = value
                .parse::<u64>()
                .map_err(|_| "--timeout-secs requires a positive integer".to_owned())?
                .clamp(1, 600);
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
            println!(
                "Usage: atole-cli [--smoke] [--game-dir <PATH>] [--dump-frame-on-present <N>]"
            );
            println!("       atole-cli --boot-probe [--timeout-secs <SECS>] [--game-dir <PATH>] [--dump-frame-on-present <N>]");
            println!("       atole-cli --validate-dxil");
            println!("  ATOLE_GAME_DIR may be used instead of --game-dir.");
            println!("  --boot-probe runs a bounded, logged, local smoke boot (logs/ only).");
            println!("  --validate-dxil compiles synthetic HLSL and validates PSOs with D3D12.");
            println!("  --dump-frame-on-present <N>  diagnostic: comma-separated 1-based present");
            println!("                              frame(s) saved under captures/ only when");
            println!("                              ATOLE_CAPTURE=1 (BMP for RGBA8/BGRA8, raw otherwise).");
            std::process::exit(0);
        } else {
            return Err(format!("unknown argument: {text}"));
        }
    }
    Ok(CliArgs {
        game_dir,
        require_game_dir,
        boot_probe,
        boot_child,
        validate_dxil,
        timeout_secs,
        dump_frame_on_present,
    })
}

fn run() -> Result<(), String> {
    let args = parse_args()?;
    if let Some(frames) = args.dump_frame_on_present.as_deref() {
        // Propagates to the boot-probe child (inherited environment) and is
        // read by the presenter; gated on ATOLE_CAPTURE=1 there.
        std::env::set_var(DUMP_FRAME_ENV, frames);
    }
    // Keep the Agility data exports linked into the executable for the D3D12 loader.
    let _sdk_exports = (&agility::D3D12SDKVersion, &agility::D3D12SDKPath);

    if args.validate_dxil {
        return atole_core::dxil_validation::run_cli();
    }

    let env_game_dir: Option<OsString> = std::env::var_os("ATOLE_GAME_DIR");
    let game_dir = resolve_game_dir(args.game_dir.as_deref(), env_game_dir.as_deref());

    if args.boot_child {
        let game_dir = game_dir.ok_or_else(|| {
            "boot probe child requires --game-dir or ATOLE_GAME_DIR".to_owned()
        })?;
        let log_path = std::env::var_os(BOOT_LOG_ENV)
            .map(PathBuf::from)
            .ok_or_else(|| "boot probe child requires ATOLE_BOOT_PROBE_LOG".to_owned())?;
        return boot::child_boot(&game_dir, &log_path);
    }

    if args.boot_probe {
        let game_dir = game_dir.ok_or_else(|| {
            "boot probe requires --game-dir or ATOLE_GAME_DIR".to_owned()
        })?;
        let log_dir: PathBuf = std::env::current_dir()
            .map(|dir| dir.join("logs"))
            .unwrap_or_else(|_| Path::new("logs").to_path_buf());
        let options = BootProbeOptions {
            game_dir,
            timeout_secs: args.timeout_secs,
            log_dir,
        };
        return boot::run_boot_probe(&options);
    }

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
    if let Ok(probe) = gpu::probe_host() {
        let policy = RuntimeConfig::amd_policy_for(&probe);
        for line in gpu_policy_summary_lines(&probe, &policy) {
            println!("{line}");
        }
    }
    Ok(())
}

/// Sanitized GPU capability and AMD policy lines printed by normal mode.
fn gpu_policy_summary_lines(probe: &HostGpuProbe, policy: &AmdPolicy) -> [String; 2] {
    [
        format!("  gpu_caps:                    {}", gpu_caps_summary(probe)),
        format!("  amd_policy:                  {}", amd_policy_summary(policy)),
    ]
}

fn main() {
    if let Err(error) = run() {
        eprintln!("atole-cli: {error}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use atole_core::gpu::HostAdapterInfo;

    fn vega8_probe() -> HostGpuProbe {
        HostGpuProbe {
            adapter: HostAdapterInfo {
                name: "synthetic".to_owned(),
                vendor_id: 0x1002,
                device_id: 0x15e7,
                adapter_index: 0,
                adapter_luid: 0,
                dedicated_vram_mb: 0,
                shared_system_memory_mb: 0,
                video_memory: None,
                driver_fingerprint: 0,
            },
            feature_level: 0xc100,
            mesh_shader_tier: 0,
            raytracing_tier: 0,
            resource_binding_tier: 3,
            wave_lane_count_min: 64,
            wave_lane_count_max: 64,
            wave64_required: true,
            highest_shader_model: 0x65,
            supports_sm66: false,
            device_created: true,
        }
    }

    #[test]
    fn dump_frame_arg_parses_commas_and_rejects_non_positive_or_invalid() {
        assert_eq!(parse_dump_frames_arg("10, 2,10").unwrap(), "2,10");
        assert_eq!(parse_dump_frames_arg("7").unwrap(), "7");
        for bad in ["", "0", "-1", "1,0", "1,abc", "1,,2"] {
            assert!(parse_dump_frames_arg(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn gpu_policy_lines_report_caps_and_amd_policy() {
        let probe = vega8_probe();
        let policy = AmdPolicy::for_host(0x1002, 0x15e7, 0, 64, 64);
        let lines = gpu_policy_summary_lines(&probe, &policy);
        assert!(lines[0].starts_with("  gpu_caps:"), "{}", lines[0]);
        assert!(lines[0].contains("wave_lanes=64..64"), "{}", lines[0]);
        assert!(lines[0].contains("highest_shader_model=0x65"), "{}", lines[0]);
        assert!(lines[0].contains("supports_sm66=false"), "{}", lines[0]);
        assert!(lines[0].contains("resource_binding_tier=3"), "{}", lines[0]);
        assert!(lines[1].starts_with("  amd_policy:"), "{}", lines[1]);
        assert!(lines[1].contains("no_dxr=true"), "{}", lines[1]);
        assert!(lines[1].contains("guarded_replacements=false"), "{}", lines[1]);
        assert!(lines[1].contains("glass_prepass=false"), "{}", lines[1]);
        assert!(lines[1].contains("skip_shadow_mesh=far"), "{}", lines[1]);
        assert!(lines[1].contains("fsr=false"), "{}", lines[1]);
        assert!(lines[1].contains("frame_generation=false"), "{}", lines[1]);
        assert!(lines[1].contains("wave64_native=true"), "{}", lines[1]);
    }
}
