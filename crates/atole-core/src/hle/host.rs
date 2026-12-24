//! Pass-through policy to the host's own implementation of shared APIs.

use std::collections::HashMap;
use std::ffi::CString;
use std::ptr::null_mut;
use std::sync::{Mutex, OnceLock};

use windows_sys::Win32::Foundation::{
    FreeLibrary, GetLastError, SetLastError, FARPROC, HANDLE, HMODULE,
};
use windows_sys::Win32::System::LibraryLoader::{
    GetModuleFileNameA, GetModuleFileNameW, GetModuleHandleA, GetModuleHandleW, GetProcAddress,
    LoadLibraryExA, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32,
};

use crate::pe::ImportSymbol;

const DEFAULT_ALLOW: &[&str] = &[
    "api-ms-win-core-*",
    "api-ms-win-eventing-*",
    "api-ms-win-security-*",
    "api-ms-win-crt-*",
    "kernel32.dll",
    "kernelbase.dll",
    "ntdll.dll",
    "ucrtbase.dll",
    "vcruntime140*",
    "msvcp140*",
    "ws2_32.dll",
    "bcrypt.dll",
    "crypt32.dll",
    "ncrypt.dll",
    "winhttp.dll",
    "sspicli.dll",
    "cabinet.dll",
    "avrt.dll",
    "ext-ms-win-rtcore-ntuser-*",
    "api-ms-win-shcore-*",
    "msvcp_win.dll",
    "ole32.dll",
    "advapi32.dll",
    "iphlpapi.dll",
    "dbghelp.dll",
    "xaudio2_9.dll",
    "mfplat.dll",
    "mfreadwrite.dll",
];

/// Which DLLs may be satisfied by the host's own implementation.
///
/// Patterns are lower-case; a trailing `*` matches a prefix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostPolicy {
    pub allow: Vec<String>,
}

impl Default for HostPolicy {
    fn default() -> Self {
        Self::default_policy()
    }
}

impl HostPolicy {
    pub fn default_policy() -> Self {
        Self {
            allow: DEFAULT_ALLOW.iter().map(|s| (*s).to_owned()).collect(),
        }
    }

    /// No pass-through at all.
    pub fn none() -> Self {
        Self { allow: Vec::new() }
    }

    pub fn allows(&self, dll: &str) -> bool {
        let dll = dll.to_ascii_lowercase();
        self.allow.iter().any(|raw| {
            let pattern = raw.to_ascii_lowercase();
            match pattern.strip_suffix('*') {
                Some(prefix) => dll.starts_with(prefix),
                None => dll == pattern,
            }
        })
    }

    /// Resolves `dll!symbol` on the host, only for allow-listed DLLs.
    pub fn resolve(&self, dll: &str, symbol: &ImportSymbol) -> Option<usize> {
        if !self.allows(dll) {
            return None;
        }
        let module = host_module(dll)?;
        match symbol {
            ImportSymbol::Name { name, .. } => {
                let name = CString::new(name.as_str()).ok()?;
                // SAFETY: `module` is a live HMODULE held in the cache and `name` is NUL-terminated.
                let proc = unsafe { GetProcAddress(module, name.as_ptr().cast()) };
                proc.map(|f| f as *const () as usize)
            }
            ImportSymbol::Ordinal(ordinal) => {
                let ordinal = usize::from(*ordinal);
                // SAFETY: `module` is a live HMODULE; low integer values are the documented ordinal form for GetProcAddress.
                let proc = unsafe { GetProcAddress(module, ordinal as *const u8) };
                proc.map(|f| f as *const () as usize)
            }
        }
    }
}

fn module_cache() -> &'static Mutex<HashMap<String, usize>> {
    static MODULES: OnceLock<Mutex<HashMap<String, usize>>> = OnceLock::new();
    MODULES.get_or_init(|| Mutex::new(HashMap::new()))
}

fn host_module(dll: &str) -> Option<HMODULE> {
    let key = dll.to_ascii_lowercase();
    let mut cache = module_cache().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(&handle) = cache.get(&key) {
        return Some(handle as HMODULE);
    }
    let wide = wide_null(&key);
    // SAFETY: `wide` is NUL-terminated and only System32 is searched, so a same-named DLL in the current directory or PATH can never be loaded.
    let handle = unsafe { LoadLibraryExW(wide.as_ptr(), null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32) };
    if handle.is_null() {
        return None;
    }
    cache.insert(key, handle as usize);
    Some(handle)
}

