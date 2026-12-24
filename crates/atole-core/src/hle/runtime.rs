//! Process-wide state the HLE implementations need.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};

static MAIN_IMAGE_BASE: AtomicUsize = AtomicUsize::new(0);

/// Records where the title's main image is mapped. The title expects
/// `GetModuleHandle(NULL)` and friends to return this, not our own exe.
pub fn set_main_image(base: usize) {
    MAIN_IMAGE_BASE.store(base, Ordering::Release);
}

pub fn main_image() -> Option<usize> {
    match MAIN_IMAGE_BASE.load(Ordering::Acquire) {
        0 => None,
        base => Some(base),
    }
}

fn image_paths() -> &'static Mutex<Vec<(usize, PathBuf)>> {
    static IMAGE_PATHS: OnceLock<Mutex<Vec<(usize, PathBuf)>>> = OnceLock::new();
    IMAGE_PATHS.get_or_init(|| Mutex::new(Vec::new()))
}

/// Records the file a title image was mapped from.
pub fn set_image_path(base: usize, path: &Path) {
    let path = std::path::absolute(path).unwrap_or_else(|_| path.to_owned());
    let mut paths = image_paths().lock().unwrap_or_else(|e| e.into_inner());
    paths.retain(|(b, _)| *b != base);
    paths.push((base, path));
}

/// Forgets a title image that was unmapped again.
pub fn forget_image(base: usize) {
    let mut paths = image_paths().lock().unwrap_or_else(|e| e.into_inner());
    paths.retain(|(b, _)| *b != base);
}

pub fn image_path(base: usize) -> Option<PathBuf> {
    let paths = image_paths().lock().unwrap_or_else(|e| e.into_inner());
    paths
        .iter()
        .find(|(b, _)| *b == base)
        .map(|(_, p)| p.clone())
}

/// The title image whose original file is called `file` (any case).
pub fn image_named(file: &str) -> Option<usize> {
    let paths = image_paths().lock().unwrap_or_else(|e| e.into_inner());
    paths
        .iter()
        .find(|(_, p)| {
            p.file_name()
                .is_some_and(|n| n.to_string_lossy().eq_ignore_ascii_case(file))
        })
        .map(|(b, _)| *b)
}

/// Maps a title DLL the title loads itself (`LoadLibrary`) and returns its
/// base; `Ok(None)` if `file` is not one of the title's DLLs.
pub type TitleDllLoader = Box<dyn Fn(&str) -> Result<Option<usize>, String> + Send + Sync>;

static TITLE_DLL_LOADER: OnceLock<TitleDllLoader> = OnceLock::new();

/// Set once, by whoever mapped the title; later calls are ignored.
pub fn set_title_dll_loader(loader: TitleDllLoader) {
    let _ = TITLE_DLL_LOADER.set(loader);
}

pub fn load_title_dll(file: &str) -> Result<Option<usize>, String> {
    TITLE_DLL_LOADER.get().map_or(Ok(None), |load| load(file))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hle::test_support::lock_globals;

    #[test]
    fn image_path_roundtrip_and_image_named() {
        let _guard = lock_globals();
        let base = 0x0000_7ff6_1000_2000usize;
        let file = format!("atole-hle-runtime-{}.exe", std::process::id());
        let path = Path::new("synthetic").join(&file);
        set_image_path(base, &path);
        let stored = image_path(base).expect("path should be recorded");
        assert!(stored.is_absolute());
        assert_eq!(
            stored.file_name().and_then(|n| n.to_str()),
            Some(file.as_str())
        );
        assert_eq!(image_named(&file.to_ascii_uppercase()), Some(base));
        forget_image(base);
        assert!(image_path(base).is_none());
        assert_ne!(image_named(&file), Some(base));
    }

    #[test]
    fn main_image_can_be_set_and_read() {
        let _guard = lock_globals();
        let previous = main_image();
        set_main_image(0x0000_0000_1234_5000);
        assert_eq!(main_image(), Some(0x0000_0000_1234_5000));
        set_main_image(0);
        assert_eq!(main_image(), None);
        match previous {
            Some(base) => set_main_image(base),
            None => set_main_image(0),
        }
    }
}
