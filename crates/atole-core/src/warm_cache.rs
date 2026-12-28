//! Offline/pre-launch cache validation and prewarming (`atole-cli warm-cache`).
//!
//! Uses `atole-mh`'s shared DXIL codegen revision (`DXIL_CODEGEN_REV`, currently
//! `v11_cg14`, ABI 11) and `atole-core`'s `atole_shaders.bin` cache so warm
//! restarts reuse compiled bundles and translated shaders without runtime
//! stutter. Old revision directories (`v11_cg12`/`v11_cg13`) are ignored, never
//! reused.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Instant;

use atole_mh::mh_abi::{
    compute_layout_hash, dxil_cache_dir, dxil_cache_dir_name, meta_index, pipeline_lib, pso_cache,
    sha256_u64, LayoutKey, LAYOUT_POLICY_NEEDS_LOWER16,
};
use atole_mh::mh_dxil::dxbc::shader_needs_native16;
use atole_mh::mh_dxil::meta::{extract_ms_meta_from_dxbc, MsMeta};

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
    /// Offline capture preparation (`warm-cache --capture-log <dir>`).
    pub capture_pso_groups: usize,
    pub captured_prepared: usize,
    pub captured_failed: usize,
    pub captured_skipped: usize,
    pub elapsed_ms: u128,
}

impl fmt::Display for WarmCacheReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "codegen_rev={} bundles_found={} meta_index={}({}) pso_cache={}({}) pipeline_lib={}({}) shader_cache_entries={} shader_cache_corrupt={} capture_pso_groups={} captured_prepared={} captured_failed={} captured_skipped={} elapsed_ms={}",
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
            self.capture_pso_groups,
            self.captured_prepared,
            self.captured_failed,
            self.captured_skipped,
            self.elapsed_ms
        )
    }
}

/// Validates and prepares the cache directory layout for warm restarts.
///
/// Cold (empty) caches succeed cleanly after creating `<cache_root>/<DXIL_CODEGEN_REV>`.
pub fn warm_cache(cache_root_override: Option<&Path>) -> Result<WarmCacheReport, String> {
    warm_cache_with_capture(cache_root_override, None, &[])
}

/// Like [`warm_cache`], and when `capture_log_dir` is supplied also prewarms
/// captured Mesh shader bundles offline through `mh-emu`'s public
/// `convert_or_load_bundle` API (no `d3d12.dll` dependency). Sidecar `.dxil`
/// files are read from `<log_dir>/shaders` plus `extra_shader_dirs`.
pub fn warm_cache_with_capture(
    cache_root_override: Option<&Path>,
    capture_log_dir: Option<&Path>,
    extra_shader_dirs: &[PathBuf],
) -> Result<WarmCacheReport, String> {
    let started = Instant::now();
    let cache_root = match cache_root_override {
        Some(path) => path.to_path_buf(),
        None => Config::load()
            .map_err(|e| format!("failed to resolve cache directory: {e}"))?
            .cache_dir,
    };
    policy::ensure_outside_repo(&cache_root)
        .map_err(|e| format!("cache directory rejected by policy: {e}"))?;

    let mh_root = if cache_root_override.is_none() {
        std::env::var_os("MESH_HYBRID_CACHE_DIR")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| cache_root.join("mh_cache"))
    } else {
        cache_root.join("mh_cache")
    };
    policy::ensure_outside_repo(&mh_root)
        .map_err(|e| format!("mesh cache directory rejected by policy: {e}"))?;
    let dxil_dir = dxil_cache_dir(&mh_root);
    std::fs::create_dir_all(&dxil_dir)
        .map_err(|e| format!("failed to create {}: {e}", dxil_dir.display()))?;

    let (capture_pso_groups, captured_prepared, captured_failed, captured_skipped) =
        match capture_log_dir {
            Some(log_dir) => prepare_captured_shaders(&mh_root, log_dir, extra_shader_dirs),
            None => (0, 0, 0, 0),
        };

    // Discover DXIL bundles containing `meta.bin` under `<mh_root>/<DXIL_CODEGEN_REV>/`.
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
        capture_pso_groups,
        captured_prepared,
        captured_failed,
        captured_skipped,
        elapsed_ms: started.elapsed().as_millis(),
    })
}

#[derive(Default)]
struct CaptureGroup {
    ms_hex: String,
    ps_hex: String,
    as_hex: String,
    root_hex: String,
}