pub(crate) fn wide_null(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Resolves a named export from a System32 module, reusing the module cache.
pub(crate) fn host_function(dll: &str, name: &str) -> Option<usize> {
    let module = host_module(dll)?;
    let name = CString::new(name).ok()?;
    // SAFETY: `module` is a live System32 HMODULE held in the cache and `name` is NUL-terminated.
    let proc = unsafe { GetProcAddress(module, name.as_ptr().cast()) };
    proc.map(|f| f as *const () as usize)
}

pub(crate) fn set_last_error(code: u32) {
    // SAFETY: updates only the calling thread's last-error slot.
    unsafe { SetLastError(code) };
}

pub(crate) fn get_last_error() -> u32 {
    // SAFETY: reads only the calling thread's last-error slot.
    unsafe { GetLastError() }
}

pub(crate) fn host_get_module_handle_w(name: *const u16) -> HMODULE {
    // SAFETY: `name` is a NUL-terminated wide string supplied by the title; GetModuleHandleW only inspects loaded modules.
    unsafe { GetModuleHandleW(name) }
}

pub(crate) fn host_get_module_handle_a(name: *const u8) -> HMODULE {
    // SAFETY: `name` is a NUL-terminated ANSI string supplied by the title; GetModuleHandleA only inspects loaded modules.
    unsafe { GetModuleHandleA(name) }
}

pub(crate) fn host_load_library_ex_w(name: *const u16, file: HANDLE, flags: u32) -> HMODULE {
    // SAFETY: `name` is NUL-terminated and the caller passes System32-only search flags with a null file handle.
    unsafe { LoadLibraryExW(name, file, flags) }
}

pub(crate) fn host_load_library_ex_a(name: *const u8, file: HANDLE, flags: u32) -> HMODULE {
    // SAFETY: `name` is NUL-terminated and the caller passes System32-only search flags with a null file handle.
    unsafe { LoadLibraryExA(name, file, flags) }
}

pub(crate) fn host_get_proc_address(module: HMODULE, name: *const u8) -> FARPROC {
    // SAFETY: callers pass a module handle validated with GetModuleFileNameW; `name` is the title's NUL-terminated name or ordinal value.
    unsafe { GetProcAddress(module, name) }
}

pub(crate) fn host_free_library(module: HMODULE) -> bool {
    // SAFETY: callers validate `module` with GetModuleFileNameW before releasing one host reference.
    unsafe { FreeLibrary(module) != 0 }
}

pub(crate) fn host_get_module_file_name_w(module: HMODULE, out: *mut u16, size: u32) -> u32 {
    // SAFETY: callers check `out` is non-null and `size > 0`; the host writes at most `size` UTF-16 units.
    unsafe { GetModuleFileNameW(module, out, size) }
}

pub(crate) fn host_get_module_file_name_a(module: HMODULE, out: *mut u8, size: u32) -> u32 {
    // SAFETY: callers check `out` is non-null and `size > 0`; the host writes at most `size` bytes.
    unsafe { GetModuleFileNameA(module, out, size) }
}

/// Base file name of a loaded host module, or `None` if `module` is not a valid module handle.
pub(crate) fn module_basename(module: HMODULE) -> Option<String> {
    if module.is_null() {
        return None;
    }
    let mut buf = vec![0u16; 4096];
    loop {
        let ptr = buf.as_mut_ptr();
        let cap = buf.len() as u32;
        // SAFETY: `buf` is writable for `cap` UTF-16 units and the OS validates `module`.
        let len = unsafe { GetModuleFileNameW(module, ptr, cap) } as usize;
        if len == 0 {
            return None;
        }
        if len >= buf.len() {
            if buf.len() >= 32_768 {
                return None;
            }
            buf.resize(buf.len() * 2, 0);
            continue;
        }
        let path = String::from_utf16_lossy(&buf[..len]);
        return path.rsplit(['\\', '/']).next().map(str::to_owned);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_policy_matches_allow_patterns_and_rejects_others() {
        let policy = HostPolicy::default_policy();
        assert_eq!(policy, HostPolicy::default());
        for allowed in [
            "kernel32.dll",
            "KERNEL32.DLL",
            "api-ms-win-core-libraryloader-l1-2-0.dll",
            "api-ms-win-crt-runtime-l1-1-0.dll",
            "ext-ms-win-rtcore-ntuser-window-l1-1-0.dll",
            "vcruntime140.dll",
            "vcruntime140_1.dll",
            "msvcp140.dll",
            "xaudio2_9.dll",
            "mfreadwrite.dll",
            "dbghelp.dll",
        ] {
            assert!(policy.allows(allowed), "{allowed} should be allowed");
        }
        for denied in [
            "xmem.dll",
            "d3d12_xs.dll",
            "api-ms-win-xbox-*",
            "kernel32.dll2",
            "mykernel32.dll",
            "atole-unknown.dll",
        ] {
            assert!(!policy.allows(denied), "{denied} should be denied");
        }
        let none = HostPolicy::none();
        assert!(!none.allows("kernel32.dll"));
        assert!(!none.allows("api-ms-win-core-libraryloader-l1-2-0.dll"));
    }

    #[test]
    fn resolve_uses_host_system32_and_ignores_unknown_symbols() {
        let policy = HostPolicy::default_policy();
        let known = ImportSymbol::Name {
            hint: 0,
            name: "GetCurrentProcessId".to_owned(),
        };
        let address = policy
            .resolve("kernel32.dll", &known)
            .expect("kernel32!GetCurrentProcessId should resolve on the host");
        assert_ne!(address, 0);

        let unknown = ImportSymbol::Name {
            hint: 0,
            name: "AtoleDefinitelyNotAnExport".to_owned(),
        };
        assert!(policy.resolve("kernel32.dll", &unknown).is_none());

        let denied = ImportSymbol::Name {
            hint: 0,
            name: "XMemAlloc".to_owned(),
        };
        assert!(policy.resolve("xmem.dll", &denied).is_none());
    }
}
