//! Dynamic runtime loader for `System32\d3d12.dll` and `dxcompiler.dll`.
//!
//! Uses only `Win32_System_LibraryLoader`, `Win32_System_Memory`, and
//! `Win32_System_SystemInformation` from `windows-sys` — zero static imports
//! from `d3d12.dll` or `dxcompiler.dll`.

use core::ffi::{c_char, c_void, CStr};
use core::mem::size_of;
use core::ptr;

use windows_sys::core::{GUID, HRESULT};
use windows_sys::Win32::Foundation::{FreeLibrary, HMODULE, MAX_PATH};
use windows_sys::Win32::System::LibraryLoader::{
    GetModuleHandleW, GetProcAddress, LoadLibraryExW, LoadLibraryW, LOAD_LIBRARY_SEARCH_SYSTEM32,
};
use windows_sys::Win32::System::Memory::{
    VirtualQuery, MEMORY_BASIC_INFORMATION, MEM_COMMIT, PAGE_EXECUTE, PAGE_EXECUTE_READ,
    PAGE_EXECUTE_READWRITE, PAGE_EXECUTE_WRITECOPY,
};
use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;

use crate::types::{D3DFeatureLevel, D3DRootSignatureVersion};
use crate::vtables::{ID3DBlob, IUnknown};

pub type PfnD3D12CreateDevice = unsafe extern "system" fn(
    p_adapter: *mut IUnknown,
    minimum_feature_level: D3DFeatureLevel,
    riid: *const GUID,
    pp_device: *mut *mut c_void,
) -> HRESULT;

pub type PfnD3D12GetDebugInterface = unsafe extern "system" fn(
    riid: *const GUID,
    ppv_debug: *mut *mut c_void,
) -> HRESULT;

pub type PfnD3D12GetInterface = unsafe extern "system" fn(
    rclsid: *const GUID,
    riid: *const GUID,
    ppv_debug: *mut *mut c_void,
) -> HRESULT;

pub type PfnD3D12SerializeRootSignature = unsafe extern "system" fn(
    p_root_signature: *const c_void,
    version: D3DRootSignatureVersion,
    pp_blob: *mut *mut ID3DBlob,
    pp_error_blob: *mut *mut ID3DBlob,
) -> HRESULT;

pub type PfnD3D12SerializeVersionedRootSignature = unsafe extern "system" fn(
    p_root_signature: *const c_void,
    pp_blob: *mut *mut ID3DBlob,
    pp_error_blob: *mut *mut ID3DBlob,
) -> HRESULT;

pub type PfnD3D12CreateVersionedRootSignatureDeserializer = unsafe extern "system" fn(
    p_src_data: *const c_void,
    src_data_size_in_bytes: usize,
    p_root_signature_deserializer_interface: *const GUID,
    pp_root_signature_deserializer: *mut *mut c_void,
) -> HRESULT;

