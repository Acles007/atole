//! In-process bridge between the ATOLE runtime base and the native
//! `mesh-hybrid-rs` v0.10.16 emulation engine in `atole-mh`.
//!
//! No `d3d12.dll` proxy is involved: `atole-core` validates the Agility SDK
//! `1.620.2` runtime and initializes `atole-mh` path accounting directly.

use std::ffi::OsStr;
use std::fmt;
use std::path::{Path, PathBuf};

use atole_mh::tuning::MeshTuning;
use crate::agility::{self, AgilityError, AgilityRuntime};

pub use atole_mh::{
    dxil_cache_dir_name, select_dispatch_mode, topology_cache_budget_bytes,
    topology_cache_enabled, DispatchHint, MeshDispatchMode, DXIL_CODEGEN_REV,
};

/// Legacy pre-v0.10.12 fixed scratch reservation (32 ring windows), kept only
/// to report the memory saved by the compact `v0.10.16` scratch pool.
pub const UMA_LEGACY_SCRATCH_MIB: u64 = atole_mh::tuning::LEGACY_FIXED_SCRATCH_MIB;
/// Hard cap for `TopologyCache` on the 32 GiB UMA target (manual override is
/// still clamped by atole-mh to `1..=2048 MiB`).
pub const UMA_TOPOLOGY_CACHE_MAX_BYTES: u64 = 512 << 20;

/// Worst-case fixed GPU memory reserved by the mesh hot path on a 32 GiB UMA
/// host (compact scratch pool + upload ring + `TopologyCache`). With the
/// `v0.10.16` cross-CL scratch reuse the default reserved scratch drops from
/// the legacy 339 MiB fixed layout to a compact 96 MiB pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UmaMemoryPlan {
    pub scratch_pool_mb: u32,
    pub scratch_mib: u64,
    pub scratch_bytes: u64,
    pub fast_slots: u32,
    pub upload_ring_max_bytes: u64,
    pub topology_cache_bytes: u64,
    pub total_bytes: u64,
    pub legacy_total_bytes: u64,
    pub saved_bytes: u64,
}

/// Computes the bounded memory plan for the 32 GiB UMA target using the typed
/// mesh tuning. `requested_topo` is clamped to `[1 MiB, UMA_TOPOLOGY_CACHE_MAX_BYTES]`.
pub fn uma_memory_plan_for(tuning: &MeshTuning, requested_topo_bytes: u64) -> UmaMemoryPlan {
    let scratch_pool_mb = tuning
        .scratch_mb
        .clamp(
            atole_mh::tuning::MIN_SCRATCH_MB,
            atole_mh::tuning::MAX_SCRATCH_MB,
        );
    let scratch_bytes = u64::from(scratch_pool_mb) << 20;
    let fast_slots = atole_mh::fast_slot_count(scratch_bytes);
    let topology_cache_bytes = requested_topo_bytes.clamp(1 << 20, UMA_TOPOLOGY_CACHE_MAX_BYTES);
    let upload_ring_max_bytes = atole_mh::scratch::UPLOAD_RING_MAX_BYTES;
    let total_bytes = scratch_bytes
        .saturating_add(upload_ring_max_bytes)
        .saturating_add(topology_cache_bytes);
    let legacy_scratch_bytes = UMA_LEGACY_SCRATCH_MIB << 20;
    let legacy_total_bytes = legacy_scratch_bytes
        .saturating_add(upload_ring_max_bytes)
        .saturating_add(topology_cache_bytes);
    UmaMemoryPlan {
        scratch_pool_mb,
        scratch_mib: scratch_bytes >> 20,
        scratch_bytes,
        fast_slots,
        upload_ring_max_bytes,
        topology_cache_bytes,
        total_bytes,
        legacy_total_bytes,
        saved_bytes: legacy_total_bytes.saturating_sub(total_bytes),
    }
}

/// Computes the bounded memory plan for the current environment tuning.
pub fn uma_memory_plan(requested_topo_bytes: u64) -> UmaMemoryPlan {
    uma_memory_plan_for(&MeshTuning::from_env(), requested_topo_bytes)
}

