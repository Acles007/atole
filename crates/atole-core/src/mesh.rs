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
