//! `kernel32.dll` / `kernelbase.dll` / API-set overrides for title images.
//!
//! Only the differences from the host live here; everything else passes
//! through to the host (see [`HostPolicy`]).

#![allow(non_snake_case)]
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::collections::HashMap;
use std::ffi::{c_void, CStr, CString};
use std::ptr::null_mut;
use std::sync::{Mutex, OnceLock};

use windows_sys::Win32::Foundation::{
    ERROR_INSUFFICIENT_BUFFER, ERROR_MOD_NOT_FOUND, ERROR_PROC_NOT_FOUND,
};
use windows_sys::Win32::System::LibraryLoader::LOAD_LIBRARY_SEARCH_SYSTEM32;

use super::host::{self, HostPolicy};
use super::registry;
use super::runtime;
use super::{HleExport, HleModule};
use crate::logging;

const LOAD_WITH_ALTERED_SEARCH_PATH: u32 = 0x8;
/// Host search-path flags replaced by `LOAD_LIBRARY_SEARCH_SYSTEM32`.
const LOAD_LIBRARY_SEARCH_FLAGS_MASK: u32 = 0x1f00;

/// Console-only DLLs that should load as pseudo modules even when they have
/// no exports of their own yet.
const KNOWN_CONSOLE_DLLS: &[&str] = &[
    "xgameruntime.dll",
    "xmem.dll",
    "d3d12_xs.dll",
    "xg_xs.dll",
    "xapu.dll",
    "chad.dll",
    "acphal.dll",
    "xcrdapi.dll",
    "gameinput.dll",
    "xgamecallableui.dll",
];

#[derive(Default)]
struct PseudoHandles {
    by_name: HashMap<String, usize>,
    by_handle: HashMap<usize, String>,
}

fn pseudo_handles() -> &'static Mutex<PseudoHandles> {
    static HANDLES: OnceLock<Mutex<PseudoHandles>> = OnceLock::new();
    HANDLES.get_or_init(|| Mutex::new(PseudoHandles::default()))
}

/// Stable unique pseudo handle for a console DLL, keyed by lower-case name.
fn pseudo_handle(file: &str) -> *mut c_void {
    let key = file.to_ascii_lowercase();
    let mut handles = pseudo_handles().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(&handle) = handles.by_name.get(&key) {
        return handle as *mut c_void;
    }
    let leaked: &'static str = Box::leak(key.clone().into_boxed_str());
    let handle = leaked.as_ptr() as usize;
    handles.by_name.insert(key.clone(), handle);
    handles.by_handle.insert(handle, key);
    handle as *mut c_void
}

fn pseudo_name(handle: *mut c_void) -> Option<String> {
    if handle.is_null() {
        return None;
    }
    let handles = pseudo_handles().lock().unwrap_or_else(|e| e.into_inner());
    handles.by_handle.get(&(handle as usize)).cloned()
}

fn normalize_dll_name(path: &str) -> Option<String> {
    let trimmed = path.trim();
    let file = trimmed.rsplit(['\\', '/']).next().unwrap_or(trimmed);
    if file.is_empty() {
        return None;
    }
    if file.contains('.') {
        Some(file.to_owned())
    } else {
        Some(format!("{file}.dll"))
    }
}

fn console_served(file: &str) -> bool {
    registry::serves(file)
        || KNOWN_CONSOLE_DLLS
            .iter()
            .any(|dll| file.eq_ignore_ascii_case(dll))
}

fn wide_to_string(ptr: *const u16) -> String {
    let mut len = 0usize;
    // SAFETY: the title passes a NUL-terminated wide string and we stop at its terminator.
    unsafe {
        while *ptr.add(len) != 0 {
            len += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len))
    }
}

fn narrow_to_string(ptr: *const u8) -> String {
    // SAFETY: the title passes a NUL-terminated ANSI string.
    let text = unsafe { CStr::from_ptr(ptr.cast()) };
    text.to_string_lossy().into_owned()
}

fn symbol_name(name: *const u8) -> Option<String> {
    if name.is_null() {
        return None;
    }
    let raw = name as usize;
    if raw < 0x1_0000 {
        return Some(format!("#{raw}"));
    }
    Some(narrow_to_string(name))
}

