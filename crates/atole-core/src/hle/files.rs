//! Virtual drives over host folders: titles build paths on console drives
//! (`G:\..`, `T:\..`), which this module rewrites to host folder paths before
//! handing them to the host's own file functions.

#![allow(non_snake_case)]
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::ffi::{c_char, c_void, CStr};
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::sync::{Mutex, MutexGuard, OnceLock};

use windows_sys::Win32::Foundation::{ERROR_PROC_NOT_FOUND, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::GetLogicalDrives;

use super::host;
use super::{HleExport, HleModule};
use crate::logging;

type Handle = *mut c_void;

/// Mounted drives: upper-case letter and host root (UTF-16, no trailing
/// separator except at a drive root, no NUL).
static DRIVES: Mutex<Vec<(u16, Vec<u16>)>> = Mutex::new(Vec::new());

fn drives() -> MutexGuard<'static, Vec<(u16, Vec<u16>)>> {
    DRIVES.lock().unwrap_or_else(|e| e.into_inner())
}

/// Gives the host folder `root` a drive letter (the same one if it already
/// has one): the highest letter neither the host nor another mount uses.
pub fn mount(root: &Path) -> Option<char> {
    let wide = root_wide(root);
    let mut drives = drives();
    if let Some(&(letter, _)) = drives.iter().find(|(_, r)| *r == wide) {
        return char::from_u32(letter.into());
    }
    // SAFETY: GetLogicalDrives takes no arguments and only returns the drive-letter bitmask.
    let host = unsafe { GetLogicalDrives() };
    let letter = (b'D'..=b'Z').rev().find(|&l| {
        host >> (l - b'A') & 1 == 0 && !drives.iter().any(|(m, _)| *m == u16::from(l))
    })?;
    logging::debug(format_args!(
        "stage=files_mount drive={} root_mounted=true",
        char::from(letter)
    ));
    drives.push((letter.into(), wide));
    Some(letter.into())
}

/// Gives the host folder `root` a drive letter the console fixes (titles
/// open their package as `G:\..` and temporary files as `T:\..`). A host
/// drive of that letter is hidden from the title.
pub fn mount_at(letter: char, root: &Path) {
    let letter = letter.to_ascii_uppercase();
    let Some(index) = u32::from(letter)
        .checked_sub(u32::from('A'))
        .filter(|i| *i < 26)
    else {
        return;
    };
    // SAFETY: GetLogicalDrives takes no arguments and only returns the drive-letter bitmask.
    let hides_host_drive = unsafe { GetLogicalDrives() } >> index & 1 != 0;
    logging::debug(format_args!(
        "stage=files_mount_at drive={letter} hides_host_drive={hides_host_drive}"
    ));
    let mut drives = drives();
    drives.retain(|(l, _)| u32::from(*l) != u32::from(letter));
    drives.push((letter as u16, root_wide(root)));
}

/// `root` as UTF-16, absolute, without trailing separators (a drive root
/// keeps its own).
fn root_wide(root: &Path) -> Vec<u16> {
    let root = std::path::absolute(root).unwrap_or_else(|_| root.to_owned());
    let mut wide: Vec<u16> = root.as_os_str().encode_wide().collect();
    let minimum = if wide.starts_with(&VERBATIM) {
        VERBATIM.len() + 3
    } else {
        3
    };
    while wide.len() > minimum && wide.last().is_some_and(|c| SEPARATORS.contains(c)) {
        wide.pop();
    }
    wide
}

const SEPARATORS: [u16; 2] = [b'\\' as u16, b'/' as u16];
const VERBATIM: [u16; 4] = [b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16];

/// Host paths from this length on take the `\\?\` form, which lifts the
/// host's MAX_PATH limit.
const LONG: usize = 248;

/// Maximum NUL scan, in code units for wide paths or bytes for ANSI.
const PATH_CAP: usize = 32_768;

