//! In-process bridge between the ATOLE runtime base and the native
//! `mesh-hybrid-rs` v0.10.8 emulation engine in `atole-mh`.
//!
//! No `d3d12.dll` proxy is involved: `atole-core` validates the Agility SDK
//! `1.620.2` runtime and initializes `atole-mh` path accounting directly.

use std::ffi::OsStr;
use std::fmt;
use std::path::{Path, PathBuf};

use crate::agility::{self, AgilityError, AgilityRuntime};

pub use atole_mh::{
    select_dispatch_mode, topology_cache_budget_bytes, topology_cache_enabled, DispatchHint,
    MeshDispatchMode,
};

/// Worst-case fixed GPU memory reserved by the mesh hot path on a 32 GiB UMA
/// host (scratch ring + upload ring + `TopologyCache`). Kept well under 1 % of
/// system RAM so Vega 8 never pages; the scratch total follows the shader
/// metadata layout and cannot be shrunk below `TOTAL_BYTES`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UmaMemoryPlan {
    pub scratch_ring_slots: u32,
    pub scratch_bytes: u64,
    pub upload_ring_max_bytes: u64,
    pub topology_cache_bytes: u64,
    pub total_bytes: u64,
}

/// Default scratch ring slots on the 32 GiB UMA target (Vega 8). The engine
/// falls back 32 -> 16 -> 8 -> 1 automatically if allocation fails.
pub const UMA_SCRATCH_RING_SLOTS: u32 = 32;
/// Hard cap for `TopologyCache` on the 32 GiB UMA target (manual override is
/// still clamped by atole-mh to `1..=2048 MiB`).
pub const UMA_TOPOLOGY_CACHE_MAX_BYTES: u64 = 512 << 20;

/// Computes the bounded memory plan for the 32 GiB UMA target. `requested_topo`
/// is clamped to `[1 MiB, UMA_TOPOLOGY_CACHE_MAX_BYTES]`.
pub fn uma_memory_plan(requested_topo_bytes: u64) -> UmaMemoryPlan {
    let slots = UMA_SCRATCH_RING_SLOTS;
    let scratch_bytes = atole_mh::scratch::TOTAL_BYTES
        .saturating_add(u64::from(slots - 1).saturating_mul(atole_mh::scratch::SLOT_STRIDE_BYTES));
    let topology_cache_bytes = requested_topo_bytes.clamp(1 << 20, UMA_TOPOLOGY_CACHE_MAX_BYTES);
    let upload_ring_max_bytes = atole_mh::scratch::UPLOAD_RING_MAX_BYTES;
    UmaMemoryPlan {
        scratch_ring_slots: slots,
        scratch_bytes,
        upload_ring_max_bytes,
        topology_cache_bytes,
        total_bytes: scratch_bytes
            .saturating_add(upload_ring_max_bytes)
            .saturating_add(topology_cache_bytes),
    }
}

/// Environment/CLI variable carrying the local test title directory.
pub const GAME_DIR_ENV: &str = "ATOLE_GAME_DIR";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MeshBridge {
    pub agility: AgilityRuntime,
    pub topology_cache_enabled: bool,
    pub topology_cache_budget_bytes: u64,
    pub game_dir: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MeshBridgeError {
    Agility(AgilityError),
    MissingGameDir,
    InvalidGameDir(PathBuf),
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

impl MeshBridge {
    /// Validates the pinned Agility SDK runtime, checks the optional local test
    /// directory, and initializes `atole-mh` cache/log roots inside the runtime
    /// output directory (never inside the repository or the title folder).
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

        let exe_dir = agility
            .dir
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| agility.dir.clone());
        let log_dir = exe_dir.join("atole-logs");
        atole_mh::init(agility.dir.clone(), exe_dir, log_dir);

        Ok(Self {
            topology_cache_enabled: topology_cache_enabled(),
            topology_cache_budget_bytes: topology_cache_budget_bytes(),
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
        let plan = uma_memory_plan(64 << 20);
        assert_eq!(plan.scratch_ring_slots, 32);
        assert_eq!(plan.topology_cache_bytes, 64 << 20);
        assert_eq!(plan.upload_ring_max_bytes, 32 << 20);
        assert_eq!(
            plan.scratch_bytes,
            atole_mh::scratch::TOTAL_BYTES + 31 * atole_mh::scratch::SLOT_STRIDE_BYTES
        );
        // Fixed mesh hot-path reservation stays below 512 MiB (1.6 % of 32 GiB;
        // well below the 28_672 MiB watchdog limit even with a small pagefile).
        assert!(plan.total_bytes < 512 << 20, "plan={plan:?}");
        // Requested budget above the UMA cap is clamped, never unbounded.
        assert_eq!(
            uma_memory_plan(4096 << 20).topology_cache_bytes,
            UMA_TOPOLOGY_CACHE_MAX_BYTES
        );
        assert_eq!(uma_memory_plan(0).topology_cache_bytes, 1 << 20);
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
