//! Controlled boot probe for Hito 2 / Hito 3 boundary diagnostics.
//!
//! Parent mode validates the Agility SDK `1.620.2` runtime, system commit /
//! pagefile headroom and the host GPU, then spawns a child process running the
//! selected title executable in-process with a hard timeout. The child writes
//! its structured diagnostics only to `logs/boot-probe-*.log` (gitignored).
//! The parent prints a sanitized summary with no local paths.

use std::fmt::Write as _;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::agility::{self, AGILITY_SDK_RELEASE, AGILITY_SDK_VERSION};
use crate::gpu;
use crate::hle::{self, HostPolicy, HleResolver};
use crate::loader::{self, UnimplementedPolicy, WithTitleDlls};
use crate::logging;
use crate::memory;

/// Environment variable passing the log path to the child process.
pub const BOOT_LOG_ENV: &str = "ATOLE_BOOT_PROBE_LOG";
/// Internal child-mode flag.
pub const BOOT_CHILD_FLAG: &str = "--boot-probe-child";

#[derive(Debug, Clone)]
pub struct BootProbeOptions {
    pub game_dir: PathBuf,
    pub timeout_secs: u64,
    pub log_dir: PathBuf,
}

fn unix_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

/// Finds the title executable from `MicrosoftGame.config` (case-insensitive)
/// or, as a fallback, the only `.exe` in the configured directory.
pub fn find_title_executable(game_dir: &Path) -> Result<PathBuf, String> {
    let entries = std::fs::read_dir(game_dir)
        .map_err(|_| "configured title directory is not readable".to_owned())?;
    let mut manifest: Option<PathBuf> = None;
    let mut exes: Vec<PathBuf> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.eq_ignore_ascii_case("MicrosoftGame.config") && path.is_file() {
            manifest = Some(path);
        } else if name.to_ascii_lowercase().ends_with(".exe") && path.is_file() {
            exes.push(path);
        }
    }
    exes.sort();
    if let Some(manifest) = manifest {
        if let Ok(text) = std::fs::read_to_string(&manifest) {
            for name in manifest_executable_names(&text) {
                let direct = game_dir.join(&name);
                if direct.is_file() {
                    return Ok(direct);
                }
                if let Some(found) = exes
                    .iter()
                    .find(|p| {
                        p.file_name()
                            .is_some_and(|f| f.to_string_lossy().eq_ignore_ascii_case(&name))
                    })
                    .cloned()
                {
                    return Ok(found);
                }
            }
        }
    }
    if exes.len() == 1 {
        return Ok(exes.remove(0));
    }
    if exes.is_empty() {
        return Err("no title executable found in the configured directory".to_owned());
    }
    Err("multiple executables found and manifest did not select one".to_owned())
}

/// Extracts `Name="..."` values from `<Executable ...>` elements.
fn manifest_executable_names(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("<Executable") {
        let after = &rest[start..];
        let Some(end) = after.find('>') else { break };
        let tag = &after[..end];
        if let Some(name) = attribute(tag, "Name") {
            if name.to_ascii_lowercase().ends_with(".exe") {
                out.push(name);
            }
        }
        rest = &after[end..];
    }
    out
}

fn attribute(tag: &str, key: &str) -> Option<String> {
    let needle = format!("{key}=\"");
    let start = tag.find(&needle)? + needle.len();
    let rest = &tag[start..];
    let end = rest.find('"')?;
    Some(rest[..end].to_owned())
}

