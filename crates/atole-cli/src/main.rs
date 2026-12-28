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
    cache_dir: Option<PathBuf>,
    preset: Option<String>,
    fps_cap: Option<u32>,
    res: Option<String>,
    require_game_dir: bool,
    boot_probe: bool,
    boot_child: bool,
    validate_dxil: bool,
    warm_cache: bool,
    timeout_secs: u64,
    dump_frame_on_present: Option<String>,
    capture_log: Option<PathBuf>,
    shader_dirs: Vec<PathBuf>,
}

const VALID_RES: &[&str] = &["540p", "720p", "1080p", "native"];

fn parse_res_arg(raw: &str) -> Result<String, String> {
    let lower = raw.trim().to_ascii_lowercase();
    if VALID_RES.contains(&lower.as_str()) {
        Ok(lower)
    } else {
        Err(format!(
            "--res must be one of 540p, 720p, 1080p, native (got `{raw}`)"
        ))
    }
}

fn parse_fps_cap_arg(raw: &str) -> Result<u32, String> {
    raw.trim()
        .parse::<u32>()
        .map(|v| v.clamp(0, 240))
        .map_err(|_| format!("--fps-cap requires a non-negative integer (got `{raw}`)"))
}

fn parse_timeout_arg(raw: &str) -> Result<u64, String> {
    raw.trim()
        .parse::<u64>()
        .map(|v| v.clamp(1, 1_200))
        .map_err(|_| "--timeout-secs requires a positive integer".to_owned())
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

/// Applies `--preset vega8-playable` defaults without overriding explicit
/// CLI flags or already-set environment variables.
fn apply_preset(preset: &str, res_override: Option<&str>, fps_override: Option<u32>) -> Result<Vec<(&'static str, String)>, String> {
    let normalized = preset.trim().to_ascii_lowercase();
    if normalized != "vega8-playable" {
        return Err(format!(
            "unknown --preset `{preset}` (supported: vega8-playable)"
        ));
    }
    let res = res_override.unwrap_or("720p").to_owned();
    let fps = fps_override.unwrap_or(30);
    let defaults: Vec<(&'static str, String)> = vec![
        ("ATOLE_INTERNAL_RES", res),
        ("ATOLE_SKIP_SHADOW_MESH", "far".to_owned()),
        ("ATOLE_GUARDED_SHADERS", "1".to_owned()),
        ("ATOLE_AMD_GLASS_PREPASS", "0".to_owned()),
        ("LARP_AMD_GLASS_PREPASS", "0".to_owned()),
        ("ATOLE_NO_DXR", "1".to_owned()),
        ("ATOLE_FSR", "0".to_owned()),
        ("ATOLE_FRAME_GENERATION", "0".to_owned()),
        ("ATOLE_FPS_CAP", fps.to_string()),
        // mesh-hybrid-rs v0.10.16 production defaults (Vega 8 / Tier-0).
        ("ATOLE_MH_SCRATCH_MB", "96".to_owned()),
        ("MESH_HYBRID_SCRATCH_MB", "96".to_owned()),
        ("MESH_HYBRID_TOPO_CACHE", "auto".to_owned()),
        ("MESH_HYBRID_BARRIER_FUSION", "on".to_owned()),
        ("MESH_HYBRID_MAX_INFLIGHT", "12".to_owned()),
        ("MESH_HYBRID_CAPTURE", "0".to_owned()),
        // Scored/timed runs are strictly capture-off unless explicitly set.
        ("ATOLE_CAPTURE", "0".to_owned()),
    ];
    let mut applied = Vec::new();
    for (key, value) in defaults {
        let should_set = match key {
            "ATOLE_INTERNAL_RES" => res_override.is_some() || std::env::var_os(key).is_none(),
            "ATOLE_FPS_CAP" => fps_override.is_some() || std::env::var_os(key).is_none(),
            _ => std::env::var_os(key).is_none(),
        };
        if should_set {
            std::env::set_var(key, &value);
            applied.push((key, value));
        }
    }
    let effective_fps = fps_override.unwrap_or_else(|| {
        std::env::var("ATOLE_FPS_CAP")
            .ok()
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(30)
    });
    atole_core::frame_clock::set_fps_cap(effective_fps);
    Ok(applied)
}

fn parse_args_from(iter: impl IntoIterator<Item = OsString>) -> Result<CliArgs, String> {
    let mut args = iter.into_iter();
    let mut game_dir = None;
    let mut cache_dir = None;
    let mut preset = None;
    let mut fps_cap = None;
    let mut res = None;
    let mut require_game_dir = false;
    let mut boot_probe = false;
    let mut boot_child = false;
    let mut validate_dxil = false;
    let mut warm_cache = false;
    let mut timeout_secs = 20u64;
    let mut dump_frame_on_present = None;
    let mut capture_log = None;
    let mut shader_dirs = Vec::new();
    while let Some(arg) = args.next() {
        let text = arg.to_string_lossy();
        if text == "warm-cache" || text == "--warm-cache" {
            warm_cache = true;
        } else if text == "--smoke" {
            require_game_dir = true;
        } else if text == "--boot-probe" {
            boot_probe = true;
        } else if text == "--boot-probe-child" {
            boot_child = true;
        } else if text == "--validate-dxil" {
            validate_dxil = true;
        } else if text == "--preset" {
            let value = args
                .next()
                .ok_or_else(|| "--preset requires a name (e.g. vega8-playable)".to_owned())?;
            preset = Some(value.to_string_lossy().into_owned());
        } else if let Some(value) = text.strip_prefix("--preset=") {
            preset = Some(value.to_owned());
        } else if text == "--fps-cap" {
            let value = args
                .next()
                .ok_or_else(|| "--fps-cap requires an integer".to_owned())?;
            fps_cap = Some(parse_fps_cap_arg(&value.to_string_lossy())?);
        } else if let Some(value) = text.strip_prefix("--fps-cap=") {
            fps_cap = Some(parse_fps_cap_arg(value)?);
        } else if text == "--res" {
            let value = args
                .next()
                .ok_or_else(|| "--res requires 540p, 720p, 1080p, or native".to_owned())?;
            res = Some(parse_res_arg(&value.to_string_lossy())?);
        } else if let Some(value) = text.strip_prefix("--res=") {
            res = Some(parse_res_arg(value)?);
        } else if text == "--cache-dir" {
            let value = args
                .next()
                .ok_or_else(|| "--cache-dir requires a path".to_owned())?;
            cache_dir = Some(PathBuf::from(value));
        } else if let Some(value) = text.strip_prefix("--cache-dir=") {
            if value.is_empty() {
                return Err("--cache-dir= requires a path".to_owned());
            }
            cache_dir = Some(PathBuf::from(value));
        } else if text == "--capture-log" {
            let value = args
                .next()
                .ok_or_else(|| "--capture-log requires a path".to_owned())?;
            if value.is_empty() {
                return Err("--capture-log requires a path".to_owned());
            }
            capture_log = Some(PathBuf::from(value));
        } else if let Some(value) = text.strip_prefix("--capture-log=") {
            if value.is_empty() {
                return Err("--capture-log= requires a path".to_owned());
            }
            capture_log = Some(PathBuf::from(value));
        } else if text == "--shader-dir" {
            let value = args
                .next()
                .ok_or_else(|| "--shader-dir requires a path".to_owned())?;
            if value.is_empty() {
                return Err("--shader-dir requires a path".to_owned());
            }
            shader_dirs.push(PathBuf::from(value));
        } else if let Some(value) = text.strip_prefix("--shader-dir=") {
            if value.is_empty() {
                return Err("--shader-dir= requires a path".to_owned());
            }
            shader_dirs.push(PathBuf::from(value));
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
            timeout_secs = parse_timeout_arg(&value.to_string_lossy())?;
        } else if let Some(value) = text.strip_prefix("--timeout-secs=") {
            timeout_secs = parse_timeout_arg(value)?;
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
                "Usage: atole-cli [--smoke] [--preset vega8-playable] [--res <540p|720p|1080p|native>] [--fps-cap <N>] [--game-dir <PATH>] [--dump-frame-on-present <N>]"
            );
            println!("       atole-cli --boot-probe [--timeout-secs <SECS>] [--preset vega8-playable] [--game-dir <PATH>] [--dump-frame-on-present <N>]");
            println!("       atole-cli warm-cache [--cache-dir <PATH>] [--preset vega8-playable] [--capture-log <DIR>] [--shader-dir <DIR>]");
            println!("       atole-cli --validate-dxil");
            println!("  ATOLE_GAME_DIR may be used instead of --game-dir.");
            println!("  --preset vega8-playable  configures Vega 8 Tier-0/No-DXR playable defaults.");
            println!("  --fps-cap <N>            flat frame pacing cap (0 = uncapped, 30 default in preset).");
            println!("  --res <MODE>             internal resolution hint (540p, 720p, 1080p, native).");
            println!(
                "  warm-cache               validates {} DXIL bundles and atole_shaders.bin.",
                atole_core::mesh::DXIL_CODEGEN_REV
            );
            println!("  --capture-log <DIR>      offline prewarm captured shaders via mh-emu (no d3d12.dll).");
            println!("  --shader-dir <DIR>       extra shader sidecar directory for --capture-log.");
            println!("  --boot-probe             runs a bounded, logged, local smoke boot (logs/ only).");
            println!("  --validate-dxil          compiles synthetic HLSL and validates PSOs with D3D12.");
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
        cache_dir,
        preset,
        fps_cap,
        res,
        require_game_dir,
        boot_probe,
        boot_child,
        validate_dxil,
        warm_cache,
        timeout_secs,
        dump_frame_on_present,
        capture_log,
        shader_dirs,
    })
}

