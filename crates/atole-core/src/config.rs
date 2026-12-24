//! Where the runtime's files live: each path comes from its environment
//! variable, else a default outside the source tree.
//!
//! Ported from `refs/vodka` `larp-core::config` with `std` errors instead of
//! `anyhow`. ATOLE owns the `ATOLE_*` names and keeps the legacy `LARP_*`
//! names as a compatibility fallback.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};

use crate::policy::{self, PolicyError};

/// Runtime paths. Game-derived data always lives outside the repository.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Config {
    /// The user's dump of the title (`ATOLE_GAME_DIR`, legacy `LARP_GAME_DIR`).
    pub game_dir: Option<PathBuf>,
    /// Root for all derived data (`ATOLE_CACHE_DIR`). Always outside the
    /// repository; may be deleted at any time.
    pub cache_dir: PathBuf,
    /// Persistent local data (`ATOLE_DATA_DIR`). Never inside the cache.
    pub data_dir: PathBuf,
}

impl Config {
    /// Loads configuration from the environment.
    ///
    /// Empty environment values are treated as unset. Defaults are a portable
    /// `cache`/`data` folder beside the executable when one already exists
    /// outside the repository, else a per-user directory outside the source
    /// tree.
    pub fn load() -> io::Result<Self> {
        let var = |key: &str| std::env::var_os(key);
        let cache_dir = match env_path("ATOLE_CACHE_DIR", "LARP_CACHE_DIR", &var) {
            Some(dir) => dir,
            None => default_dir("cache")?,
        };
        let data_dir = match env_path("ATOLE_DATA_DIR", "LARP_DATA_DIR", &var) {
            Some(dir) => dir,
            None => default_dir("data")?,
        };
        Ok(Self {
            game_dir: env_path("ATOLE_GAME_DIR", "LARP_GAME_DIR", &var),
            cache_dir,
            data_dir,
        })
    }

    /// Returns `<cache_dir>/<sub>`, creating it after checking that it is
    /// outside the source tree.
    pub fn cache_subdir(&self, sub: &str) -> io::Result<PathBuf> {
        subdir(&self.cache_dir, sub)
    }

    /// Returns `<data_dir>/<sub>`, creating it after checking that it is
    /// outside the source tree.
    pub fn data_subdir(&self, sub: &str) -> io::Result<PathBuf> {
        subdir(&self.data_dir, sub)
    }
}

fn env_path(
    primary: &str,
    legacy: &str,
    var: &impl Fn(&str) -> Option<OsString>,
) -> Option<PathBuf> {
    var(primary)
        .filter(|value| !value.is_empty())
        .or_else(|| var(legacy).filter(|value| !value.is_empty()))
        .map(PathBuf::from)
}

fn subdir(root: &Path, sub: &str) -> io::Result<PathBuf> {
    let dir = root.join(sub);
    policy::ensure_outside_repo(&dir).map_err(policy_error)?;
    std::fs::create_dir_all(&dir).map_err(|source| {
        io::Error::new(
            source.kind(),
            format!("creating {}: {source}", dir.display()),
        )
    })?;
    Ok(dir)
}

fn policy_error(err: PolicyError) -> io::Error {
    let kind = match err {
        PolicyError::InsideRepo { .. } => io::ErrorKind::PermissionDenied,
        PolicyError::Io { .. } => io::ErrorKind::Other,
    };
    io::Error::new(kind, err)
}

/// `<name>` beside the running executable when that folder already exists
/// (a portable install keeps `data` and `cache` there), else the per-user
/// default. A folder inside the source tree is never picked up.
fn default_dir(name: &str) -> io::Result<PathBuf> {
    if let Some(exe_dir) = std::env::current_exe()
        .ok()
        .as_deref()
        .and_then(Path::parent)
    {
        if let Some(dir) = portable_dir(exe_dir, name) {
            return Ok(dir);
        }
    }
    let dir = default_dir_from(name, |key| std::env::var_os(key))?;
    policy::ensure_outside_repo(&dir).map_err(policy_error)?;
    Ok(dir)
}

fn default_dir_from(name: &str, var: impl Fn(&str) -> Option<OsString>) -> io::Result<PathBuf> {
    let var = |key: &str| var(key).filter(|value| !value.is_empty());
    let base = default_base(&var)?;
    Ok(base.join("atole").join(name))
}

#[cfg(windows)]
fn default_base(var: &impl Fn(&str) -> Option<OsString>) -> io::Result<PathBuf> {
    var("LOCALAPPDATA").map(PathBuf::from).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "cannot determine a user directory; set ATOLE_CACHE_DIR and ATOLE_DATA_DIR",
        )
    })
}

#[cfg(not(windows))]
fn default_base(var: &impl Fn(&str) -> Option<OsString>) -> io::Result<PathBuf> {
    var("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| var("HOME").map(|home| PathBuf::from(home).join(".cache")))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "cannot determine a user directory; set ATOLE_CACHE_DIR and ATOLE_DATA_DIR",
            )
        })
}