/// Normalize only the virtual tail, never popping part of the mount root.
fn push_tail(out: &mut Vec<u16>, tail: &[u16]) {
    let backslash = u16::from(b'\\');
    let dot = u16::from(b'.');
    let root = out.len();
    for part in tail.split(|c| SEPARATORS.contains(c)) {
        match part {
            [] => {}
            [d] if *d == dot => {}
            [d, e] if [*d, *e] == [dot; 2] => {
                let keep = out[root..]
                    .iter()
                    .rposition(|&c| c == backslash)
                    .unwrap_or(0);
                out.truncate(root + keep);
            }
            _ => {
                if out.last() != Some(&backslash) {
                    out.push(backslash);
                }
                out.extend_from_slice(part);
            }
        }
    }
    // Preserve directory syntax, including the existing bare drive mapping.
    if (tail.is_empty() || tail.last().is_some_and(|c| SEPARATORS.contains(c)))
        && out.last() != Some(&backslash)
    {
        out.push(backslash);
    }
}

/// The host path, NUL-terminated, for `path` (without its NUL) if it is on
/// a virtual drive.
pub fn translate(path: &[u16]) -> Option<Vec<u16>> {
    let (prefix, rest) = match path.strip_prefix(&VERBATIM[..]) {
        Some(rest) => (&VERBATIM[..], rest),
        None => (&[][..], path),
    };
    let &[letter, colon, ..] = rest else {
        return None;
    };
    if colon != u16::from(b':') {
        return None;
    }
    let letter = u8::try_from(letter).ok().filter(u8::is_ascii_alphabetic)?;
    let letter = u16::from(letter.to_ascii_uppercase());
    let drives = drives();
    let (_, root) = drives.iter().find(|(l, _)| *l == letter)?;
    Some(mounted_path(prefix, root, &rest[2..]))
}

fn mounted_path(prefix: &[u16], root: &[u16], tail: &[u16]) -> Vec<u16> {
    let join = !root.last().is_some_and(|c| SEPARATORS.contains(c))
        && !tail.first().is_some_and(|c| SEPARATORS.contains(c));
    let verbatim = !prefix.is_empty() || root.len() + usize::from(join) + tail.len() >= LONG;
    let mut out = Vec::with_capacity(root.len() + tail.len() + 10);
    if !verbatim || root.starts_with(&VERBATIM) {
        out.extend_from_slice(root);
    } else {
        out.extend_from_slice(&VERBATIM);
        if let Some(unc) = root.strip_prefix(&[u16::from(b'\\'); 2][..]) {
            out.extend("UNC\\".encode_utf16());
            out.extend_from_slice(unc);
        } else {
            out.extend_from_slice(root);
        }
    }
    push_tail(&mut out, tail);
    out.push(0);
    out
}

/// A title's wide path: the host path when it is on a virtual drive, else
/// the title's own pointer.
struct Wide(*const u16, Option<Vec<u16>>);

impl Wide {
    fn ptr(&self) -> *const u16 {
        self.1.as_ref().map_or(self.0, |p| p.as_ptr())
    }
}

fn wide(path: *const u16) -> Wide {
    if path.is_null() {
        return Wide(path, None);
    }
    // SAFETY: the title passes a NUL-terminated wide path; scan up to PATH_CAP code units and stop at its terminator.
    let path_slice = unsafe {
        let len = (0..PATH_CAP).take_while(|&i| *path.add(i) != 0).count();
        if len == PATH_CAP {
            return Wide(path, None);
        }
        std::slice::from_raw_parts(path, len)
    };
    let host = translate(path_slice);
    Wide(path, host)
}

const CP_ACP: u32 = 0;