/// Parent entry point. Never prints local paths; writes child logs in
/// `options.log_dir` (intended to be the gitignored `logs/` folder).
pub fn run_boot_probe(options: &BootProbeOptions) -> Result<(), String> {
    let runtime_dir = agility::resolve_runtime_dir();
    let _agility = agility::validate_runtime_dir(&runtime_dir)
        .map_err(|_| "Agility SDK 1.620.2 runtime files missing or invalid; run scripts/get-runtimes.ps1".to_owned())?;
    let _exe = find_title_executable(&options.game_dir)?;

    let pagefile = memory::pagefile_info();
    let gpu_probe = gpu::probe_host();

    std::fs::create_dir_all(&options.log_dir)
        .map_err(|_| "cannot create the local logs directory".to_owned())?;
    let log_file = options
        .log_dir
        .join(format!("boot-probe-{}.log", unix_millis()));
    let stderr_file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_file)
        .map_err(|_| "cannot create the boot probe log file".to_owned())?;

    let timeout_secs = options.timeout_secs.clamp(1, 600);
    let exe = std::env::current_exe().map_err(|_| "cannot resolve current executable".to_owned())?;
    let mut cmd = Command::new(exe);
    cmd.arg(BOOT_CHILD_FLAG)
        .arg("--game-dir")
        .arg(&options.game_dir)
        .env(BOOT_LOG_ENV, &log_file)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(stderr_file));
    let start = Instant::now();
    let mut child = cmd
        .spawn()
        .map_err(|_| "failed to spawn the boot probe child process".to_owned())?;
    let mut timed_out = false;
    let exit_status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if start.elapsed() >= Duration::from_secs(timeout_secs) {
                    let _ = child.kill();
                    timed_out = true;
                    break child.wait().ok();
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(_) => break None,
        }
    };
    let duration_ms = start.elapsed().as_millis();

    let mut log_text = String::new();
    if let Ok(mut file) = std::fs::File::open(&log_file) {
        let _ = file.read_to_string(&mut log_text);
    }
    let summary = summarize_log(&log_text);

    println!("ATOLE boot-probe (Hito 2)");
    println!(
        "  agility_sdk:          {AGILITY_SDK_RELEASE} (D3D12SDKVersion={AGILITY_SDK_VERSION}) runtime_files=ok"
    );
    match pagefile {
        Ok(pf) => println!(
            "  pagefile:             physical_mib={} commit_limit_mib={} commit_used_mib={} headroom_mib={} pagefile_mib={} recommended_mib={} meets_recommended={}",
            pf.physical_total_mb,
            pf.commit_limit_mb,
            pf.commit_used_mb,
            pf.commit_headroom_mb,
            pf.pagefile_total_mb,
            pf.recommended_pagefile_mb,
            pf.meets_recommended
        ),
        Err(_) => println!("  pagefile:             unavailable"),
    }
    match &gpu_probe {
        Ok(probe) => {
            println!(
                "  gpu:                  adapter=\"{}\" vendor=0x{:04x} device=0x{:04x} vram_mib={} feature_level=0x{:x} mesh_shader_tier={} ({}) raytracing_tier={} ({}) host_device_created={}",
                sanitize_text(&probe.adapter.name),
                probe.adapter.vendor_id,
                probe.adapter.device_id,
                probe.adapter.dedicated_vram_mb,
                probe.feature_level,
                probe.mesh_shader_tier,
                gpu::mesh_tier_label(probe.mesh_shader_tier),
                probe.raytracing_tier,
                gpu::raytracing_tier_label(probe.raytracing_tier),
                probe.device_created
            );
            println!("  gpu_caps:             {}", crate::gpu_caps_summary(probe));
            let policy = crate::amd_policy_for(probe);
            println!("  amd_policy:           {}", crate::amd_policy_summary(&policy));
        }
        Err(_) => {
            println!("  gpu:                  probe unavailable");
            println!("  gpu_caps:             unavailable");
            println!("  amd_policy:           unavailable");
        }
    }
    match exit_status {
        Some(status) => println!(
            "  child:                exit_code={} timed_out={} duration_ms={}",
            status
                .code()
                .map(|c| format!("{c}"))
                .unwrap_or_else(|| "signal".to_owned()),
            timed_out,
            duration_ms
        ),
        None => println!("  child:                wait_failed timed_out={timed_out} duration_ms={duration_ms}"),
    }
    println!(
        "  last_stage:           {}",
        summary.last_stage.as_deref().unwrap_or("none")
    );
    println!(
        "  boundary:             {}",
        summary.last_boundary.as_deref().unwrap_or("none")
    );
    println!(
        "  first_missing_import: {}",
        summary
            .first_called
            .as_deref()
            .or(summary.first_bound.as_deref())
            .unwrap_or("none")
    );
    if let (Some(bound), Some(called)) = (&summary.first_bound, &summary.first_called) {
        if bound != called {
            println!("  first_bound_missing:  {bound}");
        }
    }
    println!("  import_summary:       {}", summary.import_summary.as_deref().unwrap_or("none"));
    if let Some(shaders) = summary.shaders_summary.as_deref() {
        println!("  shaders:              {shaders}");
    }
    if !summary.pso_failures.is_empty() {
        println!("  pso_failures:         {}", summary.pso_failures.len());
        for failure in &summary.pso_failures {
            println!("    {failure}");
        }
    }
    if let Some(exception) = summary.exception.as_deref() {
        println!("  exception:            {exception}");
    }
    println!(
        "  log_file:             {}",
        log_file
            .file_name()
            .map(|n| format!("logs/{}", n.to_string_lossy()))
            .unwrap_or_else(|| "logs/boot-probe.log".to_owned())
    );
    Ok(())
}