/// Copies with `GetModuleFileName`'s contract: NUL-terminate, and when the
/// text does not fit report `ERROR_INSUFFICIENT_BUFFER` and the buffer size.
fn copy_truncated<T: Copy + Default>(text: &[T], out: &mut [T]) -> u32 {
    let Some(room) = out.len().checked_sub(1) else {
        host::set_last_error(ERROR_INSUFFICIENT_BUFFER);
        return 0;
    };
    let n = text.len().min(room);
    out[..n].copy_from_slice(&text[..n]);
    out[n] = T::default();
    if n < text.len() {
        host::set_last_error(ERROR_INSUFFICIENT_BUFFER);
        return out.len() as u32;
    }
    n as u32
}

fn log_host_dll_loaded(file: &str) {
    static LOADED: OnceLock<Mutex<Vec<String>>> = OnceLock::new();
    let loaded = LOADED.get_or_init(|| Mutex::new(Vec::new()));
    let mut list = loaded.lock().unwrap_or_else(|e| e.into_inner());
    if list.len() >= 64 {
        return;
    }
    let lower = file.to_ascii_lowercase();
    if !list.iter().any(|dll| dll == &lower) {
        logging::debug(format_args!("stage=host_dll_loaded dll={lower}"));
        list.push(lower);
    }
}

fn host_load_system32(file: &str, flags: u32, is_wide: bool) -> *mut c_void {
    let safe_flags = (flags & !(LOAD_WITH_ALTERED_SEARCH_PATH | LOAD_LIBRARY_SEARCH_FLAGS_MASK))
        | LOAD_LIBRARY_SEARCH_SYSTEM32;
    if is_wide {
        let wide_name = host::wide_null(file);
        host::host_load_library_ex_w(wide_name.as_ptr(), null_mut(), safe_flags)
    } else {
        match CString::new(file) {
            Ok(c_name) => {
                host::host_load_library_ex_a(c_name.as_ptr().cast(), null_mut(), safe_flags)
            }
            Err(_) => {
                host::set_last_error(ERROR_MOD_NOT_FOUND);
                null_mut()
            }
        }
    }
}

fn warn_missing_export(dll: &str, symbol: &str) {
    static MISSING: OnceLock<Mutex<Vec<String>>> = OnceLock::new();
    let key = format!("{}!{symbol}", dll.to_ascii_lowercase());
    let seen = MISSING.get_or_init(|| Mutex::new(Vec::new()));
    let mut list = seen.lock().unwrap_or_else(|e| e.into_inner());
    if !list.iter().any(|entry| entry == &key) {
        logging::warn(format_args!(
            "stage=unimplemented_hle_export dll={} symbol={symbol}",
            dll.to_ascii_lowercase()
        ));
        list.push(key);
    }
}

/// `GetModuleHandleW(NULL)` must return the title's image, not our exe;
/// title images and console modules are found by name.
pub extern "system" fn GetModuleHandleW(name: *const u16) -> *mut c_void {
    if name.is_null() {
        return runtime::main_image().unwrap_or(0) as *mut c_void;
    }
    let text = wide_to_string(name);
    let Some(file) = normalize_dll_name(&text) else {
        host::set_last_error(ERROR_MOD_NOT_FOUND);
        return null_mut();
    };
    if let Some(base) = runtime::image_named(&file) {
        return base as *mut c_void;
    }
    if HostPolicy::default().allows(&file) {
        return host::host_get_module_handle_w(name);
    }
    if console_served(&file) {
        return pseudo_handle(&file);
    }
    host::set_last_error(ERROR_MOD_NOT_FOUND);
    null_mut()
}

/// See [`GetModuleHandleW`].
pub extern "system" fn GetModuleHandleA(name: *const u8) -> *mut c_void {
    if name.is_null() {
        return runtime::main_image().unwrap_or(0) as *mut c_void;
    }
    let text = narrow_to_string(name);
    let Some(file) = normalize_dll_name(&text) else {
        host::set_last_error(ERROR_MOD_NOT_FOUND);
        return null_mut();
    };
    if let Some(base) = runtime::image_named(&file) {
        return base as *mut c_void;
    }
    if HostPolicy::default().allows(&file) {
        return host::host_get_module_handle_a(name);
    }
    if console_served(&file) {
        return pseudo_handle(&file);
    }
    host::set_last_error(ERROR_MOD_NOT_FOUND);
    null_mut()
}