/// A narrow path (ANSI code page, as the host decodes it) on a virtual
/// drive, as a wide host path.
fn narrow(path: *const c_char) -> Option<Vec<u16>> {
    if path.is_null() {
        return None;
    }
    // SAFETY: the title passes a NUL-terminated narrow path; scan up to PATH_CAP bytes and stop at its terminator.
    let bytes = unsafe {
        let len = (0..PATH_CAP).take_while(|&i| *path.add(i) != 0).count();
        if len == PATH_CAP {
            return None;
        }
        std::slice::from_raw_parts(path.cast::<u8>(), len)
    };
    // The drive part is ASCII in every code page; decode only candidates.
    match bytes.strip_prefix(br"\\?\").unwrap_or(bytes) {
        [letter, b':', ..] if letter.is_ascii_alphabetic() => {}
        _ => return None,
    }
    let wide_path = multi_byte_to_wide(bytes)?;
    translate(&wide_path)
}

type MultiByteToWideCharFn =
    unsafe extern "system" fn(u32, u32, *const u8, i32, *mut u16, i32) -> i32;

fn multi_byte_to_wide(bytes: &[u8]) -> Option<Vec<u16>> {
    static ADDRESS: OnceLock<Option<usize>> = OnceLock::new();
    let address =
        *ADDRESS.get_or_init(|| host::host_function("kernel32.dll", "MultiByteToWideChar"));
    let Some(address) = address else {
        log_missing_host("kernel32.dll", "MultiByteToWideChar");
        return None;
    };
    let convert: MultiByteToWideCharFn = {
        // SAFETY: kernel32!MultiByteToWideChar has this documented signature and the address came from GetProcAddress on a live System32 module.
        unsafe { std::mem::transmute::<usize, MultiByteToWideCharFn>(address) }
    };
    let len = i32::try_from(bytes.len()).ok()?;
    // SAFETY: `bytes` is a valid slice; a null destination with zero capacity queries the required UTF-16 count.
    let needed = unsafe { convert(CP_ACP, 0, bytes.as_ptr(), len, std::ptr::null_mut(), 0) };
    if needed <= 0 {
        return None;
    }
    let mut wide_path = vec![0u16; usize::try_from(needed).ok()?];
    // SAFETY: `wide_path` has room for `needed` UTF-16 units and `bytes` is valid for `len` bytes.
    let written = unsafe {
        convert(
            CP_ACP,
            0,
            bytes.as_ptr(),
            len,
            wide_path.as_mut_ptr(),
            needed,
        )
    };
    if written != needed {
        return None;
    }
    Some(wide_path)
}

/// An ASCII mode string (`"rb"`, `"w"`) for a wide CRT call.
#[allow(dead_code)]
fn widen(mode: *const c_char) -> Vec<u16> {
    if mode.is_null() {
        return vec![0];
    }
    // SAFETY: a non-null mode is a NUL-terminated C string from the title.
    let bytes = unsafe { CStr::from_ptr(mode) }.to_bytes();
    bytes.iter().map(|&b| u16::from(b)).chain([0]).collect()
}

fn log_missing_host(dll: &str, symbol: &str) {
    static MISSING: OnceLock<Mutex<Vec<String>>> = OnceLock::new();
    let key = format!("{}!{symbol}", dll.to_ascii_lowercase());
    let seen = MISSING.get_or_init(|| Mutex::new(Vec::new()));
    let mut list = seen.lock().unwrap_or_else(|e| e.into_inner());
    if !list.iter().any(|entry| entry == &key) {
        logging::warn(format_args!(
            "stage=files_host_missing dll={} symbol={symbol}",
            dll.to_ascii_lowercase()
        ));
        list.push(key);
    }
}

fn missing_handle(dll: &str, symbol: &str) -> Handle {
    log_missing_host(dll, symbol);
    host::set_last_error(ERROR_PROC_NOT_FOUND);
    INVALID_HANDLE_VALUE
}

fn missing_bool(dll: &str, symbol: &str) -> i32 {
    log_missing_host(dll, symbol);
    host::set_last_error(ERROR_PROC_NOT_FOUND);
    0
}

fn missing_attrs(dll: &str, symbol: &str) -> u32 {
    log_missing_host(dll, symbol);
    host::set_last_error(ERROR_PROC_NOT_FOUND);
    u32::MAX
}