const MAX_PSO_FAILURES: usize = 10;

#[derive(Debug, Default, PartialEq, Eq)]
struct LogSummary {
    last_stage: Option<String>,
    last_boundary: Option<String>,
    first_bound: Option<String>,
    first_called: Option<String>,
    import_summary: Option<String>,
    shaders_summary: Option<String>,
    pso_failures: Vec<String>,
    exception: Option<String>,
}

fn summarize_log(text: &str) -> LogSummary {
    let mut summary = LogSummary::default();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let mut seen_stage = false;
        for (key, value) in line
            .split_whitespace()
            .filter_map(|token| token.split_once('='))
        {
            match key {
                // Only the first `stage=` is the log's stage; `stage=pso_failed`
                // lines carry a second `stage=` for the pipeline stage.
                "stage" if !seen_stage => {
                    seen_stage = true;
                    if value != "boundary" {
                        summary.last_stage = Some(value.to_owned());
                    }
                }
                "name" if line.contains("stage=boundary") => {
                    if summary.last_boundary.as_deref() != Some(value) {
                        summary.last_boundary = Some(value.to_owned());
                    }
                }
                "name" if line.contains("boundary=") => {
                    summary.last_boundary = Some(value.to_owned());
                }
                _ => {}
            }
        }
        let missing = if line.contains("unimplemented_import") {
            Some(&mut summary.first_called)
        } else if line.contains("stage=missing_import") {
            Some(&mut summary.first_bound)
        } else {
            None
        };
        if let Some(slot) = missing {
            if slot.is_none() {
                let dll = token_value(line, "dll");
                let symbol = token_value(line, "symbol");
                if let Some(symbol) = symbol {
                    *slot = Some(match dll {
                        Some(dll) => format!("{dll}!{symbol}"),
                        None => symbol,
                    });
                }
            }
        }
        if line.contains("stage=exception ") || line.ends_with("stage=exception") {
            summary.exception = Some(line.to_owned());
        }
        if line.contains("stage=imports_bound") {
            let hle = token_value(line, "hle").unwrap_or_else(|| "0".to_owned());
            let host = token_value(line, "host").unwrap_or_else(|| "0".to_owned());
            let title = token_value(line, "title").unwrap_or_else(|| "0".to_owned());
            let missing = token_value(line, "missing").unwrap_or_else(|| "0".to_owned());
            summary.import_summary = Some(format!(
                "hle={hle} host={host} title={title} missing={missing}"
            ));
        }
        if line.contains("stage=shaders_summary") {
            let field = |name: &str| token_value(line, name).unwrap_or_else(|| "0".to_owned());
            summary.shaders_summary = Some(format!(
                "translated={} replaced={} guarded={} miss={} cached={} cache_store_failures={}",
                field("translated"),
                field("replaced"),
                field("guarded"),
                field("miss"),
                field("cached"),
                field("cache_store_failures")
            ));
        }
        if line.contains("stage=pso_failed") && summary.pso_failures.len() < MAX_PSO_FAILURES {
            let hash = token_value(line, "hash").unwrap_or_else(|| "unknown".to_owned());
            let stage = line
                .split_whitespace()
                .filter_map(|token| token.split_once('='))
                .filter(|(key, _)| *key == "stage")
                .map(|(_, value)| value)
                .nth(1)
                .unwrap_or("unknown");
            let hr = token_value(line, "hr").unwrap_or_else(|| "0x0".to_owned());
            let cause = token_value(line, "cause").unwrap_or_else(|| "unknown".to_owned());
            summary.pso_failures.push(format!(
                "hash={hash} stage={stage} hr={hr} cause={cause}"
            ));
        }
    }
    summary
}