pub type PfnDxcCreateInstance = unsafe extern "system" fn(
    rclsid: *const GUID,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT;

pub type PfnCreateDXGIFactory1 =
    unsafe extern "system" fn(riid: *const GUID, pp_factory: *mut *mut c_void) -> HRESULT;

pub type PfnCreateDXGIFactory2 = unsafe extern "system" fn(
    flags: u32,
    riid: *const GUID,
    pp_factory: *mut *mut c_void,
) -> HRESULT;

/// Checks via `VirtualQuery` whether `ptr` points to committed executable memory.
///
/// Used to guard against data-only exports such as `D3D12DeviceRemovedExtendedData`
/// on Windows 10 19041. `VirtualQuery` inspects virtual memory metadata and never
/// dereferences `ptr`.
#[allow(clippy::not_unsafe_ptr_arg_deref)]
pub fn is_executable_address(ptr: *const c_void) -> bool {
    if ptr.is_null() {
        return false;
    }
    let mut mbi = MEMORY_BASIC_INFORMATION::default();
    // SAFETY: `mbi` is valid writable memory of exact size `size_of::<MEMORY_BASIC_INFORMATION>()`.
    let queried = unsafe { VirtualQuery(ptr, &mut mbi, size_of::<MEMORY_BASIC_INFORMATION>()) };
    if queried != size_of::<MEMORY_BASIC_INFORMATION>() {
        return false;
    }
    if mbi.State != MEM_COMMIT {
        return false;
    }
    let prot = mbi.Protect & 0xFF;
    prot == PAGE_EXECUTE
        || prot == PAGE_EXECUTE_READ
        || prot == PAGE_EXECUTE_READWRITE
        || prot == PAGE_EXECUTE_WRITECOPY
}

/// Builds the UTF-16 NUL-terminated path `<System32>\<dll_name>`.
fn system32_dll_path(dll_name: &str) -> Option<Vec<u16>> {
    let mut buf = vec![0u16; MAX_PATH as usize];
    // SAFETY: `buf` has capacity `MAX_PATH` UTF-16 code units.
    let n = unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), MAX_PATH) } as usize;
    if n == 0 || n >= buf.len() {
        return None;
    }
    buf.truncate(n);
    if !buf.ends_with(&[b'\\' as u16]) {
        buf.push(b'\\' as u16);
    }
    for ch in dll_name.encode_utf16() {
        buf.push(ch);
    }
    buf.push(0);
    Some(buf)
}

/// Dynamically loaded handle to the real `System32\d3d12.dll`.
pub struct RealD3D12 {
    module: HMODULE,
    pub create_device: Option<PfnD3D12CreateDevice>,
    pub get_debug_interface: Option<PfnD3D12GetDebugInterface>,
    pub get_interface: Option<PfnD3D12GetInterface>,
    pub serialize_root_signature: Option<PfnD3D12SerializeRootSignature>,
    pub serialize_versioned_root_signature: Option<PfnD3D12SerializeVersionedRootSignature>,
    pub create_versioned_rs_deserializer: Option<PfnD3D12CreateVersionedRootSignatureDeserializer>,
}

// SAFETY: Module handle and resolved immutable function pointers are safe to share across threads.
unsafe impl Send for RealD3D12 {}
// SAFETY: Module handle and resolved immutable function pointers are safe to share across threads.
unsafe impl Sync for RealD3D12 {}

impl RealD3D12 {
    /// Loads `System32\d3d12.dll` using `LOAD_LIBRARY_SEARCH_SYSTEM32` (with
    /// fallback to `LoadLibraryW`). If `self_module` is non-null, guards against
    /// recursive self-loading when running as a proxy `d3d12.dll`.
    pub fn load(self_module: HMODULE) -> Result<Self, &'static str> {
        let path = system32_dll_path("d3d12.dll").ok_or("GetSystemDirectoryW failed")?;
        // SAFETY: `path` is NUL-terminated UTF-16 and points to System32\d3d12.dll.
        let mut h = unsafe {
            LoadLibraryExW(path.as_ptr(), ptr::null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32)
        };
        if h.is_null() {
            // SAFETY: fallback load with the same NUL-terminated UTF-16 System32 path.
            h = unsafe { LoadLibraryW(path.as_ptr()) };
        }
        if h.is_null() {
            return Err("LoadLibraryExW(System32\\d3d12.dll) failed");
        }
        if !self_module.is_null() {
            let short_name: Vec<u16> = "d3d12.dll\0".encode_utf16().collect();
            // SAFETY: `short_name` is a valid NUL-terminated UTF-16 string.
            let loaded_default = unsafe { GetModuleHandleW(short_name.as_ptr()) };
            if h == self_module || h == loaded_default {
                // SAFETY: `h` was returned by LoadLibrary above and must be released on rejection.
                unsafe { FreeLibrary(h) };
                return Err("refusing recursive self-load of d3d12.dll");
            }
        }

