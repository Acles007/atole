//! Offline/pre-launch cache validation and prewarming (`atole-cli warm-cache`).
//!
//! Uses `atole-mh`'s shared DXIL codegen revision (`v11_cg12`, ABI 11) and
//! `atole-core`'s `atole_shaders.bin` cache so warm restarts reuse compiled
//! bundles and translated shaders without runtime stutter.

use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Instant;

use atole_mh::mh_abi::{
    dxil_cache_dir, dxil_cache_dir_name, meta_index, pipeline_lib, pso_cache,
};

use crate::config::Config;
use crate::policy;
use crate::shader_cache::{ShaderCache, CACHE_FILE_NAME};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WarmCacheReport {
    pub cache_root: PathBuf,
    pub dxil_cache_dir: PathBuf,
    pub codegen_rev: &'static str,
    pub bundles_found: usize,
    pub meta_index_present: bool,
    pub meta_entries: u32,
    pub pso_cache_present: bool,
    pub pso_cache_entries: u32,
    pub pipeline_lib_present: bool,
    pub pipeline_lib_entries: u32,
    pub shader_cache_entries: usize,
    pub shader_cache_corrupt: bool,
    pub elapsed_ms: u128,
}

impl fmt::Display for WarmCacheReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "codegen_rev={} bundles_found={} meta_index={}({}) pso_cache={}({}) pipeline_lib={}({}) shader_cache_entries={} shader_cache_corrupt={} elapsed_ms={}",
            self.codegen_rev,
            self.bundles_found,
            self.meta_index_present,
            self.meta_entries,
            self.pso_cache_present,
            self.pso_cache_entries,
            self.pipeline_lib_present,
            self.pipeline_lib_entries,
            self.shader_cache_entries,
            self.shader_cache_corrupt,
            self.elapsed_ms
        )
    }
}

/// Validates and prepares the cache directory layout for warm restarts.
///
/// Cold (empty) caches succeed cleanly after creating `<cache_root>/<DXIL_CODEGEN_REV>`.
pub fn warm_cache(cache_root_override: Option<&Path>) -> Result<WarmCacheReport, String> {
    let started = Instant::now();
    let cache_root = match cache_root_override {
        Some(path) => path.to_path_buf(),
        None => Config::load()
            .map_err(|e| format!("failed to resolve cache directory: {e}"))?
            .cache_dir,
    };
    policy::ensure_outside_repo(&cache_root)
        .map_err(|e| format!("cache directory rejected by policy: {e}"))?;

    let mh_root = cache_root.join("mh_cache");
    let dxil_dir = dxil_cache_dir(&mh_root);
    std::fs::create_dir_all(&dxil_dir)
        .map_err(|e| format!("failed to create {}: {e}", dxil_dir.display()))?;

    // Discover DXIL bundles containing `meta.bin` under `<cache_root>/mh_cache/<DXIL_CODEGEN_REV>/`.
    let mut bundles_found = 0usize;
    if let Ok(entries) = std::fs::read_dir(&dxil_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() && path.join("meta.bin").is_file() {
                bundles_found += 1;
            }
        }
    }

    // Inspect binary cache headers (`MHMI v1`, `pso_cache v2`, `MHPL v1`).
    let meta_path = mh_root.join("meta_index.bin");
    let (meta_index_present, meta_entries) = read_meta_index_header(&meta_path);

    let pso_path = mh_root.join("pso_cache.bin");
    let (pso_cache_present, pso_cache_entries) = read_pso_cache_header(&pso_path);

    let lib_path = mh_root.join("pipeline_lib.bin");
    let (pipeline_lib_present, pipeline_lib_entries) = read_pipeline_lib_header(&lib_path);

    // Validate `atole_shaders.bin` trailer/version integrity.
    let shader_cache_path = cache_root.join(CACHE_FILE_NAME);
    let (shader_cache_entries, shader_cache_corrupt) = match ShaderCache::open(&shader_cache_path) {
        Ok(cache) => (cache.len(), cache.file_corrupt()),
        Err(err) => {
            crate::logging::warn(format_args!(
                "stage=warm_cache_shader_cache_error err={err}"
            ));
            (0, true)
        }
    };

    Ok(WarmCacheReport {
        cache_root,
        dxil_cache_dir: dxil_dir,
        codegen_rev: dxil_cache_dir_name(),
        bundles_found,
        meta_index_present,
        meta_entries,
        pso_cache_present,
        pso_cache_entries,
        pipeline_lib_present,
        pipeline_lib_entries,
        shader_cache_entries,
        shader_cache_corrupt,
        elapsed_ms: started.elapsed().as_millis(),
    })
}

fn read_meta_index_header(path: &Path) -> (bool, u32) {
    let Ok(bytes) = std::fs::read(path) else {
        return (false, 0);
    };
    if bytes.len() < meta_index::HEADER_SIZE as usize {
        return (true, 0);
    }
    let header_bytes: [u8; 64] = bytes[..64].try_into().unwrap();
    let hdr = meta_index::MetaIndexHeader::from_le_bytes(&header_bytes);
    if hdr.magic == meta_index::MAGIC && hdr.version == meta_index::VERSION {
        (true, hdr.entry_count)
    } else {
        (true, 0)
    }
}

fn read_pso_cache_header(path: &Path) -> (bool, u32) {
    let Ok(bytes) = std::fs::read(path) else {
        return (false, 0);
    };
    if bytes.len() < pso_cache::HEADER_SIZE as usize {
        return (true, 0);
    }
    let magic = u32::from_le_bytes(bytes[0..4].try_into().unwrap());
    let version = u16::from_le_bytes(bytes[4..6].try_into().unwrap());
    let entry_count = u32::from_le_bytes(bytes[12..16].try_into().unwrap());
    if magic == pso_cache::MAGIC && version == pso_cache::VERSION {
        (true, entry_count)
    } else {
        (true, 0)
    }
}

fn read_pipeline_lib_header(path: &Path) -> (bool, u32) {
    let Ok(bytes) = std::fs::read(path) else {
        return (false, 0);
    };
    if bytes.len() < pipeline_lib::HEADER_SIZE as usize {
        return (true, 0);
    }
    let header_bytes: [u8; 64] = bytes[..64].try_into().unwrap();
    let hdr = pipeline_lib::PipelineLibHeader::from_le_bytes(&header_bytes);
    if hdr.magic == pipeline_lib::MAGIC && hdr.version == pipeline_lib::VERSION {
        (true, hdr.entry_count)
    } else {
        (true, 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn warm_cache_initializes_cold_dir_and_counts_bundles() {
        let root = std::env::temp_dir().join(format!(
            "atole-warm-cache-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let report = warm_cache(Some(&root)).unwrap();
        assert_eq!(report.codegen_rev, "v11_cg12");
        assert!(report.dxil_cache_dir.is_dir());
        assert_eq!(report.bundles_found, 0);
        assert!(!report.shader_cache_corrupt);

        let bundle = report.dxil_cache_dir.join("0123456789abcdef");
        std::fs::create_dir_all(&bundle).unwrap();
        std::fs::write(bundle.join("meta.bin"), [0u8; 208]).unwrap();
        let report2 = warm_cache(Some(&root)).unwrap();
        assert_eq!(report2.bundles_found, 1);

        let _ = std::fs::remove_dir_all(&root);
    }
}