fn missing_crt(dll: &str, symbol: &str) -> i32 {
    log_missing_host(dll, symbol);
    host::set_last_error(ERROR_PROC_NOT_FOUND);
    -1
}

macro_rules! host_fn {
    ($dll:literal, $name:literal: $ty:ty) => {{
        static ADDRESS: OnceLock<Option<usize>> = OnceLock::new();
        let address = *ADDRESS.get_or_init(|| host::host_function($dll, $name));
        match address {
            Some(address) => {
                // SAFETY: the host exports `$name` from `$dll` with this exact signature; the address came from GetProcAddress on a live System32 module.
                Some(unsafe { std::mem::transmute::<usize, $ty>(address) })
            }
            None => None,
        }
    }};
}

pub extern "system" fn CreateFileW(
    path: *const u16,
    access: u32,
    share: u32,
    security: *const c_void,
    disposition: u32,
    flags: u32,
    template: Handle,
) -> Handle {
    let p = wide(path);
    let Some(f) = host_fn!("kernel32.dll", "CreateFileW": extern "system" fn(*const u16, u32, u32, *const c_void, u32, u32, Handle) -> Handle)
    else {
        return missing_handle("kernel32.dll", "CreateFileW");
    };
    f(
        p.ptr(),
        access,
        share,
        security,
        disposition,
        flags,
        template,
    )
}

pub extern "system" fn CreateFileA(
    path: *const c_char,
    access: u32,
    share: u32,
    security: *const c_void,
    disposition: u32,
    flags: u32,
    template: Handle,
) -> Handle {
    match narrow(path) {
        Some(p) => {
            let Some(f) = host_fn!("kernel32.dll", "CreateFileW": extern "system" fn(*const u16, u32, u32, *const c_void, u32, u32, Handle) -> Handle)
            else {
                return missing_handle("kernel32.dll", "CreateFileW");
            };
            f(
                p.as_ptr(),
                access,
                share,
                security,
                disposition,
                flags,
                template,
            )
        }
        None => {
            let Some(f) = host_fn!("kernel32.dll", "CreateFileA": extern "system" fn(*const c_char, u32, u32, *const c_void, u32, u32, Handle) -> Handle)
            else {
                return missing_handle("kernel32.dll", "CreateFileA");
            };
            f(path, access, share, security, disposition, flags, template)
        }
    }
}

/// Used by Bink.
pub extern "system" fn CreateFile2(
    path: *const u16,
    access: u32,
    share: u32,
    disposition: u32,
    params: *const c_void,
) -> Handle {
    let p = wide(path);
    let Some(f) = host_fn!("kernel32.dll", "CreateFile2": extern "system" fn(*const u16, u32, u32, u32, *const c_void) -> Handle)
    else {
        return missing_handle("kernel32.dll", "CreateFile2");
    };
    f(p.ptr(), access, share, disposition, params)
}

pub extern "system" fn DeleteFileA(path: *const c_char) -> i32 {
    match narrow(path) {
        Some(p) => {
            let Some(f) =
                host_fn!("kernel32.dll", "DeleteFileW": extern "system" fn(*const u16) -> i32)
            else {
                return missing_bool("kernel32.dll", "DeleteFileW");
            };
            f(p.as_ptr())
        }
        None => {
            let Some(f) =
                host_fn!("kernel32.dll", "DeleteFileA": extern "system" fn(*const c_char) -> i32)
            else {
                return missing_bool("kernel32.dll", "DeleteFileA");
            };
            f(path)
        }
    }
}

pub extern "system" fn DeleteFileW(path: *const u16) -> i32 {
    let p = wide(path);
    let Some(f) = host_fn!("kernel32.dll", "DeleteFileW": extern "system" fn(*const u16) -> i32)
    else {
        return missing_bool("kernel32.dll", "DeleteFileW");
    };
    f(p.ptr())
}