/// Environment/CLI variable carrying the local test title directory.
pub const GAME_DIR_ENV: &str = "ATOLE_GAME_DIR";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MeshBridge {
    pub agility: AgilityRuntime,
    pub mesh_tuning: MeshTuning,
    pub mesh_cache_root: PathBuf,
    pub topology_cache_enabled: bool,
    pub topology_cache_budget_bytes: u64,
    pub game_dir: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MeshBridgeError {
    Agility(AgilityError),
    MissingGameDir,
    InvalidGameDir(PathBuf),
    CachePolicy(String),
}

impl fmt::Display for MeshBridgeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Agility(e) => write!(f, "{e}"),
            Self::MissingGameDir => {
                write!(f, "test title directory not set (--game-dir or {GAME_DIR_ENV})")
            }
            Self::InvalidGameDir(dir) => {
                write!(f, "test title directory is not a directory: {}", dir.display())
            }
            Self::CachePolicy(msg) => write!(f, "mesh cache directory rejected by policy: {msg}"),
        }
    }
}

impl std::error::Error for MeshBridgeError {}

impl From<AgilityError> for MeshBridgeError {
    fn from(value: AgilityError) -> Self {
        Self::Agility(value)
    }
}

/// Resolves the private test directory from a CLI value first and the ATOLE
/// environment variable second. No path is hardcoded in code or docs.
pub fn resolve_game_dir(cli: Option<&Path>, env_value: Option<&OsStr>) -> Option<PathBuf> {
    cli.filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .or_else(|| {
            env_value
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        })
}

fn resolve_mesh_cache_root(lookup: &mut dyn FnMut(&str) -> Option<std::ffi::OsString>) -> Result<PathBuf, MeshBridgeError> {
    if let Some(raw) = lookup("MESH_HYBRID_CACHE_DIR").filter(|v| !v.is_empty()) {
        let root = PathBuf::from(raw);
        crate::policy::ensure_outside_repo(&root)
            .map_err(|err| MeshBridgeError::CachePolicy(err.to_string()))?;
        return Ok(root);
    }
    let cfg = crate::config::Config::load()
        .map_err(|err| MeshBridgeError::CachePolicy(err.to_string()))?;
    let root = cfg.cache_dir.join("mh_cache");
    crate::policy::ensure_outside_repo(&root)
        .map_err(|err| MeshBridgeError::CachePolicy(err.to_string()))?;
    Ok(root)
}

impl MeshBridge {
    /// Validates the pinned Agility SDK runtime, checks the optional local test
    /// directory, applies the typed mesh tuning and initializes `atole-mh`
    /// cache/log roots. The mesh cache root always resolves outside the
    /// repository (`<ATOLE_CACHE_DIR>/mh_cache` unless
    /// `MESH_HYBRID_CACHE_DIR` is set).
    pub fn init(
        runtime_dir: &Path,
        game_dir: Option<&Path>,
        require_game_dir: bool,
    ) -> Result<Self, MeshBridgeError> {
        let agility = agility::validate_runtime_dir(runtime_dir)?;
        if let Some(dir) = game_dir {
            if !dir.is_dir() {
                return Err(MeshBridgeError::InvalidGameDir(dir.to_path_buf()));
            }
        } else if require_game_dir {
            return Err(MeshBridgeError::MissingGameDir);
        }

        let mesh_tuning = MeshTuning::from_env();
        mesh_tuning.apply();
        let mesh_cache_root = resolve_mesh_cache_root(&mut |key| std::env::var_os(key))?;
        // The engine reads the cache root during `init_paths`; align it with
        // the typed external cache directory so warm-cache and runtime share it.
        if mesh_cache_root != Path::new("") {
            std::env::set_var("MESH_HYBRID_CACHE_DIR", &mesh_cache_root);
        }

        let exe_dir = agility
            .dir
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| agility.dir.clone());
        let log_dir = exe_dir.join("atole-logs");
        atole_mh::init(agility.dir.clone(), exe_dir, log_dir);
        crate::logging::info(format_args!(
            "stage=mesh_runtime_config topo_cache={} barrier_fusion={} max_inflight={} scratch_mb={} capture={} codegen_rev={}",
            mesh_tuning.topo_cache.label(),
            u8::from(mesh_tuning.barrier_fusion),
            mesh_tuning.max_inflight,
            mesh_tuning.scratch_mb,
            u8::from(mesh_tuning.capture),
            atole_mh::DXIL_CODEGEN_REV,
        ));

