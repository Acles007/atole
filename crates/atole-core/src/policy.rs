//! Runtime policy: game-derived data never lands inside the source tree.
//!
//! Everything the runtime produces from the user's files (converted assets,
//! prepared images, shader caches, reports) is as much "from the game" as the
//! files themselves. Every caller must pass the destination through
//! [`ensure_outside_repo`] before writing.

use std::fmt;
use std::path::{Component, Path, PathBuf};

/// Marker file at the root of an ATOLE source tree.
pub const ROOT_MARKER: &str = ".atole-root";

/// Legacy marker file recognized on checkouts of the same layout.
pub const LEGACY_ROOT_MARKER: &str = ".larp-root";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PolicyError {
    InsideRepo { path: PathBuf, root: PathBuf },
    Io { path: PathBuf, message: String },
}

impl fmt::Display for PolicyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InsideRepo { path, root } => write!(
                f,
                "refusing to use {} for game-derived data: it is inside the ATOLE source tree ({})",
                path.display(),
                root.display()
            ),
            Self::Io { path, message } => write!(f, "cannot resolve {}: {message}", path.display()),
        }
    }
}

impl std::error::Error for PolicyError {}

/// Returns `Ok` only if `path` is outside every ATOLE source tree.
///
/// `path` does not have to exist yet. Two checks are made:
/// 1. it is not below the source tree this binary was compiled from;
/// 2. none of its resolved ancestors contains [`ROOT_MARKER`] or
///    [`LEGACY_ROOT_MARKER`] as a file (catches other clones/copies).
pub fn ensure_outside_repo(path: &Path) -> Result<(), PolicyError> {
    let resolved = resolve(path)?;
    if let Ok(root) = std::fs::canonicalize(compiled_workspace_root()) {
        if resolved.starts_with(&root) {
            return Err(PolicyError::InsideRepo {
                path: path.to_path_buf(),
                root,
            });
        }
    }
    for ancestor in resolved.ancestors() {
        if ancestor.join(ROOT_MARKER).is_file() || ancestor.join(LEGACY_ROOT_MARKER).is_file() {
            return Err(PolicyError::InsideRepo {
                path: path.to_path_buf(),
                root: ancestor.to_path_buf(),
            });
        }
    }
    Ok(())
}

fn compiled_workspace_root() -> PathBuf {
    // crates/atole-core -> workspace root
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..")
}

/// Canonicalizes the longest existing prefix of `path` and re-appends the
/// rest, so paths which do not exist yet can still be compared. Parent steps
/// (`..`) after missing directories are followed across existing links.
fn resolve(path: &Path) -> Result<PathBuf, PolicyError> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|source| PolicyError::Io {
                path: path.to_path_buf(),
                message: source.to_string(),
            })?
            .join(path)
    };

    let mut existing = absolute.as_path();
    let mut rest: Vec<Component<'_>> = Vec::new();
    loop {
        match std::fs::canonicalize(existing) {
            Ok(mut out) => {
                // A parent step can bring us back to an existing directory.
                // Follow links there before checking the resulting ancestors.
                let mut recheck = false;
                for component in rest.into_iter().rev() {
                    if component == Component::ParentDir {
                        out.pop();
                        recheck = true;
                    } else {
                        out.push(component);
                        if recheck {
                            match out.canonicalize() {
                                Ok(canon) => out = canon,
                                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                                    recheck = false;
                                }
                                Err(source) => {
                                    return Err(PolicyError::Io {
                                        path: out,
                                        message: source.to_string(),
                                    });
                                }
                            }
                        }
                    }
                }
                return Ok(out);
            }
            Err(source) => match (existing.parent(), existing.components().next_back()) {
                (Some(parent), Some(last)) => {
                    rest.push(last);
                    existing = parent;
                }
                _ => {
                    return Err(PolicyError::Io {
                        path: path.to_path_buf(),
                        message: source.to_string(),
                    });
                }
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{ensure_outside_repo, PolicyError, LEGACY_ROOT_MARKER, ROOT_MARKER};
    use std::path::{Path, PathBuf};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("atole-policy-{}-{name}", std::process::id()));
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

    fn inside(path: &Path) -> bool {
        matches!(
            ensure_outside_repo(path),
            Err(PolicyError::InsideRepo { .. })
        )
    }

    #[test]
    fn compiled_repo_tree_is_refused() {
        let here = Path::new(env!("CARGO_MANIFEST_DIR"));
        assert!(inside(here));
        assert!(inside(&here.join("src").join("policy.rs")));
        assert!(inside(&here.join("not").join("there").join("yet")));
        let root = here.join("..").join("..");
        assert!(inside(&root.join("target").join("cache")));
    }

    #[test]
    fn path_outside_any_tree_is_allowed_whether_or_not_it_exists() {
        let scratch = TempDir::new("outside");
        ensure_outside_repo(scratch.path()).unwrap();
        ensure_outside_repo(&scratch.path().join("not").join("there").join("yet")).unwrap();
    }

    #[test]
    fn another_copy_is_refused_by_either_root_marker() {
        for marker in [ROOT_MARKER, LEGACY_ROOT_MARKER] {
            let scratch = TempDir::new("copy");
            let copy = scratch.path().join("copy");
            std::fs::create_dir_all(copy.join("crates")).unwrap();
            std::fs::write(copy.join(marker), b"").unwrap();
            assert!(inside(&copy), "{marker}");
            assert!(inside(&copy.join("crates")), "{marker}");
            assert!(
                inside(&copy.join("target").join("cache").join("ab")),
                "{marker}"
            );
            ensure_outside_repo(&scratch.path().join("beside")).unwrap();
            // A directory named like the marker is not the marker file.
            let other = scratch.path().join("other");
            std::fs::create_dir_all(other.join(marker)).unwrap();
            ensure_outside_repo(&other.join("cache")).unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn links_after_a_missing_directory_still_resolve_to_the_marked_tree() {
        let scratch = TempDir::new("alias");
        let copy = scratch.path().join("copy");
        std::fs::create_dir_all(copy.join("child")).unwrap();
        std::fs::write(copy.join(ROOT_MARKER), b"").unwrap();
        std::os::unix::fs::symlink(copy.join("child"), scratch.path().join("alias")).unwrap();
        assert!(inside(&scratch.path().join("missing/../alias/cache")));
        assert!(inside(&scratch.path().join("missing/../alias/../cache")));
    }

    #[test]
    fn parent_steps_after_a_missing_directory_are_followed() {
        let scratch = TempDir::new("dots");
        let copy = scratch.path().join("copy");
        std::fs::create_dir_all(&copy).unwrap();
        std::fs::write(copy.join(ROOT_MARKER), b"").unwrap();

        // Out of the copy and back to the scratch directory.
        ensure_outside_repo(&scratch.path().join("missing").join("..").join("cache")).unwrap();
        ensure_outside_repo(&copy.join("missing").join("..").join("..").join("cache")).unwrap();
        // From outside into the copy.
        let into = scratch
            .path()
            .join("missing")
            .join("..")
            .join("copy")
            .join("cache");
        assert!(inside(&into));
        assert!(inside(
            &copy.join("missing").join("deeper").join("..").join("..")
        ));
        assert!(inside(&copy.join("missing").join(".").join("cache")));
    }
}
