//! Persistent local storage: a host folder for the title's data with a
//! fixed quota, returned as the root of the storage area.
//!
//! Hito 2 simplification: the title sees the host folder path directly
//! (default `%TEMP%\atole-storage`, or `ATOLE_DATA_DIR` when set) rather than
//! a mounted virtual drive; the folder is created on demand.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::path::{Path, PathBuf};

use super::xasync::{self, AsyncBlock, E_ABORT};
use super::xgameruntime::{
    Guid, HRESULT, Interface, Methods, NOT_SUPPORTED, Object, S_OK, add_ref, missing, put,
    put_string,
};

pub const PROVIDER: Guid = Guid::new(
    0xf4fa_f4d4,
    0x2d04,
    0x4fce,
    [0xb3, 0xe0, 0x47, 0x4a, 0x71, 0x3a, 0x3e, 0x84],
);
pub const IID: Guid = Guid::new(
    0xd294_11df,
    0x0794,
    0x4553,
    [0x8b, 0x27, 0x95, 0xfc, 0x02, 0xd0, 0xf7, 0x5d],
);

/// As the title (2026) asks for it; it calls 0x20 (path) and 0x28
/// (space) with the same arguments.
pub const IID_2026: Guid = Guid::new(
    0x41a4_e10c,
    0x5a7e,
    0x41d9,
    [0x8c, 0x37, 0x37, 0xbd, 0xe6, 0x2a, 0x07, 0xd6],
);

pub static OBJECT: Object = Object::new("persistent local storage", &VTABLE);
pub const INTERFACES: &[Interface] = &[(PROVIDER, IID, &OBJECT), (PROVIDER, IID_2026, &OBJECT)];

const E_FAIL: HRESULT = 0x8000_4005_u32 as i32;

/// Fixed per-title quota used until the manifest's storage size is wired in.
const STORAGE_QUOTA_BYTES: u64 = 4 * 1024 * 1024 * 1024;

type This = *const Object;

/// Host folder backing the title's persistent storage; created on demand.
fn storage_root() -> Option<PathBuf> {
    let root = match crate::logging::env_value("ATOLE_DATA_DIR", "LARP_DATA_DIR") {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => std::env::temp_dir().join("atole-storage"),
    };
    std::fs::create_dir_all(&root).ok()?;
    Some(root)
}

/// Host folder backing `XGameSave` containers; created on demand.
pub(crate) fn saves_root() -> Option<PathBuf> {
    let saves = storage_root()?.join("saves");
    std::fs::create_dir_all(&saves).ok()?;
    Some(saves)
}

/// The path titles get: the storage root with a trailing separator. None
/// (the path calls fail) if the root cannot be prepared.
fn folder() -> Option<String> {
    let mut path = storage_root()?.to_string_lossy().into_owned();
    if !path.ends_with('\\') && !path.ends_with('/') {
        path.push('\\');
    }
    Some(path)
}

extern "system" fn path_size(_: This, out: *mut usize) -> HRESULT {
    match folder() {
        Some(path) => put(out, path.len() + 1),
        None => NOT_SUPPORTED,
    }
}

/// A buffer too small for the path fails with `E_FAIL`, the documented
/// Xbox result (a PC gets `ERROR_INSUFFICIENT_BUFFER`).
extern "system" fn path(_: This, size: usize, buffer: *mut u8, used: *mut usize) -> HRESULT {
    match folder() {
        Some(path) if size <= path.len() => E_FAIL,
        Some(path) => put_string(&path, size, buffer, used),
        None => NOT_SUPPORTED,
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpaceInfo {
    /// Writable now.
    pub available_free: u64,
    /// Left in the quota.
    pub total_free: u64,
    pub used: u64,
    /// The quota.
    pub total: u64,
}

fn used_bytes(dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .map(|e| match e.metadata() {
            Ok(m) if m.is_dir() => used_bytes(&e.path()),
            Ok(m) => m.len(),
            Err(_) => 0,
        })
        .sum()
}

/// What the host disk under `dir` has free (unlimited if unknown).
pub(crate) fn disk_free(dir: &Path) -> u64 {
    use std::os::windows::ffi::OsStrExt;
    let wide: Vec<u16> = dir.as_os_str().encode_wide().chain([0]).collect();
    let mut free = 0;
    let null = std::ptr::null_mut();
    // SAFETY: a NUL-terminated path and a valid output.
    let ok = unsafe {
        windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut free,
            null,
            null,
        )
    };
    if ok != 0 {
        return free;
    }
    u64::MAX
}

fn space() -> SpaceInfo {
    let root = storage_root();
    let used = root.as_deref().map_or(0, used_bytes);
    let free = STORAGE_QUOTA_BYTES.saturating_sub(used);
    let host = root.unwrap_or_else(std::env::temp_dir);
    SpaceInfo {
        // Writable now: the quota's rest, as far as the host disk allows.
        available_free: free.min(disk_free(&host)),
        total_free: free,
        used,
        total: STORAGE_QUOTA_BYTES,
    }
}

extern "system" fn space_info(_: This, out: *mut SpaceInfo) -> HRESULT {
    put(out, space())
}

/// Tells our prompts apart from other calls on the same block.
static PROMPT: u8 = 0;

/// There is nobody to ask: granted when the quota has room, else declined.
extern "system" fn prompt_for_space(_: This, bytes: u64, block: *mut AsyncBlock) -> HRESULT {
    let hr = if bytes <= space().total_free {
        S_OK
    } else {
        E_ABORT
    };
    xasync::finished(block, (&raw const PROMPT).cast(), hr)
}

extern "system" fn prompt_result(_: This, block: *mut AsyncBlock) -> HRESULT {
    let none = std::ptr::null_mut();
    xasync::XAsyncGetResult(block, (&raw const PROMPT).cast(), 0, none, none.cast())
}

static VTABLE: Methods<8> = Methods([
    missing::<0> as *const (),
    add_ref as *const (),
    add_ref as *const (),
    path_size as *const (),        // 0x18
    path as *const (),             // 0x20
    space_info as *const (),       // 0x28
    prompt_for_space as *const (), // 0x30
    prompt_result as *const (),    // 0x38
]);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn storage_object_calls_are_safe() {
        let mut size = 0usize;
        assert_eq!(path_size(std::ptr::null(), &mut size), S_OK);
        assert!(size > 1);

        let mut buffer = vec![0u8; size];
        let mut used = 0usize;
        assert_eq!(
            path(std::ptr::null(), buffer.len(), buffer.as_mut_ptr(), &mut used),
            S_OK
        );
        assert_eq!(used, size);
        assert_eq!(buffer[size - 1], 0);

        let mut info = SpaceInfo {
            available_free: 0,
            total_free: 0,
            used: 0,
            total: 0,
        };
        assert_eq!(space_info(std::ptr::null(), &mut info), S_OK);
        assert_eq!(info.total, STORAGE_QUOTA_BYTES);
        assert!(info.total_free <= info.total);
        assert!(info.available_free <= info.total_free);

        // Small buffers and null outputs fail cleanly.
        assert_eq!(path_size(std::ptr::null(), std::ptr::null_mut()), xasync::E_INVALIDARG);
        assert_eq!(
            path(std::ptr::null(), 2, buffer.as_mut_ptr(), std::ptr::null_mut()),
            E_FAIL
        );
    }
}