pub extern "system" fn RemoveDirectoryW(path: *const u16) -> i32 {
    let p = wide(path);
    let Some(f) =
        host_fn!("kernel32.dll", "RemoveDirectoryW": extern "system" fn(*const u16) -> i32)
    else {
        return missing_bool("kernel32.dll", "RemoveDirectoryW");
    };
    f(p.ptr())
}

pub extern "system" fn SetFileAttributesW(path: *const u16, attributes: u32) -> i32 {
    let p = wide(path);
    let Some(f) =
        host_fn!("kernel32.dll", "SetFileAttributesW": extern "system" fn(*const u16, u32) -> i32)
    else {
        return missing_bool("kernel32.dll", "SetFileAttributesW");
    };
    f(p.ptr(), attributes)
}

pub extern "system" fn GetFileAttributesA(path: *const c_char) -> u32 {
    match narrow(path) {
        Some(p) => {
            let Some(f) = host_fn!("kernel32.dll", "GetFileAttributesW": extern "system" fn(*const u16) -> u32)
            else {
                return missing_attrs("kernel32.dll", "GetFileAttributesW");
            };
            f(p.as_ptr())
        }
        None => {
            let Some(f) = host_fn!("kernel32.dll", "GetFileAttributesA": extern "system" fn(*const c_char) -> u32)
            else {
                return missing_attrs("kernel32.dll", "GetFileAttributesA");
            };
            f(path)
        }
    }
}

pub extern "system" fn GetFileAttributesW(path: *const u16) -> u32 {
    let p = wide(path);
    let Some(f) =
        host_fn!("kernel32.dll", "GetFileAttributesW": extern "system" fn(*const u16) -> u32)
    else {
        return missing_attrs("kernel32.dll", "GetFileAttributesW");
    };
    f(p.ptr())
}

pub extern "system" fn CreateDirectoryW(path: *const u16, security: *const c_void) -> i32 {
    let p = wide(path);
    let Some(f) = host_fn!("kernel32.dll", "CreateDirectoryW": extern "system" fn(*const u16, *const c_void) -> i32)
    else {
        return missing_bool("kernel32.dll", "CreateDirectoryW");
    };
    f(p.ptr(), security)
}

pub extern "system" fn GetFileAttributesExW(
    path: *const u16,
    level: i32,
    info: *mut c_void,
) -> i32 {
    let p = wide(path);
    let Some(f) = host_fn!("kernel32.dll", "GetFileAttributesExW": extern "system" fn(*const u16, i32, *mut c_void) -> i32)
    else {
        return missing_bool("kernel32.dll", "GetFileAttributesExW");
    };
    f(p.ptr(), level, info)
}

pub extern "system" fn GetDiskFreeSpaceExW(
    path: *const u16,
    available: *mut u64,
    total: *mut u64,
    free: *mut u64,
) -> i32 {
    let p = wide(path);
    let Some(f) = host_fn!("kernel32.dll", "GetDiskFreeSpaceExW": extern "system" fn(*const u16, *mut u64, *mut u64, *mut u64) -> i32)
    else {
        return missing_bool("kernel32.dll", "GetDiskFreeSpaceExW");
    };
    f(p.ptr(), available, total, free)
}

/// Wants a volume root: a virtual drive answers for the host volume its
/// folder is on.
pub extern "system" fn GetDiskFreeSpaceW(
    root: *const u16,
    sectors_per_cluster: *mut u32,
    bytes_per_sector: *mut u32,
    free_clusters: *mut u32,
    clusters: *mut u32,
) -> i32 {
    let mut p = wide(root);
    if let Some(host_path) = &mut p.1 {
        if host_path.len() >= 3 {
            let letter = host_path[0];
            let colon = host_path[1];
            let sep = host_path[2];
            if colon == u16::from(b':') && SEPARATORS.contains(&sep) {
                *host_path = vec![letter, colon, sep, 0];
            }
        }
    }
    let Some(f) = host_fn!("kernel32.dll", "GetDiskFreeSpaceW": extern "system" fn(*const u16, *mut u32, *mut u32, *mut u32, *mut u32) -> i32)
    else {
        return missing_bool("kernel32.dll", "GetDiskFreeSpaceW");
    };
    f(
        p.ptr(),
        sectors_per_cluster,
        bytes_per_sector,
        free_clusters,
        clusters,
    )
}