/// `<dir>/<name>` when it is an existing folder outside the source tree.
fn portable_dir(dir: &Path, name: &str) -> Option<PathBuf> {
    let candidate = dir.join(name);
    (candidate.is_dir() && policy::ensure_outside_repo(&candidate).is_ok()).then_some(candidate)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir()
                .join(format!("atole-core-config-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn env<'a>(vars: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<OsString> + 'a {
        move |key| {
            vars.iter()
                .find(|(name, _)| *name == key)
                .map(|(_, value)| OsString::from(value))
        }
    }

    #[test]
    fn env_path_prefers_primary_then_legacy_and_ignores_empty() {
        let get = env(&[("ATOLE_CACHE_DIR", "primary"), ("LARP_CACHE_DIR", "legacy")]);
        assert_eq!(
            env_path("ATOLE_CACHE_DIR", "LARP_CACHE_DIR", &get),
            Some(PathBuf::from("primary"))
        );

        let get = env(&[("ATOLE_CACHE_DIR", ""), ("LARP_CACHE_DIR", "legacy")]);
        assert_eq!(
            env_path("ATOLE_CACHE_DIR", "LARP_CACHE_DIR", &get),
            Some(PathBuf::from("legacy"))
        );

        let get = env(&[("ATOLE_CACHE_DIR", ""), ("LARP_CACHE_DIR", "")]);
        assert_eq!(env_path("ATOLE_CACHE_DIR", "LARP_CACHE_DIR", &get), None);

        let get = env(&[]);
        assert_eq!(env_path("ATOLE_CACHE_DIR", "LARP_CACHE_DIR", &get), None);
    }

    #[cfg(windows)]
    #[test]
    fn default_dir_uses_local_app_data_on_windows() {
        let get = env(&[("LOCALAPPDATA", "local-base"), ("HOME", "home-base")]);
        assert_eq!(
            default_dir_from("cache", &get).unwrap(),
            Path::new("local-base").join("atole").join("cache")
        );
        let get = env(&[("LOCALAPPDATA", "")]);
        assert_eq!(
            default_dir_from("cache", &get).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn default_dir_uses_xdg_then_home_on_unix() {
        let all = [
            ("LOCALAPPDATA", "local-base"),
            ("XDG_CACHE_HOME", "xdg"),
            ("HOME", "home"),
        ];
        assert_eq!(
            default_dir_from("cache", env(&all)).unwrap(),
            Path::new("xdg").join("atole").join("cache")
        );
        assert_eq!(
            default_dir_from("cache", env(&[("HOME", "home")])).unwrap(),
            Path::new("home").join(".cache").join("atole").join("cache")
        );
        assert_eq!(
            default_dir_from("cache", env(&[("XDG_CACHE_HOME", ""), ("HOME", "")]))
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound
        );
    }

    #[test]
    fn portable_dir_uses_an_existing_folder_beside_the_executable() {
        let install = TempDir::new("portable");
        std::fs::create_dir(install.path().join("data")).unwrap();
        assert_eq!(
            portable_dir(install.path(), "data"),
            Some(install.path().join("data"))
        );
        assert_eq!(
            portable_dir(install.path(), "cache"),
            None,
            "a missing folder falls back to the default"
        );

        std::fs::write(install.path().join("cache"), b"").unwrap();
        assert_eq!(
            portable_dir(install.path(), "cache"),
            None,
            "a file is not a folder"
        );
    }

    #[test]
    fn portable_dir_never_picks_a_folder_inside_the_source_tree() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..");
        // `crates` exists in the workspace and stands in for a `data` folder
        // beside a binary built into the checkout.
        assert_eq!(portable_dir(&root, "crates"), None);
    }

    #[test]
    fn subdirs_are_created_outside_the_repo_and_refused_inside_it() {
        let temp = TempDir::new("subdir");
        let cfg = Config {
            game_dir: None,
            cache_dir: temp.path().join("cache-root"),
            data_dir: temp.path().join("data-root"),
        };
        let cache = cfg.cache_subdir("shaders").unwrap();
        assert_eq!(cache, temp.path().join("cache-root").join("shaders"));
        assert!(cache.is_dir());
        let data = cfg.data_subdir("saves").unwrap();
        assert_eq!(data, temp.path().join("data-root").join("saves"));
        assert!(data.is_dir());

        let inside = Path::new(env!("CARGO_MANIFEST_DIR")).to_path_buf();
        let bad = Config {
            game_dir: None,
            cache_dir: inside.clone(),
            data_dir: inside.clone(),
        };
        let err = bad.cache_subdir("atole-must-not-create").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        assert!(!inside.join("atole-must-not-create").exists());
        let err = bad.data_subdir("atole-must-not-create").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        assert!(!inside.join("atole-must-not-create").exists());
    }

    #[test]
    fn load_reads_the_environment_or_defaults_without_creating_folders() {
        let cfg = Config::load().unwrap();
        assert!(!cfg.cache_dir.as_os_str().is_empty());
        assert!(!cfg.data_dir.as_os_str().is_empty());
    }
}
