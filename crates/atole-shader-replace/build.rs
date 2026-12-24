//! Compiles the HLSL shader replacements in `shaders/replace` with DXC into
//! `$OUT_DIR/shader-replace`, copies their sidecars and points the crate at the
//! result through `ATOLE_BUILTIN_SHADER_REPLACE`.
//!
//! Only `std` is used; the build never writes inside the source tree.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::SystemTime;

const SOURCE_REL: &str = "../../shaders/replace";

/// Sidecars copied beside the compiled DXIL containers.
const SIDECARS: &[&str] = &["views", "interface", "cbvs", "srvs", "tsrvs", "tuavs"];

struct Job {
    src: PathBuf,
    out: PathBuf,
    profile: &'static str,
    miss: bool,
}

fn find_dxc() -> Option<PathBuf> {
    for var in ["DXC_EXE", "DXC"] {
        if let Some(path) = env::var_os(var) {
            let path = PathBuf::from(path);
            if path.is_file() {
                return Some(path);
            }
        }
    }
    if let Some(paths) = env::var_os("PATH") {
        for dir in env::split_paths(&paths) {
            let candidate = dir.join("dxc.exe");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    let kits = Path::new(r"C:\Program Files (x86)\Windows Kits\10\bin");
    let mut candidates: Vec<(SystemTime, PathBuf)> = fs::read_dir(kits)
        .ok()?
        .filter_map(Result::ok)
        .map(|entry| entry.path().join("x64").join("dxc.exe"))
        .filter(|path| path.is_file())
        .map(|path| {
            let modified = fs::metadata(&path)
                .and_then(|m| m.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            (modified, path)
        })
        .collect();
    candidates.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    candidates.pop().map(|(_, path)| path)
}

fn newest_hlsli(dir: &Path) -> Option<SystemTime> {
    let mut newest: Option<SystemTime> = None;
    let entries = fs::read_dir(dir).ok()?;
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        if path.extension().is_some_and(|e| e == "hlsli") {
            if let Ok(modified) = fs::metadata(&path).and_then(|m| m.modified()) {
                newest = Some(newest.map_or(modified, |cur| cur.max(modified)));
            }
        }
    }
    newest
}

fn profile_for(name: &str) -> Option<&'static str> {
    if name.contains(".compute.") {
        Some("cs_6_6")
    } else if name.contains(".pixel.") {
        Some("ps_6_6")
    } else if name.contains(".vertex.") {
        Some("vs_6_6")
    } else if name.contains(".mesh.") {
        Some("ms_6_6")
    } else {
        None
    }
}

fn needs_compile(out: &Path, newest_dep: SystemTime) -> bool {
    match fs::metadata(out).and_then(|m| m.modified()) {
        Ok(modified) => modified < newest_dep,
        Err(_) => true,
    }
}

fn compile(dxc: &Path, job: &Job) -> Result<(), String> {
    let mut cmd = Command::new(dxc);
    cmd.arg("-nologo")
        .arg("-T")
        .arg(job.profile)
        .arg("-E")
        .arg("main")
        .arg("-HV")
        .arg("2021")
        .arg("-O3")
        .arg("-Qstrip_reflect");
    if job.miss {
        cmd.arg("-DLARP_RT_MISS=1");
    }
    cmd.arg("-Fo").arg(&job.out).arg(&job.src);
    let output = cmd
        .output()
        .map_err(|e| format!("could not run dxc for {}: {e}", job.src.display()))?;
    if output.status.success() {
        return Ok(());
    }
    let mut message = format!(
        "dxc failed for {} ({}):",
        job.src.display(),
        output.status
    );
    for stream in [
        String::from_utf8_lossy(&output.stderr),
        String::from_utf8_lossy(&output.stdout),
    ] {
        for line in stream.lines() {
            let line = line.trim();
            if !line.is_empty() {
                message.push(' ');
                message.push_str(line);
            }
        }
    }
    let _ = fs::remove_file(&job.out);
    Err(message)
}

fn main() {
    println!("cargo:rerun-if-changed={SOURCE_REL}");
    println!("cargo:rerun-if-env-changed=DXC_EXE");
    println!("cargo:rerun-if-env-changed=DXC");

    let manifest = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let source = manifest.join(SOURCE_REL);
    let out_dir = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR"));
    let dest = out_dir.join("shader-replace");
    fs::create_dir_all(&dest).expect("create shader-replace output directory");

    let Some(dxc) = find_dxc() else {
        panic!(
            "dxc.exe not found: set DXC_EXE/DXC, put it on PATH, or install the Windows 10 SDK (checked {})",
            r"C:\Program Files (x86)\Windows Kits\10\bin\<ver>\x64\dxc.exe"
        );
    };

    let hlsli_newest = newest_hlsli(&source).unwrap_or(SystemTime::UNIX_EPOCH);

    let mut entries: Vec<PathBuf> = fs::read_dir(&source)
        .unwrap_or_else(|e| panic!("read {}: {e}", source.display()))
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_file())
        .collect();
    entries.sort();

    let mut jobs = Vec::new();
    for path in entries {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_owned();
        println!("cargo:rerun-if-changed={SOURCE_REL}/{name}");
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        if SIDECARS.contains(&ext.as_str()) {
            let target = dest.join(&name);
            fs::copy(&path, &target)
                .unwrap_or_else(|e| panic!("copy {name} to {}: {e}", target.display()));
            continue;
        }
        if ext != "hlsl" {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let Some(profile) = profile_for(&name) else {
            println!("cargo:warning=skipping {name}: unknown shader stage");
            continue;
        };
        let source_modified = fs::metadata(&path)
            .and_then(|m| m.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        let newest_dep = source_modified.max(hlsli_newest);
        let out = dest.join(format!("{stem}.dxil"));
        if needs_compile(&out, newest_dep) {
            jobs.push(Job {
                src: path.clone(),
                out,
                profile,
                miss: false,
            });
        }
        let text = fs::read_to_string(&path).unwrap_or_default();
        if text.contains("LARP_RT_MISS") || text.contains("trace_shadow_rays.hlsli") {
            let miss_out = dest.join(format!("{stem}.miss.dxil"));
            if needs_compile(&miss_out, newest_dep) {
                jobs.push(Job {
                    src: path,
                    out: miss_out,
                    profile,
                    miss: true,
                });
            }
        }
    }

    let workers = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .clamp(1, 8)
        .min(jobs.len().max(1));
    let next = AtomicUsize::new(0);
    let errors = Mutex::new(Vec::<String>::new());
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| loop {
                let index = next.fetch_add(1, Ordering::Relaxed);
                let Some(job) = jobs.get(index) else {
                    break;
                };
                if let Err(message) = compile(&dxc, job) {
                    errors
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(message);
                }
            });
        }
    });
    let mut errors = errors.into_inner().unwrap_or_else(|e| e.into_inner());
    errors.sort();
    for error in &errors {
        println!("cargo:warning={}", error.replace(['\r', '\n'], " "));
    }
    if !errors.is_empty() {
        println!(
            "cargo:warning={} shader(s) failed to compile; the translation remains in use for them",
            errors.len()
        );
    }

    println!(
        "cargo:rustc-env=ATOLE_BUILTIN_SHADER_REPLACE={}",
        dest.display()
    );
}