pub extern "system" fn FindFirstFileW(path: *const u16, data: *mut c_void) -> Handle {
    let p = wide(path);
    let Some(f) = host_fn!("kernel32.dll", "FindFirstFileW": extern "system" fn(*const u16, *mut c_void) -> Handle)
    else {
        return missing_handle("kernel32.dll", "FindFirstFileW");
    };
    f(p.ptr(), data)
}

pub extern "system" fn FindFirstFileExW(
    path: *const u16,
    level: i32,
    data: *mut c_void,
    search: i32,
    filter: *mut c_void,
    flags: u32,
) -> Handle {
    let p = wide(path);
    let Some(f) = host_fn!("kernel32.dll", "FindFirstFileExW": extern "system" fn(*const u16, i32, *mut c_void, i32, *mut c_void, u32) -> Handle)
    else {
        return missing_handle("kernel32.dll", "FindFirstFileExW");
    };
    f(p.ptr(), level, data, search, filter, flags)
}

pub extern "system" fn MoveFileExW(from: *const u16, to: *const u16, flags: u32) -> i32 {
    let (from, to) = (wide(from), wide(to));
    let Some(f) = host_fn!("kernel32.dll", "MoveFileExW": extern "system" fn(*const u16, *const u16, u32) -> i32)
    else {
        return missing_bool("kernel32.dll", "MoveFileExW");
    };
    f(from.ptr(), to.ptr(), flags)
}

pub extern "system" fn SetCurrentDirectoryA(path: *const c_char) -> i32 {
    match narrow(path) {
        Some(p) => {
            let Some(f) = host_fn!("kernel32.dll", "SetCurrentDirectoryW": extern "system" fn(*const u16) -> i32)
            else {
                return missing_bool("kernel32.dll", "SetCurrentDirectoryW");
            };
            f(p.as_ptr())
        }
        None => {
            let Some(f) = host_fn!("kernel32.dll", "SetCurrentDirectoryA": extern "system" fn(*const c_char) -> i32)
            else {
                return missing_bool("kernel32.dll", "SetCurrentDirectoryA");
            };
            f(path)
        }
    }
}

// The C runtime (ucrtbase exports behind the API set).

pub extern "C" fn _wstat64(path: *const u16, stat: *mut c_void) -> i32 {
    let p = wide(path);
    let Some(f) =
        host_fn!("ucrtbase.dll", "_wstat64": extern "C" fn(*const u16, *mut c_void) -> i32)
    else {
        return missing_crt("ucrtbase.dll", "_wstat64");
    };
    f(p.ptr(), stat)
}

pub extern "C" fn remove(path: *const c_char) -> i32 {
    match narrow(path) {
        Some(p) => {
            let Some(f) = host_fn!("ucrtbase.dll", "_wremove": extern "C" fn(*const u16) -> i32)
            else {
                return missing_crt("ucrtbase.dll", "_wremove");
            };
            f(p.as_ptr())
        }
        None => {
            let Some(f) = host_fn!("ucrtbase.dll", "remove": extern "C" fn(*const c_char) -> i32)
            else {
                return missing_crt("ucrtbase.dll", "remove");
            };
            f(path)
        }
    }
}

macro_rules! export {
    ($f:ident) => {
        HleExport {
            name: stringify!($f),
            address: $f as *const () as usize,
        }
    };
}