        Ok(Self {
            topology_cache_enabled: topology_cache_enabled(),
            topology_cache_budget_bytes: topology_cache_budget_bytes(),
            mesh_tuning,
            mesh_cache_root,
            agility,
            game_dir: game_dir.map(Path::to_path_buf),
        })
    }

    /// Convenience route selector for the host command-list hook.
    pub fn select_dispatch(&self, hint: DispatchHint, skip_far_shadows: bool) -> MeshDispatchMode {
        select_dispatch_mode(hint, skip_far_shadows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn game_dir_prefers_cli_then_env() {
        let cli = Path::new("from-cli");
        let env = OsStr::new("from-env");
        assert_eq!(
            resolve_game_dir(Some(cli), Some(env)),
            Some(PathBuf::from("from-cli"))
        );
        assert_eq!(
            resolve_game_dir(None, Some(env)),
            Some(PathBuf::from("from-env"))
        );
        assert_eq!(resolve_game_dir(None, None), None);
    }

    #[test]
    fn bridge_wires_agility_runtime_and_atole_mh_budget() {
        let tuning = MeshTuning::default();
        let plan = uma_memory_plan_for(&tuning, 64 << 20);
        assert_eq!(plan.scratch_pool_mb, 96);
        assert_eq!(plan.scratch_mib, 96);
        assert_eq!(plan.scratch_bytes, 96 << 20);
        assert_eq!(plan.fast_slots, 749);
        assert_eq!(plan.topology_cache_bytes, 64 << 20);
        assert_eq!(plan.upload_ring_max_bytes, 32 << 20);
        assert_eq!(plan.total_bytes, 192 << 20);
        assert_eq!(plan.legacy_total_bytes, 435 << 20);
        assert_eq!(plan.saved_bytes, 243 << 20);
        // Fixed mesh hot-path reservation stays below 512 MiB (well below the
        // 28_672 MiB watchdog limit even with a small pagefile).
        assert!(plan.total_bytes < 512 << 20, "plan={plan:?}");
        // Requested budget above the UMA cap is clamped, never unbounded.
        assert_eq!(
            uma_memory_plan_for(&tuning, 4096 << 20).topology_cache_bytes,
            UMA_TOPOLOGY_CACHE_MAX_BYTES
        );
        assert_eq!(
            uma_memory_plan_for(&tuning, 0).topology_cache_bytes,
            1 << 20
        );
        let tuned = MeshTuning {
            scratch_mb: 128,
            ..tuning
        };
        assert_eq!(uma_memory_plan_for(&tuned, 64 << 20).fast_slots, 765);
        let dir = std::env::temp_dir().join(format!(
            "atole-core-mesh-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let runtime = dir.join("D3D12");
        let game = dir.join("title");
        std::fs::create_dir_all(&runtime).unwrap();
        std::fs::create_dir_all(&game).unwrap();
        for name in agility::AGILITY_REQUIRED_FILES {
            std::fs::write(runtime.join(name), b"synthetic").unwrap();
        }

        let bridge = MeshBridge::init(&runtime, Some(&game), true).unwrap();
        assert_eq!(bridge.agility.dir, runtime);
        assert!(((1 << 20)..=(2048 << 20)).contains(&bridge.topology_cache_budget_bytes));
        assert_eq!(
            bridge.select_dispatch(
                DispatchHint {
                    is_far_shadow_cascade: true,
                    topology_cached: true,
                },
                true,
            ),
            MeshDispatchMode::Skipped
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mesh_cache_root_outside_repo_policy_is_enforced() {
        let inside = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let mut lookup = |key: &str| {
            (key == "MESH_HYBRID_CACHE_DIR").then(|| inside.clone().into_os_string())
        };
        assert!(matches!(
            resolve_mesh_cache_root(&mut lookup),
            Err(MeshBridgeError::CachePolicy(_))
        ));
        let outside = std::env::temp_dir().join(format!(
            "atole-mesh-cache-policy-{}",
            std::process::id()
        ));
        let mut lookup_outside = |key: &str| {
            (key == "MESH_HYBRID_CACHE_DIR").then(|| outside.clone().into_os_string())
        };
        assert_eq!(
            resolve_mesh_cache_root(&mut lookup_outside).unwrap(),
            outside
        );
    }

    #[test]
    fn bridge_requires_game_dir_when_requested() {
        let dir = std::env::temp_dir().join(format!(
            "atole-core-mesh-req-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let runtime = dir.join("D3D12");
        std::fs::create_dir_all(&runtime).unwrap();
        for name in agility::AGILITY_REQUIRED_FILES {
            std::fs::write(runtime.join(name), b"synthetic").unwrap();
        }
        assert_eq!(
            MeshBridge::init(&runtime, None, true).unwrap_err(),
            MeshBridgeError::MissingGameDir
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