/// A title image's path is its original file, not our cache copy; `NULL`
/// means the title's exe.
pub extern "system" fn GetModuleFileNameW(module: *mut c_void, out: *mut u16, size: u32) -> u32 {
    if out.is_null() || size == 0 {
        host::set_last_error(ERROR_INSUFFICIENT_BUFFER);
        return 0;
    }
    if pseudo_name(module).is_some() {
        host::set_last_error(ERROR_MOD_NOT_FOUND);
        return 0;
    }
    let base = if module.is_null() {
        runtime::main_image()
    } else {
        Some(module as usize)
    };
    if let Some(path) = base.and_then(runtime::image_path) {
        let wide: Vec<u16> = path.to_string_lossy().encode_utf16().collect();
        // SAFETY: `out` is checked non-null and `size > 0`, so the slice covers the caller's buffer.
        let buffer = unsafe { std::slice::from_raw_parts_mut(out, size as usize) };
        return copy_truncated(&wide, buffer);
    }
    host::host_get_module_file_name_w(module, out, size)
}

/// See [`GetModuleFileNameW`].
pub extern "system" fn GetModuleFileNameA(module: *mut c_void, out: *mut u8, size: u32) -> u32 {
    if out.is_null() || size == 0 {
        host::set_last_error(ERROR_INSUFFICIENT_BUFFER);
        return 0;
    }
    if pseudo_name(module).is_some() {
        host::set_last_error(ERROR_MOD_NOT_FOUND);
        return 0;
    }
    let base = if module.is_null() {
        runtime::main_image()
    } else {
        Some(module as usize)
    };
    if let Some(path) = base.and_then(runtime::image_path) {
        let text = path.to_string_lossy();
        // SAFETY: `out` is checked non-null and `size > 0`, so the slice covers the caller's buffer.
        let buffer = unsafe { std::slice::from_raw_parts_mut(out, size as usize) };
        return copy_truncated(text.as_bytes(), buffer);
    }
    host::host_get_module_file_name_a(module, out, size)
}

fn load_library(text: &str, flags: u32, is_wide: bool) -> *mut c_void {
    let Some(file) = normalize_dll_name(text) else {
        host::set_last_error(ERROR_MOD_NOT_FOUND);
        return null_mut();
    };
    match runtime::load_title_dll(&file) {
        Ok(Some(base)) => return base as *mut c_void,
        Ok(None) => {}
        Err(error) => {
            logging::error(format_args!(
                "stage=title_dll_error dll={file} detail=\"{error}\""
            ));
            host::set_last_error(ERROR_MOD_NOT_FOUND);
            return null_mut();
        }
    }
    if let Some(base) = runtime::image_named(&file) {
        return base as *mut c_void;
    }
    let allowed = HostPolicy::default().allows(&file);
    if !allowed && console_served(&file) {
        logging::debug(format_args!("stage=pseudo_module_loaded dll={file}"));
        return pseudo_handle(&file);
    }
    let loaded = host_load_system32(&file, flags, is_wide);
    if !loaded.is_null() {
        log_host_dll_loaded(&file);
    }
    loaded
}

/// Console DLLs load as pseudo modules; host DLLs pass through to System32.
pub extern "system" fn LoadLibraryExW(
    name: *const u16,
    _file: *mut c_void,
    flags: u32,
) -> *mut c_void {
    if name.is_null() {
        host::set_last_error(ERROR_MOD_NOT_FOUND);
        return null_mut();
    }
    let text = wide_to_string(name);
    load_library(&text, flags, true)
}

/// See [`LoadLibraryExW`].
pub extern "system" fn LoadLibraryExA(
    name: *const u8,
    _file: *mut c_void,
    flags: u32,
) -> *mut c_void {
    if name.is_null() {
        host::set_last_error(ERROR_MOD_NOT_FOUND);
        return null_mut();
    }
    let text = narrow_to_string(name);
    load_library(&text, flags, false)
}

