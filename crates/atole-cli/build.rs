//! Links the Agility SDK `1.620.2` data exports into `atole-cli.exe` and stages
//! `runtime/D3D12/` beside the built executable so Windows loads the pinned
//! `D3D12Core.dll` through `D3D12SDKPath=.\D3D12\`.

use std::env;
use std::path::{Path, PathBuf};

fn main() {
    println!("cargo:rerun-if-changed=../../runtime/D3D12");
    println!("cargo:rerun-if-changed=../../runtime/D3D12/D3D12Core.dll");
    println!("cargo:rerun-if-changed=../../runtime/D3D12/d3d12SDKLayers.dll");

    if env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        println!("cargo:rustc-link-arg-bins=/EXPORT:D3D12SDKVersion,DATA");
        println!("cargo:rustc-link-arg-bins=/EXPORT:D3D12SDKPath,DATA");
    }

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let runtime_dir = manifest_dir.join("..").join("..").join("runtime").join("D3D12");
    if !runtime_dir.is_dir() {
        println!(
            "cargo:warning=Agility runtime directory not found beside workspace; run scripts/get-runtimes.ps1"
        );
        return;
    }
    let Some(profile_dir) = env::var("OUT_DIR")
        .ok()
        .map(PathBuf::from)
        .and_then(|out| out.ancestors().nth(4).map(Path::to_path_buf))
    else {
        return;
    };
    let dest_dir = profile_dir.join("D3D12");
    if let Err(error) = std::fs::create_dir_all(&dest_dir) {
        println!("cargo:warning=failed to create {}: {error}", dest_dir.display());
        return;
    }
    for name in ["D3D12Core.dll", "d3d12SDKLayers.dll"] {
        let src = runtime_dir.join(name);
        if !src.is_file() {
            println!("cargo:warning=missing Agility runtime file {name}");
            continue;
        }
        let dest = dest_dir.join(name);
        let already_same = std::fs::metadata(&src)
            .and_then(|s| std::fs::metadata(&dest).map(|d| (s.len(), d.len(), s.modified().ok(), d.modified().ok())))
            .is_ok_and(|(src_len, dst_len, src_mod, dst_mod)| {
                src_len == dst_len
                    && match (src_mod, dst_mod) {
                        (Some(a), Some(b)) => a == b,
                        _ => false,
                    }
            });
        if already_same {
            continue;
        }
        if let Err(error) = std::fs::copy(&src, &dest) {
            println!("cargo:warning=failed to stage {name} beside executable: {error}");
        }
    }
}