fn extract_json_string(line: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\":\"");
    let start = line.find(&needle)? + needle.len();
    let rest = &line[start..];
    let end = rest.find('"')?;
    Some(rest[..end].to_owned())
}

fn parse_hex_u64(value: &str) -> Option<u64> {
    let trimmed = value.trim().trim_start_matches("0x").trim_start_matches("0X");
    if trimmed.is_empty() || trimmed.len() > 16 || !trimmed.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    u64::from_str_radix(trimmed, 16).ok()
}

fn find_sidecar(dirs: &[PathBuf], hash_hex: &str, ext: &str) -> Option<Vec<u8>> {
    if hash_hex.is_empty() {
        return None;
    }
    let name = format!("{}.{ext}", hash_hex.to_ascii_lowercase());
    dirs.iter()
        .map(|dir| dir.join(&name))
        .find_map(|path| std::fs::read(path).ok())
}

fn prepare_captured_shaders(
    mh_root: &Path,
    log_dir: &Path,
    extra_shader_dirs: &[PathBuf],
) -> (usize, usize, usize, usize) {
    let capture_path = log_dir.join("capture.jsonl");
    let Ok(text) = std::fs::read_to_string(&capture_path) else {
        return (0, 0, 0, 0);
    };
    let mut groups: BTreeMap<(String, String, String, String), CaptureGroup> = BTreeMap::new();
    for line in text.lines() {
        let line = line.trim();
        if !line.starts_with('{') || !line.ends_with('}') {
            continue;
        }
        if extract_json_string(line, "type").as_deref() != Some("pso") {
            continue;
        }
        let Some(ms_hex) = extract_json_string(line, "ms_hash") else {
            continue;
        };
        let ms_hex = ms_hex.to_ascii_lowercase();
        if ms_hex.is_empty() {
            continue;
        }
        let group = CaptureGroup {
            ps_hex: extract_json_string(line, "ps_hash")
                .unwrap_or_default()
                .to_ascii_lowercase(),
            as_hex: extract_json_string(line, "as_hash")
                .unwrap_or_default()
                .to_ascii_lowercase(),
            root_hex: extract_json_string(line, "root_sig_hash")
                .unwrap_or_default()
                .to_ascii_lowercase(),
            ms_hex,
        };
        groups
            .entry((
                group.ms_hex.clone(),
                group.ps_hex.clone(),
                group.as_hex.clone(),
                group.root_hex.clone(),
            ))
            .or_insert(group);
    }
    let group_count = groups.len();
    if group_count == 0 {
        return (0, 0, 0, 0);
    }
    let mut search_dirs = vec![log_dir.join("shaders")];
    for dir in extra_shader_dirs {
        if !search_dirs.contains(dir) {
            search_dirs.push(dir.clone());
        }
    }
    let packed_attr = atole_mh::logic::packed_attr_enabled_from_env(
        std::env::var("MESH_HYBRID_PACKED_ATTR").ok().as_deref(),
    );
    // Initialize mh-emu paths once so `convert_or_load_bundle` writes into
    // `mh_root/<DXIL_CODEGEN_REV>/...` (outside the repository).
    let previous_cache_dir = std::env::var_os("MESH_HYBRID_CACHE_DIR");
    std::env::set_var("MESH_HYBRID_CACHE_DIR", mh_root);
    atole_mh::init(mh_root.to_path_buf(), PathBuf::new(), log_dir.to_path_buf());
    match previous_cache_dir {
        Some(value) => std::env::set_var("MESH_HYBRID_CACHE_DIR", value),
        None => std::env::remove_var("MESH_HYBRID_CACHE_DIR"),
    }
    let registry = atole_mh::cache::global_registry();
    let mut prepared = 0usize;
    let mut failed = 0usize;
    let mut skipped = 0usize;
    for group in groups.into_values() {
        let Some(ms_bytes) = find_sidecar(&search_dirs, &group.ms_hex, "ms.dxil") else {
            skipped += 1;
            continue;
        };
        let ps_bytes = find_sidecar(&search_dirs, &group.ps_hex, "ps.dxil").unwrap_or_default();
        let as_bytes = if group.as_hex.is_empty() {
            Vec::new()
        } else {
            match find_sidecar(&search_dirs, &group.as_hex, "as.dxil") {
                Some(bytes) => bytes,
                None => {
                    skipped += 1;
                    continue;
                }
            }
        };
        let ms_hash64 = sha256_u64(&ms_bytes);
        let ps_hash64 = if ps_bytes.is_empty() {
            0
        } else {
            sha256_u64(&ps_bytes)
        };
        let as_hash64 = if as_bytes.is_empty() {
            0
        } else {
            sha256_u64(&as_bytes)
        };
        let root_sig_hash = parse_hex_u64(&group.root_hex).unwrap_or(0);
        let ms_meta = extract_ms_meta_from_dxbc(&ms_bytes).unwrap_or(MsMeta {
            output_topology: 3,
            ..Default::default()
        });
        let needs16 = if ms_meta.parsed {
            ms_meta.needs_lower16
        } else {
            shader_needs_native16(&ms_bytes)
        };
        let layout_key = LayoutKey {
            layout_version: 1,
            convert_abi: atole_mh::EMU_CONVERT_ABI,
            dxil_ms_hash: ms_hash64,
            dxil_ps_hash: ps_hash64,
            dxil_as_hash: as_hash64,
            root_sig_hash,
            numthreads_x: ms_meta.numthreads_x,
            numthreads_y: ms_meta.numthreads_y,
            numthreads_z: ms_meta.numthreads_z,
            shader_max_verts: ms_meta.shader_max_verts,
            shader_max_prims: ms_meta.shader_max_prims,
            output_topology: if ms_meta.parsed {
                ms_meta.output_topology
            } else {
                3
            },
            policy: if needs16 {
                LAYOUT_POLICY_NEEDS_LOWER16
            } else {
                0
            },
        };
        let Ok(layout_hash) = compute_layout_hash(&layout_key) else {
            failed += 1;
            continue;
        };
        let (mesh_group_id, flags) = registry
            .and_then(|table| table.resolve(layout_hash).entry)
            .map(|entry| (entry.identity.mesh_group_id, entry.classify.flags))
            .unwrap_or((0, 0));
        let request = atole_mh::cache::ConvertBundleRequest {
            ms_bytes: &ms_bytes,
            ps_bytes: &ps_bytes,
            as_bytes: &as_bytes,
            ms_meta,
            layout_hash,
            mesh_group_id,
            ms_hash64,
            ps_hash64,
            as_hash64,
            root_sig_hash64: root_sig_hash,
            allow_fast: true,
            force_fallback: false,
            trust_asset_finite: (flags & atole_mh::mh_abi::registry::MregFlags::ASSET_VERIFIED) != 0,
            packed_attr,
        };
        let result = atole_mh::cache::convert_or_load_bundle(&request);
        if result.ok {
            prepared += 1;
        } else {
            failed += 1;
            crate::logging::warn(format_args!(
                "stage=warm_cache_prepare_failed layout={layout_hash:016x} reason={}",
                result.reason
            ));
        }
    }
    (group_count, prepared, failed, skipped)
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
        assert_eq!(report.codegen_rev, atole_mh::dxil_cache_dir_name());
        assert_eq!(report.codegen_rev, "v11_cg14");
        assert!(report.dxil_cache_dir.is_dir());
        assert_eq!(report.bundles_found, 0);
        assert!(!report.shader_cache_corrupt);

        let bundle = report.dxil_cache_dir.join("0123456789abcdef");
        std::fs::create_dir_all(&bundle).unwrap();
        std::fs::write(bundle.join("meta.bin"), [0u8; 208]).unwrap();
        // Old codegen revisions (v11_cg12/v11_cg13) must never be counted or
        // reused after the v0.10.16 bump.
        for old in ["v11_cg12", "v11_cg13"] {
            let old_bundle = root.join("mh_cache").join(old).join("fedcba9876543210");
            std::fs::create_dir_all(&old_bundle).unwrap();
            std::fs::write(old_bundle.join("meta.bin"), [0u8; 208]).unwrap();
        }
        let report2 = warm_cache(Some(&root)).unwrap();
        assert_eq!(report2.codegen_rev, "v11_cg14");
        assert_eq!(report2.bundles_found, 1);
        assert!(!report2.dxil_cache_dir.ends_with("v11_cg12"));
        assert!(!report2.dxil_cache_dir.ends_with("v11_cg13"));
        // Documented revision dirs still exist for operator visibility, but are
        // ignored by the new codegen revision.
        assert!(root.join("mh_cache").join("v11_cg12").is_dir());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn warm_cache_preserves_existing_old_dirs_and_is_idempotent() {
        let root = std::env::temp_dir().join(format!(
            "atole-warm-cache-old-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let old = root.join("mh_cache").join("v11_cg12").join("0123456789abcdef");
        std::fs::create_dir_all(&old).unwrap();
        std::fs::write(old.join("meta.bin"), [0u8; 208]).unwrap();
        let report = warm_cache(Some(&root)).unwrap();
        assert_eq!(report.codegen_rev, "v11_cg14");
        assert_eq!(report.bundles_found, 0);
        assert!(report.dxil_cache_dir.is_dir());
        assert!(report.dxil_cache_dir.ends_with("v11_cg14"));
        assert!(old.join("meta.bin").is_file(), "old cache is not deleted or migrated");
        let again = warm_cache(Some(&root)).unwrap();
        assert_eq!(again.bundles_found, report.bundles_found);
        assert_eq!(again.shader_cache_corrupt, report.shader_cache_corrupt);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn warm_cache_prepares_captured_shaders_offline_v11_cg14() {
        let _guard = crate::TEST_MESH_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let Ok(dxc) = atole_mh::mh_d3d12_raw::DxcSession::discover() else {
            eprintln!("DXC unavailable; skipping offline capture prewarm test");
            return;
        };
        let ms_hlsl = r#"
struct VSOut { float4 pos : SV_Position; };
[numthreads(4,1,1)]
[outputtopology("triangle")]
void main(uint gtid : SV_GroupThreadID, out vertices VSOut v[4], out indices uint3 t[2]) {
    uint lane = WaveReadLaneFirst(gtid);
    SetMeshOutputCounts(4, 2);
    if (gtid < 4u) { VSOut o; o.pos = float4(0, 0, 0.5 + float(lane) * 0.001, 1); v[gtid] = o; }
    if (gtid < 2u) { t[gtid] = uint3(0, 1, 2); }
}
"#;
        let ps_hlsl = "float4 main() : SV_Target { return float4(1, 0, 0, 1); }";
        let Ok(ms) = dxc.compile_hlsl(ms_hlsl, "ms_6_5", "main") else {
            return;
        };
        let Ok(ps) = dxc.compile_hlsl(ps_hlsl, "ps_6_0", "main") else {
            return;
        };
        let ms_hash = sha256_u64(&ms);
        let ps_hash = sha256_u64(&ps);
        let root = std::env::temp_dir().join(format!(
            "atole-warm-cache-capture-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let log_dir = root.join("logs");
        let shaders = log_dir.join("shaders");
        std::fs::create_dir_all(&shaders).unwrap();
        std::fs::write(
            shaders.join(format!("{ms_hash:016x}.ms.dxil")),
            &ms,
        )
        .unwrap();
        std::fs::write(
            shaders.join(format!("{ps_hash:016x}.ps.dxil")),
            &ps,
        )
        .unwrap();
        std::fs::write(
            log_dir.join("capture.jsonl"),
            format!(
                "{{\"type\":\"pso\",\"layout_hash\":\"0\",\"ms_hash\":\"{ms_hash:016x}\",\"ps_hash\":\"{ps_hash:016x}\",\"as_hash\":\"\",\"root_sig_hash\":\"0000000000001234\",\"has_as\":false,\"is_line\":false,\"ok\":true}}\n"
            ),
        )
        .unwrap();
        let cache_root = root.join("cache");
        let report = warm_cache_with_capture(Some(&cache_root), Some(&log_dir), &[])
            .expect("offline capture prewarm");
        assert_eq!(report.codegen_rev, "v11_cg14");
        assert_eq!(report.capture_pso_groups, 1);
        assert_eq!(report.captured_prepared, 1, "captured PSO prepared offline");
        assert_eq!(report.captured_failed, 0);
        assert_eq!(report.bundles_found, 1, "one v11_cg14 bundle written");
        let bundle_root = cache_root.join("mh_cache").join("v11_cg14");
        assert!(bundle_root.is_dir());
        let bundles = std::fs::read_dir(&bundle_root)
            .unwrap()
            .flatten()
            .filter(|e| e.path().join("meta.bin").is_file())
            .count();
        assert_eq!(bundles, 1);
        // Warm restart sees the bundle and prepares nothing new.
        let warm = warm_cache(Some(&cache_root)).expect("warm restart");
        assert_eq!(warm.bundles_found, 1);
        let _ = std::fs::remove_dir_all(&root);
    }
}