pub extern "system" fn LoadLibraryW(name: *const u16) -> *mut c_void {
    LoadLibraryExW(name, null_mut(), 0)
}

pub extern "system" fn LoadLibraryA(name: *const u8) -> *mut c_void {
    LoadLibraryExA(name, null_mut(), 0)
}

fn lookup_title_export(base: usize, symbol: &str) -> Option<usize> {
    let path = runtime::image_path(base)?;
    let file = path.file_name()?.to_str()?;
    registry::lookup(file, symbol)
}

/// Looks up our implementations behind a pseudo handle; real modules are
/// checked for an HLE override first and then go to the host.
pub extern "system" fn GetProcAddress(module: *mut c_void, name: *const u8) -> *mut c_void {
    let Some(symbol) = symbol_name(name) else {
        host::set_last_error(ERROR_PROC_NOT_FOUND);
        return null_mut();
    };
    if module.is_null() {
        let Some(base) = runtime::main_image() else {
            host::set_last_error(ERROR_PROC_NOT_FOUND);
            return null_mut();
        };
        if let Some(address) = lookup_title_export(base, &symbol) {
            return address as *mut c_void;
        }
        return host::host_get_proc_address(base as *mut c_void, name)
            .map_or(null_mut(), |f| f as *const () as *mut c_void);
    }
    if let Some(dll) = pseudo_name(module) {
        if let Some(address) = registry::lookup(&dll, &symbol) {
            return address as *mut c_void;
        }
        warn_missing_export(&dll, &symbol);
        host::set_last_error(ERROR_PROC_NOT_FOUND);
        return null_mut();
    }
    if runtime::image_path(module as usize).is_some() {
        if let Some(address) = lookup_title_export(module as usize, &symbol) {
            return address as *mut c_void;
        }
        return host::host_get_proc_address(module, name)
            .map_or(null_mut(), |f| f as *const () as *mut c_void);
    }
    let Some(file) = host::module_basename(module) else {
        host::set_last_error(ERROR_MOD_NOT_FOUND);
        return null_mut();
    };
    if let Some(address) = registry::lookup(&file, &symbol) {
        return address as *mut c_void;
    }
    host::host_get_proc_address(module, name).map_or(null_mut(), |f| f as *const () as *mut c_void)
}

/// Pseudo modules and title images stay loaded; real modules are released on
/// the host.
pub extern "system" fn FreeLibrary(module: *mut c_void) -> i32 {
    if module.is_null() {
        return 0;
    }
    if pseudo_name(module).is_some() || runtime::image_path(module as usize).is_some() {
        return 1;
    }
    if host::module_basename(module).is_none() {
        host::set_last_error(ERROR_MOD_NOT_FOUND);
        return 0;
    }
    i32::from(host::host_free_library(module))
}

macro_rules! export {
    ($f:ident) => {
        HleExport {
            name: stringify!($f),
            address: $f as *const () as usize,
        }
    };
}