fn token_value(line: &str, key: &str) -> Option<String> {
    line.split_whitespace().find_map(|token| {
        let (k, v) = token.split_once('=')?;
        (k == key).then(|| v.to_owned())
    })
}

fn sanitize_text(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() || c == '"' { ' ' } else { c })
        .collect::<String>()
        .trim()
        .to_owned()
}

/// Child entry point: runs the title in this process and logs structured
/// stages to `log_file`.
pub fn child_boot(game_dir: &Path, log_file: &Path) -> Result<(), String> {
    logging::init_file(log_file).map_err(|_| "cannot open boot probe log file".to_owned())?;
    logging::set_stderr_mirror(false);
    // `ATOLE_BOOT_STOP_BOUNDARY` is only an explicit opt-in override inherited
    // from the caller; the Hito 3 host device now advances past
    // `D3D12XboxCreateDevice` and keeps running until timeout/exit.
    logging::info(format_args!("stage=probe_child_start"));

    let runtime_dir = agility::resolve_runtime_dir();
    let _agility = agility::validate_runtime_dir(&runtime_dir).map_err(|e| {
        logging::error(format_args!("stage=error error=agility_invalid"));
        format!("Agility runtime invalid: {e}")
    })?;
    logging::info(format_args!("stage=agility_runtime_ok"));

    // Initialize atole-mh cache/log paths in the boot-probe child as well, so
    // mesh PSO/dispatch diagnostics and persistent caches work in-process.
    let _mesh_bridge = crate::mesh::MeshBridge::init(&runtime_dir, Some(game_dir), false)
        .map_err(|e| {
            logging::error(format_args!("stage=error error=mesh_bridge_init detail=\"{e}\""));
            format!("mesh bridge init failed: {e}")
        })?;

    let exe = find_title_executable(game_dir).inspect_err(|_| {
        logging::error(format_args!("stage=error error=title_exe_not_found"));
    })?;
    let original = std::fs::read(&exe).map_err(|_| {
        logging::error(format_args!("stage=error error=title_read_failed"));
        "cannot read title executable".to_owned()
    })?;
    logging::info(format_args!("stage=title_read bytes={}", original.len()));

    let prepared = loader::prepare(&original).map_err(|e| {
        logging::error(format_args!("stage=error error=prepare_failed detail=\"{e}\""));
        format!("prepare failed: {e}")
    })?;
    logging::info(format_args!(
        "stage=pe_prepared imports={} fingerprint={}",
        prepared.info.import_count(),
        prepared.hash_hex()
    ));

    let cache_dir = match crate::config::Config::load().and_then(|cfg| cfg.cache_subdir("images")) {
        Ok(dir) => dir,
        Err(_) => std::env::temp_dir().join(format!("atole-boot-images-{}", std::process::id())),
    };
    let image = loader::load(&prepared, &cache_dir).inspect_err(|e| {
        logging::error(format_args!("stage=error error=pe_load_failed detail=\"{e}\""));
    })
    .map_err(|e| format!("PE load failed: {e}"))?;
    logging::info(format_args!(
        "stage=pe_loaded base={:#x} preferred={:#x}",
        image.base(),
        image.info().image_base
    ));

    hle::runtime::set_main_image(image.base());
    hle::runtime::set_image_path(image.base(), &exe);
    hle::events::install_exception_logger(image.base());

    let resolver = HleResolver::new(HostPolicy::default_policy());
    let title_dir = exe.parent().unwrap_or_else(|| Path::new("."));
    let temp_dir = cache_dir
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| cache_dir.clone())
        .join("temp");
    let _ = std::fs::create_dir_all(&temp_dir);
    hle::files::mount_at('G', title_dir);
    hle::files::mount_at('T', &temp_dir);
    let wanted = |dll: &str| !resolver.host.allows(dll) && !hle::serves(dll);
    let dlls = loader::load_title_dlls(image.info(), title_dir, &cache_dir, &wanted).map_err(|e| {
        logging::error(format_args!("stage=error error=title_dlls_failed detail=\"{e}\""));
        format!("title DLL load failed: {e}")
    })?;
    logging::info(format_args!("stage=title_dlls_loaded count={}", dlls.len()));
    for (name, dll) in &dlls {
        hle::runtime::set_image_path(dll.base(), &title_dir.join(name));
    }

    let policy = if std::env::var_os("ATOLE_BOOT_TRAP").is_some() {
        UnimplementedPolicy::Trap
    } else {
        UnimplementedPolicy::ReturnZero
    };
    let with_dlls = WithTitleDlls {
        inner: &resolver,
        dlls: &dlls,
    };
    for (name, dll) in &dlls {
        match dll.bind_imports(&with_dlls, policy) {
            Ok(report) => write_missing_log("dll", name, &report),
            Err(e) => logging::warn(format_args!(
                "stage=dll_bind_error dll={name} detail=\"{e}\""
            )),
        }
    }
    let report = image.bind_imports(&with_dlls, policy).map_err(|e| {
        logging::error(format_args!("stage=error error=main_bind_failed detail=\"{e}\""));
        format!("main import binding failed: {e}")
    })?;
    write_missing_log("exe", "main", &report);

    // Install the internal-resolution settings hook before any title code runs.
    let _ = crate::resolution::install(image.base());
    crate::pager_trace::install(image.base());
    crate::title_probe::install(image.base());
    if let Some((width, height)) = crate::resolution::request() {
        logging::info(format_args!(
            "stage=resolution_requested width={width} height={height}"
        ));
    }

    let image = Arc::new(image);
    logging::info(format_args!("stage=main_spawning"));
    // SAFETY: the image is mapped and its and every loaded title DLL's
    // imports are bound; no title code has run yet. `on_start` only logs.
    let handle = unsafe {
        image
            .spawn_main(dlls, || {
                logging::info(format_args!("stage=title_thread_started"));
            })
            .map_err(|e| {
                logging::error(format_args!("stage=error error=spawn_main_failed detail=\"{e}\""));
                format!("spawn main failed: {e}")
            })?
    };
    match handle.join() {
        Ok(Ok(code)) => {
            logging::info(format_args!("stage=title_entry_returned code={code:#x}"));
            Ok(())
        }
        Ok(Err(e)) => {
            logging::error(format_args!("stage=error error=title_main_error detail=\"{e}\""));
            Err(format!("title main error: {e}"))
        }
        Err(_) => {
            logging::error(format_args!("stage=error error=title_main_panicked"));
            Err("title main panicked".to_owned())
        }
    }
}

