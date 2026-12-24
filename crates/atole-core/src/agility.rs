//! Agility SDK `1.620.2` selection and runtime validation for the host device.
//!
//! The D3D12 loader reads the executable's `D3D12SDKVersion` (`620`) and
//! `D3D12SDKPath` (`.\D3D12\`) data exports and loads `D3D12Core.dll` from the
//! matching runtime directory. In ATOLE that directory is `runtime/D3D12/`
//! (gitignored, fetched by `scripts/get-runtimes.ps1`).

use std::fmt;
use std::path::{Path, PathBuf};

/// `D3D12_SDK_VERSION` of the pinned Agility SDK `1.620.2` package.
pub const AGILITY_SDK_VERSION: u32 = 620;

/// Human-readable release of the pinned Agility SDK.
pub const AGILITY_SDK_RELEASE: &str = "1.620.2";

/// Relative directory Windows resolves from `D3D12SDKPath`.
pub const AGILITY_SUBDIR: &str = "D3D12";

/// DLLs the pinned Agility runtime must provide.
pub const AGILITY_REQUIRED_FILES: [&str; 2] = ["D3D12Core.dll", "d3d12SDKLayers.dll"];

/// Environment override for the Agility runtime directory.
pub const AGILITY_DIR_ENV: &str = "ATOLE_AGILITY_DIR";

/// A pointer to a constant NUL-terminated path, as `D3D12SDKPath` is exported.
#[repr(transparent)]
pub struct SdkPath(*const u8);

// SAFETY: points to a static NUL-terminated byte string.
unsafe impl Sync for SdkPath {}

/// Exported for the Windows D3D12 loader: selects the bundled Agility runtime.
#[unsafe(no_mangle)]
pub static D3D12SDKVersion: u32 = AGILITY_SDK_VERSION;

/// Exported for the Windows D3D12 loader: runtime directory beside the exe.
#[unsafe(no_mangle)]
pub static D3D12SDKPath: SdkPath = SdkPath(c".\\D3D12\\".as_ptr().cast());

/// Validated Agility runtime files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgilityRuntime {
    pub dir: PathBuf,
    pub d3d12_core: PathBuf,
    pub d3d12_sdk_layers: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgilityError {
    MissingDir(PathBuf),
    MissingFile(PathBuf),
    EmptyFile(PathBuf),
}

impl fmt::Display for AgilityError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingDir(dir) => {
                write!(f, "Agility runtime directory not found: {}", dir.display())
            }
            Self::MissingFile(path) => {
                write!(f, "Agility runtime file missing: {}", path.display())
            }
            Self::EmptyFile(path) => {
                write!(f, "Agility runtime file is empty: {}", path.display())
            }
        }
    }
}

impl std::error::Error for AgilityError {}

/// Candidate runtime directories, in priority order, without touching the repo.
pub fn runtime_dir_candidates(exe_dir: &Path) -> Vec<PathBuf> {
    let mut out = vec![exe_dir.join(AGILITY_SUBDIR)];
    // Development fallback: walk up from the executable's directory looking
    // for the repository's `runtime/D3D12/` directory.
    for ancestor in exe_dir.ancestors().skip(1) {
        out.push(ancestor.join("runtime").join(AGILITY_SUBDIR));
    }
    out
}

/// Resolves the Agility runtime directory from env override, beside the
/// executable, or from the repository's `runtime/D3D12/` fallback.
pub fn resolve_runtime_dir() -> PathBuf {
    if let Some(v) = std::env::var_os(AGILITY_DIR_ENV).filter(|v| !v.is_empty()) {
        return PathBuf::from(v);
    }
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(PathBuf::from));
    if let Some(dir) = exe_dir.as_deref() {
        let candidates = runtime_dir_candidates(dir);
        if let Some(found) = candidates.iter().find(|candidate| candidate.is_dir()) {
            return found.clone();
        }
        return dir.join(AGILITY_SUBDIR);
    }
    PathBuf::from("runtime").join(AGILITY_SUBDIR)
}

/// Validates the two required DLLs of the pinned Agility SDK `1.620.2`.
pub fn validate_runtime_dir(dir: &Path) -> Result<AgilityRuntime, AgilityError> {
    if !dir.is_dir() {
        return Err(AgilityError::MissingDir(dir.to_path_buf()));
    }
    let mut paths = Vec::with_capacity(AGILITY_REQUIRED_FILES.len());
    for name in AGILITY_REQUIRED_FILES {
        let path = dir.join(name);
        let meta = std::fs::metadata(&path).map_err(|_| AgilityError::MissingFile(path.clone()))?;
        if !meta.is_file() {
            return Err(AgilityError::MissingFile(path));
        }
        if meta.len() == 0 {
            return Err(AgilityError::EmptyFile(path));
        }
        paths.push(path);
    }
    Ok(AgilityRuntime {
        dir: dir.to_path_buf(),
        d3d12_core: paths[0].clone(),
        d3d12_sdk_layers: paths[1].clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "atole-core-agility-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn sdk_constants_match_pinned_agility_package() {
        assert_eq!(AGILITY_SDK_VERSION, 620);
        assert_eq!(AGILITY_SDK_RELEASE, "1.620.2");
        assert_eq!(D3D12SDKVersion, 620);
    }

    #[test]
    fn validates_synthetic_agility_runtime() {
        let dir = scratch("valid");
        for name in AGILITY_REQUIRED_FILES {
            std::fs::write(dir.join(name), b"synthetic").unwrap();
        }
        let rt = validate_runtime_dir(&dir).unwrap();
        assert_eq!(rt.dir, dir);
        assert!(rt.d3d12_core.ends_with("D3D12Core.dll"));
        assert!(rt.d3d12_sdk_layers.ends_with("d3d12SDKLayers.dll"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_missing_or_empty_runtime_files() {
        let dir = scratch("invalid");
        assert_eq!(
            validate_runtime_dir(&dir),
            Err(AgilityError::MissingFile(dir.join("D3D12Core.dll")))
        );
        std::fs::write(dir.join("D3D12Core.dll"), b"").unwrap();
        assert_eq!(
            validate_runtime_dir(&dir),
            Err(AgilityError::EmptyFile(dir.join("D3D12Core.dll")))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn candidates_include_executable_and_repo_runtime() {
        let exe_dir = scratch("exe");
        let candidates = runtime_dir_candidates(&exe_dir);
        assert_eq!(candidates[0], exe_dir.join("D3D12"));
        assert!(candidates.iter().any(|p| p.ends_with("runtime/D3D12") || p.ends_with("runtime\\D3D12")));
        let _ = std::fs::remove_dir_all(&exe_dir);
    }
}