pub(crate) fn module() -> HleModule {
    HleModule {
        name: "files",
        dlls: &[
            "kernel32.dll",
            "kernelbase.dll",
            "api-ms-win-core-file-*",
            "api-ms-win-crt-filesystem-*",
        ],
        exports: vec![
            export!(CreateFileW),
            export!(CreateFileA),
            export!(CreateFile2),
            export!(DeleteFileA),
            export!(DeleteFileW),
            export!(RemoveDirectoryW),
            export!(SetFileAttributesW),
            export!(GetFileAttributesA),
            export!(GetFileAttributesW),
            export!(CreateDirectoryW),
            export!(GetFileAttributesExW),
            export!(GetDiskFreeSpaceExW),
            export!(GetDiskFreeSpaceW),
            export!(FindFirstFileW),
            export!(FindFirstFileExW),
            export!(MoveFileExW),
            export!(SetCurrentDirectoryA),
            export!(remove),
            export!(_wstat64),
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hle::test_support::lock_globals;

    fn utf16(text: &str) -> Vec<u16> {
        text.encode_utf16().collect()
    }

    fn temp_root(tag: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("atole-files-{tag}-{}", std::process::id()))
    }

    fn remove_drive(letter: char) {
        drives().retain(|(l, _)| *l != letter.to_ascii_uppercase() as u16);
    }

    #[test]
    fn mounted_drive_translates_paths_and_unmounted_passes_through() {
        let _guard = lock_globals();
        let root = temp_root("translate");
        let root_w = root_wide(&root);
        remove_drive('G');
        remove_drive('Q');
        mount_at('g', &root);

        let mut expected = root_w.clone();
        expected.extend(r"\foo\bar".encode_utf16());
        expected.push(0);
        assert_eq!(translate(&utf16(r"G:\foo\bar")), Some(expected));

        let mut expected = root_w.clone();
        expected.extend(r"\foo".encode_utf16());
        expected.push(0);
        assert_eq!(translate(&utf16("g:/foo")), Some(expected.clone()));

        let mut expected_name = root_w.clone();
        expected_name.extend(r"\norm\name".encode_utf16());
        expected_name.push(0);
        assert_eq!(
            translate(&utf16(r"G:\a\..\norm\.\name")),
            Some(expected_name)
        );

        let mut expected_escape = root_w.clone();
        expected_escape.extend(r"\escape".encode_utf16());
        expected_escape.push(0);
        assert_eq!(translate(&utf16(r"G:\..\..\escape")), Some(expected_escape));

        let mut expected_verbatim = utf16(r"\\?\");
        expected_verbatim.extend_from_slice(&root_w);
        expected_verbatim.extend(r"\foo".encode_utf16());
        expected_verbatim.push(0);
        assert_eq!(translate(&utf16(r"\\?\G:\foo")), Some(expected_verbatim));

        assert_eq!(translate(&utf16(r"Q:\foo")), None);
        assert_eq!(translate(&utf16(r"notadrive:\foo")), None);
        assert_eq!(translate(&utf16(r"\foo\bar")), None);

        let narrow_path = c"g:\\foo";
        assert_eq!(narrow(narrow_path.as_ptr()), Some(expected));

        remove_drive('G');
        remove_drive('Q');
    }

    #[test]
    fn mount_picks_a_free_letter_and_is_stable() {
        let _guard = lock_globals();
        let root = temp_root("mount");
        let letter = mount(&root).expect("a free drive letter");
        assert!(('D'..='Z').contains(&letter));
        assert_eq!(mount(&root), Some(letter));

        let mut path = String::new();
        path.push(letter);
        path.push_str(":\\x");
        let mut expected = root_wide(&root);
        expected.extend(r"\x".encode_utf16());
        expected.push(0);
        assert_eq!(translate(&utf16(&path)), Some(expected));
        remove_drive(letter);
    }

    #[test]
    fn missing_host_function_fails_cleanly() {
        assert!(
            super::host::host_function("kernel32.dll", "AtoleMissingFileExportForTest").is_none()
        );
        assert_eq!(
            missing_bool("kernel32.dll", "AtoleMissingFileExportForTest"),
            0
        );
        assert_eq!(
            missing_handle("kernel32.dll", "AtoleMissingFileExportForTest"),
            INVALID_HANDLE_VALUE
        );
    }
}