        // SAFETY: `h` is a valid loaded module handle; symbols are valid NUL-terminated ASCII C strings.
        let create_device = unsafe {
            resolve_fn::<PfnD3D12CreateDevice>(h, c"D3D12CreateDevice")
        };
        // SAFETY: same valid module handle and static NUL-terminated C string.
        let get_debug_interface = unsafe {
            resolve_fn::<PfnD3D12GetDebugInterface>(h, c"D3D12GetDebugInterface")
        };
        // SAFETY: same valid module handle and static NUL-terminated C string.
        let get_interface = unsafe {
            resolve_fn::<PfnD3D12GetInterface>(h, c"D3D12GetInterface")
        };
        // SAFETY: same valid module handle and static NUL-terminated C string.
        let serialize_root_signature = unsafe {
            resolve_fn::<PfnD3D12SerializeRootSignature>(h, c"D3D12SerializeRootSignature")
        };
        // SAFETY: same valid module handle and static NUL-terminated C string.
        let serialize_versioned_root_signature = unsafe {
            resolve_fn::<PfnD3D12SerializeVersionedRootSignature>(
                h,
                c"D3D12SerializeVersionedRootSignature",
            )
        };
        // SAFETY: same valid module handle and static NUL-terminated C string.
        let create_versioned_rs_deserializer = unsafe {
            resolve_fn::<PfnD3D12CreateVersionedRootSignatureDeserializer>(
                h,
                c"D3D12CreateVersionedRootSignatureDeserializer",
            )
        };

        Ok(Self {
            module: h,
            create_device,
            get_debug_interface,
            get_interface,
            serialize_root_signature,
            serialize_versioned_root_signature,
            create_versioned_rs_deserializer,
        })
    }

    #[inline]
    pub fn module(&self) -> HMODULE {
        self.module
    }

    /// Resolves an arbitrary named export from the loaded `d3d12.dll`.
    pub fn get_proc_address(&self, name: &CStr) -> Option<*const c_void> {
        // SAFETY: `self.module` is a valid module handle and `name` is NUL-terminated.
        let proc = unsafe { GetProcAddress(self.module, name.as_ptr() as *const u8) }?;
        Some(proc as *const c_void)
    }

    /// Resolves an export by numeric ordinal (mirrors `MAKEINTRESOURCEA(ordinal)`).
    pub fn get_proc_address_ordinal(&self, ordinal: u16) -> Option<*const c_void> {
        // SAFETY: `self.module` is valid; high word zero encodes an ordinal for `GetProcAddress`.
        let proc = unsafe { GetProcAddress(self.module, ordinal as usize as *const u8) }?;
        Some(proc as *const c_void)
    }
}

/// Dynamically loaded handle to the real `System32\dxgi.dll`.
pub struct RealDxgi {
    module: HMODULE,
    pub create_factory1: Option<PfnCreateDXGIFactory1>,
    pub create_factory2: Option<PfnCreateDXGIFactory2>,
}

// SAFETY: Module handle and resolved immutable function pointers are safe to share across threads.
unsafe impl Send for RealDxgi {}
// SAFETY: Module handle and resolved immutable function pointers are safe to share across threads.
unsafe impl Sync for RealDxgi {}

impl RealDxgi {
    /// Loads `System32\dxgi.dll` using `LOAD_LIBRARY_SEARCH_SYSTEM32` (with fallback).
    pub fn load() -> Result<Self, &'static str> {
        let path = system32_dll_path("dxgi.dll").ok_or("GetSystemDirectoryW failed")?;
        // SAFETY: `path` is NUL-terminated UTF-16 and points to System32\dxgi.dll.
        let mut h = unsafe {
            LoadLibraryExW(path.as_ptr(), ptr::null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32)
        };
        if h.is_null() {
            // SAFETY: fallback load with the same NUL-terminated UTF-16 System32 path.
            h = unsafe { LoadLibraryW(path.as_ptr()) };
        }
        if h.is_null() {
            return Err("LoadLibraryExW(System32\\dxgi.dll) failed");
        }
        // SAFETY: `h` is a valid loaded module handle; symbol names are static NUL-terminated C strings.
        let create_factory1 =
            unsafe { resolve_fn::<PfnCreateDXGIFactory1>(h, c"CreateDXGIFactory1") };
        // SAFETY: same valid module handle and static NUL-terminated C string.
        let create_factory2 =
            unsafe { resolve_fn::<PfnCreateDXGIFactory2>(h, c"CreateDXGIFactory2") };
        Ok(Self {
            module: h,
            create_factory1,
            create_factory2,
        })
    }

    #[inline]
    pub fn module(&self) -> HMODULE {
        self.module
    }
}