pub(super) fn module() -> HleModule {
    HleModule {
        name: "kernel",
        dlls: &[
            "kernel32.dll",
            "kernelbase.dll",
            "api-ms-win-core-libraryloader-*",
            "api-ms-win-core-sysinfo-*",
            "api-ms-win-core-processthreads-*",
        ],
        exports: vec![
            export!(GetModuleHandleW),
            export!(GetModuleHandleA),
            export!(GetModuleFileNameW),
            export!(GetModuleFileNameA),
            export!(LoadLibraryExW),
            export!(LoadLibraryExA),
            export!(LoadLibraryW),
            export!(LoadLibraryA),
            export!(GetProcAddress),
            export!(FreeLibrary),
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hle::test_support::lock_globals;

    #[test]
    fn pseudo_handle_is_stable_and_resolves_hle_exports() {
        let wide_name = host::wide_null("xmem.dll");
        let handle = LoadLibraryW(wide_name.as_ptr());
        assert!(!handle.is_null());
        assert_eq!(LoadLibraryExW(wide_name.as_ptr(), null_mut(), 0), handle);

        let export = GetProcAddress(handle, c"XMemIsToolsMemAvailable".as_ptr().cast());
        assert_ne!(export as usize, 0);
        assert_eq!(
            export as usize,
            registry::lookup("xmem.dll", "XMemIsToolsMemAvailable").unwrap_or(0)
        );

        let missing = GetProcAddress(handle, c"AtoleNoSuchExport".as_ptr().cast());
        assert!(missing.is_null());
        assert_eq!(host::get_last_error(), ERROR_PROC_NOT_FOUND);

        assert_eq!(FreeLibrary(handle), 1);
        assert_eq!(GetModuleHandleW(wide_name.as_ptr()), handle);
    }

    #[test]
    fn standard_system_dll_outside_host_policy_loads_from_system32() {
        let wide_name = host::wide_null("rpcrt4.dll");
        let handle = LoadLibraryW(wide_name.as_ptr());
        assert!(!handle.is_null());
        assert!(pseudo_name(handle).is_none());
        assert_eq!(FreeLibrary(handle), 1);
    }

    #[test]
    fn pseudo_handle_resolves_xgameruntime_exports() {
        let wide_name = host::wide_null("xgameruntime.dll");
        let handle = LoadLibraryW(wide_name.as_ptr());
        assert!(!handle.is_null());
        let export = GetProcAddress(handle, c"QueryApiImpl".as_ptr().cast());
        assert_ne!(export as usize, 0);
        assert_eq!(
            export as usize,
            registry::lookup("xgameruntime.dll", "QueryApiImpl").unwrap_or(0)
        );
        let missing = GetProcAddress(handle, c"AtoleStillMissing".as_ptr().cast());
        assert!(missing.is_null());
        assert_eq!(host::get_last_error(), ERROR_PROC_NOT_FOUND);
        assert_eq!(FreeLibrary(handle), 1);
    }

    #[test]
    fn unknown_dll_is_refused() {
        let wide_name = host::wide_null("atole-unknown-hle-test.dll");
        assert!(LoadLibraryW(wide_name.as_ptr()).is_null());
        assert_eq!(host::get_last_error(), ERROR_MOD_NOT_FOUND);
    }

    #[test]
    fn module_file_name_uses_title_image_path_and_truncates() {
        let _guard = lock_globals();
        let base = 0x0000_7ff6_2000_3000usize;
        let file = format!("atole-hle-kernel-{}.exe", std::process::id());
        let path = std::path::Path::new("synthetic").join(&file);
        let previous = runtime::main_image();
        runtime::set_main_image(base);
        runtime::set_image_path(base, &path);
        let stored = runtime::image_path(base).expect("path should be recorded");
        let stored_text = stored.to_string_lossy().into_owned();

        let mut buf = vec![0u16; 1024];
        let len = GetModuleFileNameW(null_mut(), buf.as_mut_ptr(), buf.len() as u32) as usize;
        assert_eq!(String::from_utf16_lossy(&buf[..len]), stored_text);
        assert_eq!(GetModuleHandleW(std::ptr::null()) as usize, base);
        assert_eq!(GetModuleHandleA(std::ptr::null()) as usize, base);

        let mut small = vec![0xffffu16; 8];
        let ret = GetModuleFileNameW(null_mut(), small.as_mut_ptr(), small.len() as u32);
        assert_eq!(ret, small.len() as u32);
        assert_eq!(small[7], 0);
        assert_eq!(host::get_last_error(), ERROR_INSUFFICIENT_BUFFER);

        let mut abuf = vec![0xffu8; 8];
        let aret = GetModuleFileNameA(null_mut(), abuf.as_mut_ptr(), abuf.len() as u32);
        assert_eq!(aret, abuf.len() as u32);
        assert_eq!(abuf[7], 0);
        assert_eq!(host::get_last_error(), ERROR_INSUFFICIENT_BUFFER);

        runtime::forget_image(base);
        match previous {
            Some(previous) => runtime::set_main_image(previous),
            None => runtime::set_main_image(0),
        }
    }
}
