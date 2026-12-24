//! Build metadata for the GFX10 -> DXIL translator.
//!
//! The runtime embeds `LARP_SHADER_SOURCES_DIGEST`, a deterministic BLAKE3
//! digest over every `.rs` file in `src/` (sorted by normalized relative path).
//! The translation manifest tables are intentionally absent in this crate; the
//! runtime falls back to source-based cache keys when the embedded files are
//! empty.

use std::{
    env, fs,
    path::{Path, PathBuf},
};

fn collect_rs(root: &Path, dir: &Path, out: &mut Vec<(String, PathBuf)>) {
    let mut entries: Vec<_> = fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("cannot read {}: {e}", dir.display()))
        .map(|entry| entry.unwrap().path())
        .collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            collect_rs(root, &path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            let rel = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            out.push((rel, path));
        }
    }
}

fn main() {
    let root = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());

    // This crate has no `host` feature yet; declare it as a known cfg so the
    // gated `emit::host` module does not trigger `unexpected_cfgs`.
    println!("cargo:rustc-check-cfg=cfg(feature, values(\"host\"))");

    println!("cargo:rerun-if-changed=src");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=Cargo.toml");

    let mut sources = Vec::new();
    collect_rs(&root, &root.join("src"), &mut sources);
    sources.sort_by(|a, b| a.0.cmp(&b.0));

    let mut hasher = blake3::Hasher::new();
    hasher.update(b"atole shader translator sources\0");
    for (name, path) in &sources {
        let raw = fs::read(path).unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()));
        // Normalize line endings so the digest does not depend on checkout EOLs.
        let content: Vec<u8> = raw
            .iter()
            .enumerate()
            .filter_map(|(i, &b)| (!(b == b'\r' && raw.get(i + 1) == Some(&b'\n'))).then_some(b))
            .collect();
        hasher.update(&(name.len() as u64).to_le_bytes());
        hasher.update(name.as_bytes());
        hasher.update(&(content.len() as u64).to_le_bytes());
        hasher.update(&content);
    }
    println!(
        "cargo:rustc-env=LARP_SHADER_SOURCES_DIGEST={}",
        hasher.finalize().to_hex()
    );
    // This crate is not the upstream release build; never enable release-only paths.
    println!("cargo:rustc-env=LARP_SHADER_RELEASE=0");

    // Empty embedded tables: `emit::key::manifest()` parses them as absent and
    // the translator uses source-based keys instead.
    fs::write(out.join("translation-manifest.txt"), "").unwrap();
    fs::write(out.join("translation-digests.bin"), "").unwrap();
    fs::write(out.join("translation-ids.bin"), "").unwrap();
}