/// Dynamically loaded handle to `dxcompiler.dll`.
pub struct DxcLoader {
    module: HMODULE,
    pub create_instance: Option<PfnDxcCreateInstance>,
}

// SAFETY: Module handle and resolved immutable function pointer are safe to share across threads.
unsafe impl Send for DxcLoader {}
// SAFETY: Module handle and resolved immutable function pointer are safe to share across threads.
unsafe impl Sync for DxcLoader {}

impl DxcLoader {
    /// Dynamically loads `dxcompiler.dll` from an explicit wide-string path or DLL search path.
    pub fn load(path_utf16_nul: &[u16]) -> Result<Self, &'static str> {
        if path_utf16_nul.is_empty() || *path_utf16_nul.last().unwrap() != 0 {
            return Err("dxcompiler path must be NUL-terminated UTF-16");
        }
        // SAFETY: caller slice is verified non-empty and NUL-terminated UTF-16.
        let h = unsafe { LoadLibraryExW(path_utf16_nul.as_ptr(), ptr::null_mut(), 0) };
        if h.is_null() {
            return Err("LoadLibraryExW(dxcompiler.dll) failed");
        }
        // SAFETY: `h` is a valid loaded module handle and symbol name is static NUL-terminated ASCII.
        let create_instance = unsafe { resolve_fn::<PfnDxcCreateInstance>(h, c"DxcCreateInstance") };
        Ok(Self {
            module: h,
            create_instance,
        })
    }

    #[inline]
    pub fn module(&self) -> HMODULE {
        self.module
    }
}

/// # Safety
/// `module` must be a valid `HMODULE` and `T` must be a `fn` pointer type matching the export ABI.
unsafe fn resolve_fn<T: Copy>(module: HMODULE, name: &CStr) -> Option<T> {
    let raw: *const c_char = name.as_ptr();
    // SAFETY: Caller guarantees `module` is valid; `CStr` is NUL-terminated.
    let proc = unsafe { GetProcAddress(module, raw as *const u8) }?;
    // SAFETY: `FARPROC` is a non-null function pointer and `T` is a matching `extern "system" fn` type.
    let typed: T = unsafe { core::mem::transmute_copy(&proc) };
    Some(typed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_real_system32_d3d12_dynamically() {
        let d3d = RealD3D12::load(ptr::null_mut()).expect("System32\\d3d12.dll should load");
        assert!(!d3d.module().is_null());

        let create_dev = d3d
            .create_device
            .expect("D3D12CreateDevice export must exist");
        let get_iface = d3d
            .get_interface
            .expect("D3D12GetInterface export must exist");
        assert!(d3d.serialize_root_signature.is_some());
        assert!(d3d.serialize_versioned_root_signature.is_some());
        assert!(d3d.create_versioned_rs_deserializer.is_some());
        assert!(d3d.get_debug_interface.is_some());

        assert!(is_executable_address(create_dev as *const c_void));
        assert!(is_executable_address(get_iface as *const c_void));
        assert!(!is_executable_address(ptr::null()));

        let by_name = d3d
            .get_proc_address(c"D3D12CreateDevice")
            .expect("get_proc_address must find D3D12CreateDevice");
        assert_eq!(by_name, create_dev as *const c_void);
    }

    #[test]
    fn loads_real_system32_dxgi_dynamically() {
        let dxgi = RealDxgi::load().expect("System32\\dxgi.dll should load");
        assert!(!dxgi.module().is_null());
        let f1 = dxgi
            .create_factory1
            .expect("CreateDXGIFactory1 export must exist");
        assert!(is_executable_address(f1 as *const c_void));
    }
}