fn write_missing_log(kind: &str, name: &str, report: &loader::BindReport) {
    logging::info(format_args!(
        "stage=imports_bound target={kind} name={name} hle={} host={} title={} missing={}",
        report.hle,
        report.host,
        report.title,
        report.missing.len()
    ));
    for missing in &report.missing {
        let mut line = String::new();
        let _ = write!(line, "stage=missing_import dll={} symbol={}", missing.dll, missing.symbol);
        logging::info(format_args!("{line}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_executable_names_reads_double_quoted_attributes() {
        let text = r#"<Game><ExecutableList><Executable Name="title.exe" Id="A" /><Executable Name='other.exe'/></ExecutableList></Game>"#;
        assert_eq!(manifest_executable_names(text), vec!["title.exe".to_owned()]);
    }

    #[test]
    fn summarize_log_tracks_stage_boundary_and_first_missing() {
        let log = "\
ts_ms=1 level=INFO target=atole-core stage=probe_child_start
ts_ms=2 level=INFO target=atole-core stage=boundary name=D3D12ConfigureVirtualMemoryX
ts_ms=3 level=WARN target=atole-core unimplemented_import dll=xmem.dll symbol=XMemFoo
ts_ms=4 level=INFO target=atole-core stage=imports_bound target=exe name=main hle=10 host=20 title=2 missing=1
ts_ms=5 level=WARN target=atole-core unimplemented_import dll=other.dll symbol=Bar
";
        let summary = summarize_log(log);
        assert_eq!(
            summary.last_stage.as_deref(),
            Some("imports_bound"),
            "{summary:?}"
        );
        assert_eq!(
            summary.last_boundary.as_deref(),
            Some("D3D12ConfigureVirtualMemoryX")
        );
        assert_eq!(summary.first_called.as_deref(), Some("xmem.dll!XMemFoo"));
        assert_eq!(
            summary.import_summary.as_deref(),
            Some("hle=10 host=20 title=2 missing=1")
        );
    }

    #[test]
    fn summarize_log_captures_exception_line() {
        let log = "stage=exception code=0xc0000005 address=0x7ffc00001234 rva=0x1234 fault=0x0 access=read info0=0x0 info1=0x0 rsp=0x0\n";
        let summary = summarize_log(log);
        let exception = summary.exception.unwrap();
        assert!(exception.contains("code=0xc0000005"), "{exception}");
        assert!(exception.contains("rva=0x1234"), "{exception}");
    }

    #[test]
    fn summarize_log_extracts_shader_summary_and_pso_failures() {
        let log = "\
ts_ms=1 level=INFO target=atole-core stage=shaders_summary translated=5 replaced=3 guarded=2 miss=1 cached=4 cache_store_failures=0
ts_ms=2 level=WARN target=atole-core stage=pso_failed hash=deadbeef stage=ps hr=0x80004005 cause=compile_failed
";
        let summary = summarize_log(log);
        assert_eq!(
            summary.shaders_summary.as_deref(),
            Some("translated=5 replaced=3 guarded=2 miss=1 cached=4 cache_store_failures=0")
        );
        assert_eq!(
            summary.pso_failures,
            vec!["hash=deadbeef stage=ps hr=0x80004005 cause=compile_failed".to_owned()]
        );
        assert_eq!(summary.last_stage.as_deref(), Some("pso_failed"));
    }

    #[test]
    fn summarize_log_caps_pso_failures_at_ten() {
        let log = (0..12)
            .map(|i| {
                format!(
                    "stage=pso_failed hash={i:x} stage=vs hr=0x80004005 cause=compile_failed"
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        let summary = summarize_log(&log);
        assert_eq!(summary.pso_failures.len(), MAX_PSO_FAILURES);
        assert!(summary.pso_failures[0].starts_with("hash=0 "));
        assert!(summary.pso_failures[9].starts_with("hash=9 "));
        assert!(summary.shaders_summary.is_none());
    }

    #[test]
    fn find_title_executable_falls_back_to_single_exe() {
        let dir = std::env::temp_dir().join(format!("atole-boot-find-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("game_placeholder.exe"), b"MZ").unwrap();
        let found = find_title_executable(&dir).unwrap();
        assert_eq!(found.file_name().unwrap(), "game_placeholder.exe");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn find_title_executable_prefers_manifest() {
        let dir = std::env::temp_dir().join(format!("atole-boot-manifest-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("first.exe"), b"MZ").unwrap();
        std::fs::write(dir.join("second.exe"), b"MZ").unwrap();
        std::fs::write(
            dir.join("MicrosoftGame.config"),
            r#"<Game><Executable Name="second.exe" /></Game>"#,
        )
        .unwrap();
        let found = find_title_executable(&dir).unwrap();
        assert_eq!(found.file_name().unwrap(), "second.exe");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