fn parse_args() -> Result<CliArgs, String> {
    parse_args_from(std::env::args_os().skip(1))
}

fn run() -> Result<(), String> {
    let args = parse_args()?;
    if let Some(ref preset_name) = args.preset {
        let applied = apply_preset(preset_name, args.res.as_deref(), args.fps_cap)?;
        println!(
            "preset: {preset_name} ({})",
            applied
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join(" ")
        );
    } else {
        if let Some(ref res) = args.res {
            std::env::set_var("ATOLE_INTERNAL_RES", res);
        }
        if let Some(cap) = args.fps_cap {
            std::env::set_var("ATOLE_FPS_CAP", cap.to_string());
            atole_core::frame_clock::set_fps_cap(cap);
        }
    }
    if let Some(frames) = args.dump_frame_on_present.as_deref() {
        // Propagates to the boot-probe child (inherited environment) and is
        // read by the presenter; gated on ATOLE_CAPTURE=1 there.
        std::env::set_var(DUMP_FRAME_ENV, frames);
    }
    // Keep the Agility data exports linked into the executable for the D3D12 loader.
    let _sdk_exports = (&agility::D3D12SDKVersion, &agility::D3D12SDKPath);

    if args.warm_cache {
        let report = atole_core::warm_cache::warm_cache_with_capture(
            args.cache_dir.as_deref(),
            args.capture_log.as_deref(),
            &args.shader_dirs,
        )?;
        println!("ATOLE warm-cache: {report}");
        return Ok(());
    }

    if args.validate_dxil {
        return atole_core::dxil_validation::run_cli();
    }

    let env_game_dir: Option<OsString> = std::env::var_os("ATOLE_GAME_DIR");
    let game_dir = resolve_game_dir(args.game_dir.as_deref(), env_game_dir.as_deref());

    if args.boot_child {
        // Headless probe runs: never block on a Windows Error Reporting dialog
        // when the title faults (the VEH already logged the exception).
        #[cfg(windows)]
        unsafe {
            extern "system" {
                fn SetErrorMode(mode: u32) -> u32;
            }
            const SEM_FAILCRITICALERRORS: u32 = 0x0001;
            const SEM_NOGPFAULTERRORBOX: u32 = 0x0002;
            SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX);
        }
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
        "  mesh_topo_cache:             {}",
        cfg.mesh_tuning.topo_cache.label()
    );
    println!("  mesh_barrier_fusion:         {}", cfg.mesh_tuning.barrier_fusion);
    println!("  mesh_max_inflight:           {}", cfg.mesh_tuning.max_inflight);
    println!("  mesh_scratch_mb:             {}", cfg.mesh_tuning.scratch_mb);
    println!("  mesh_capture:                {}", cfg.mesh_tuning.capture);
    println!("  mesh_codegen_rev:            {}", atole_core::mesh::DXIL_CODEGEN_REV);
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

    #[test]
    fn cli_parses_preset_res_fps_cap_timeout_and_warm_cache() {
        let parsed = parse_args_from(
            [
                "warm-cache",
                "--preset",
                "vega8-playable",
                "--res",
                "540p",
                "--fps-cap",
                "30",
                "--timeout-secs",
                "1200",
                "--cache-dir",
                "tmp-cache",
            ]
            .into_iter()
            .map(OsString::from),
        )
        .unwrap();
        assert!(parsed.warm_cache);
        assert_eq!(parsed.preset.as_deref(), Some("vega8-playable"));
        assert_eq!(parsed.res.as_deref(), Some("540p"));
        assert_eq!(parsed.fps_cap, Some(30));
        assert_eq!(parsed.timeout_secs, 1_200);
        assert_eq!(parsed.cache_dir, Some(PathBuf::from("tmp-cache")));
        assert!(parsed.capture_log.is_none());
        assert!(parsed.shader_dirs.is_empty());

        let captured = parse_args_from(
            [
                "warm-cache",
                "--capture-log",
                "logs",
                "--shader-dir=extra-shaders",
            ]
            .into_iter()
            .map(OsString::from),
        )
        .unwrap();
        assert_eq!(captured.capture_log, Some(PathBuf::from("logs")));
        assert_eq!(captured.shader_dirs, vec![PathBuf::from("extra-shaders")]);

        assert!(parse_res_arg("720p").is_ok());
        assert!(parse_res_arg("4k").is_err());
        assert_eq!(parse_fps_cap_arg("0").unwrap(), 0);
        assert_eq!(parse_fps_cap_arg("999").unwrap(), 240);
        assert!(parse_fps_cap_arg("abc").is_err());
        assert!(apply_preset("unknown-preset", None, None).is_err());
    }
}
