//! Dynamic COM wrapper for `dxcompiler.dll` / `dxil.dll`.
//!
//! Zero static imports: resolves `DxcCreateInstance` dynamically via
//! `LoadLibraryExW` + `GetProcAddress`. Mirrors
//! `refs/mesh-hybrid-cpp/src/dxil/dxc_com.cpp`.

use core::ffi::c_void;
use core::ptr;
use std::path::{Path, PathBuf};

use windows_sys::core::{GUID, HRESULT};
use windows_sys::Win32::Foundation::{FreeLibrary, HMODULE};
use windows_sys::Win32::System::LibraryLoader::{
    GetModuleFileNameW, GetModuleHandleExW, GetProcAddress, LoadLibraryExW, LoadLibraryW,
    GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
    LOAD_LIBRARY_SEARCH_DEFAULT_DIRS, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR,
};

use crate::com::{ComInterface, ComPtr};
use crate::guids::{
    CLSID_DXC_ASSEMBLER, CLSID_DXC_COMPILER, CLSID_DXC_LIBRARY, CLSID_DXC_VALIDATOR,
    IID_IDXC_ASSEMBLER, IID_IDXC_COMPILER3, IID_IDXC_LIBRARY, IID_IDXC_RESULT, IID_IDXC_VALIDATOR,
};
use crate::loader::PfnDxcCreateInstance;

const DXC_CP_UTF8: u32 = 65001;
const DXC_VALIDATOR_FLAGS_IN_PLACE_EDIT: u32 = 1;
const REFS_DXC_DIR: &str = r"refs\mesh-hybrid-cpp\third_party\dxc";
const LEGACY_WINDOWS_KITS_FALLBACK: &str =
    r"C:\Program Files (x86)\Windows Kits\10\bin\10.0.26100.0\x64";

#[repr(C)]
struct DxcBuffer {
    ptr: *const c_void,
    size: usize,
    encoding: u32,
}

#[repr(C)]
struct IDxcBlobVtbl {
    query_interface:
        unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    get_buffer_pointer: unsafe extern "system" fn(*mut c_void) -> *mut c_void,
    get_buffer_size: unsafe extern "system" fn(*mut c_void) -> usize,
}

#[repr(C)]
struct IDxcBlob {
    vtbl: *const IDxcBlobVtbl,
}
// SAFETY: `IDxcBlob` is `#[repr(C)]` with leading vtable starting with `IUnknown` slots.
unsafe impl ComInterface for IDxcBlob {}

#[repr(C)]
struct IDxcLibraryVtbl {
    query_interface:
        unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    set_malloc: unsafe extern "system" fn(*mut c_void, *mut c_void) -> HRESULT,
    create_blob_from_blob:
        unsafe extern "system" fn(*mut c_void, *mut c_void, u32, u32, *mut *mut c_void) -> HRESULT,
    create_blob_from_file:
        unsafe extern "system" fn(*mut c_void, *const u16, *const u32, *mut *mut c_void) -> HRESULT,
    create_blob_with_encoding_from_pinned:
        unsafe extern "system" fn(*mut c_void, *const c_void, u32, u32, *mut *mut c_void) -> HRESULT,
    create_blob_with_encoding_on_heap_copy:
        unsafe extern "system" fn(*mut c_void, *const c_void, u32, u32, *mut *mut c_void) -> HRESULT,
}

#[repr(C)]
struct IDxcLibrary {
    vtbl: *const IDxcLibraryVtbl,
}
// SAFETY: `IDxcLibrary` is `#[repr(C)]` with leading vtable starting with `IUnknown` slots.
unsafe impl ComInterface for IDxcLibrary {}

#[repr(C)]
struct IDxcOperationResultVtbl {
    query_interface:
        unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    get_status: unsafe extern "system" fn(*mut c_void, *mut HRESULT) -> HRESULT,
    get_result: unsafe extern "system" fn(*mut c_void, *mut *mut IDxcBlob) -> HRESULT,
    get_error_buffer: unsafe extern "system" fn(*mut c_void, *mut *mut IDxcBlob) -> HRESULT,
}

#[repr(C)]
struct IDxcOperationResult {
    vtbl: *const IDxcOperationResultVtbl,
}
// SAFETY: `IDxcOperationResult` is `#[repr(C)]` with leading vtable starting with `IUnknown` slots.
unsafe impl ComInterface for IDxcOperationResult {}

#[repr(C)]
struct IDxcCompiler3Vtbl {
    query_interface:
        unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    compile: unsafe extern "system" fn(
        *mut c_void,
        *const DxcBuffer,
        *const *const u16,
        u32,
        *mut c_void,
        *const GUID,
        *mut *mut c_void,
    ) -> HRESULT,
    disassemble: unsafe extern "system" fn(
        *mut c_void,
        *const DxcBuffer,
        *const GUID,
        *mut *mut c_void,
    ) -> HRESULT,
}

#[repr(C)]
struct IDxcCompiler3 {
    vtbl: *const IDxcCompiler3Vtbl,
}
// SAFETY: `IDxcCompiler3` is `#[repr(C)]` with leading vtable starting with `IUnknown` slots.
unsafe impl ComInterface for IDxcCompiler3 {}

#[repr(C)]
struct IDxcAssemblerVtbl {
    query_interface:
        unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    assemble_to_container: unsafe extern "system" fn(
        *mut c_void,
        *mut c_void,
        *mut *mut IDxcOperationResult,
    ) -> HRESULT,
}

#[repr(C)]
struct IDxcAssembler {
    vtbl: *const IDxcAssemblerVtbl,
}
// SAFETY: `IDxcAssembler` is `#[repr(C)]` with leading vtable starting with `IUnknown` slots.
unsafe impl ComInterface for IDxcAssembler {}

#[repr(C)]
struct IDxcValidatorVtbl {
    query_interface:
        unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    validate: unsafe extern "system" fn(
        *mut c_void,
        *mut c_void,
        u32,
        *mut *mut IDxcOperationResult,
    ) -> HRESULT,
}

#[repr(C)]
struct IDxcValidator {
    vtbl: *const IDxcValidatorVtbl,
}
// SAFETY: `IDxcValidator` is `#[repr(C)]` with leading vtable starting with `IUnknown` slots.
unsafe impl ComInterface for IDxcValidator {}

fn wide_nul(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    let mut v: Vec<u16> = path.as_os_str().encode_wide().collect();
    v.push(0);
    v
}

fn load_dll(path: &Path) -> HMODULE {
    let w = wide_nul(path);
    // SAFETY: `w` is a NUL-terminated UTF-16 path; DLL search flags restrict lookup safely.
    unsafe {
        LoadLibraryExW(
            w.as_ptr(),
            ptr::null_mut(),
            LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS,
        )
    }
}

fn get_module_dir(module: HMODULE) -> Option<PathBuf> {
    let mut buf = vec![0u16; 32768];
    // SAFETY: `buf` is writable for `buf.len()` UTF-16 code units; `module` may be null
    // to query the path of the host executable (`GetModuleFileNameW(NULL)`).
    let n = unsafe { GetModuleFileNameW(module, buf.as_mut_ptr(), buf.len() as u32) } as usize;
    if n == 0 || n >= buf.len() {
        return None;
    }
    let path = PathBuf::from(String::from_utf16_lossy(&buf[..n]));
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
}

fn current_module_dir() -> Option<PathBuf> {
    let mut module: HMODULE = ptr::null_mut();
    // SAFETY: `current_module_dir` is a code address inside this module, valid for
    // `GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS`; `UNCHANGED_REFCOUNT` avoids a leaked module ref.
    let ok = unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            current_module_dir as *const () as *const u16,
            &mut module,
        )
    };
    if ok == 0 || module.is_null() {
        return None;
    }
    get_module_dir(module)
}

fn host_exe_dir() -> Option<PathBuf> {
    // GetModuleFileNameW(NULL) returns the path of the host executable (no GetModuleHandleEx).
    get_module_dir(ptr::null_mut())
}

fn dir_key(path: &Path) -> String {
    path.to_string_lossy()
        .replace('/', "\\")
        .trim_end_matches('\\')
        .to_ascii_lowercase()
}

/// Builds the ordered, de-duplicated DXC candidate directory list.
///
/// Exact priority order:
/// 1. `MESH_HYBRID_DXC_DIR` (`env_dir`)
/// 2. directory of the current module (proxy `d3d12.dll` / crate)
/// 3. directory of the host `.exe`
/// 4. directory of a `dxcompiler.dll` loaded via standard `LoadLibraryW`
/// 5. fallback dirs (`refs\mesh-hybrid-cpp\third_party\dxc` + Windows Kits)
fn build_candidate_dirs(
    env_dir: Option<&Path>,
    module_dir: Option<&Path>,
    exe_dir: Option<&Path>,
    loaded_dxc_dir: Option<&Path>,
    fallback_dirs: &[PathBuf],
) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    let mut push = |dir: Option<&Path>| {
        let Some(dir) = dir else {
            return;
        };
        if dir.as_os_str().is_empty() {
            return;
        }
        let key = dir_key(dir);
        if key.is_empty() || seen.iter().any(|k| k == &key) {
            return;
        }
        seen.push(key);
        out.push(dir.to_path_buf());
    };
    push(env_dir);
    push(module_dir);
    push(exe_dir);
    push(loaded_dxc_dir);
    for dir in fallback_dirs {
        push(Some(dir.as_path()));
    }
    out
}

fn probe_default_search_dxc() -> Option<(HMODULE, PathBuf)> {
    let name: Vec<u16> = "dxcompiler.dll\0".encode_utf16().collect();
    // SAFETY: `name` is a NUL-terminated UTF-16 DLL name; LoadLibraryW uses the standard
    // DLL search order (application dir / current dir / PATH) with zero static imports.
    let module = unsafe { LoadLibraryW(name.as_ptr()) };
    if module.is_null() {
        return None;
    }
    match get_module_dir(module) {
        Some(dir) => Some((module, dir)),
        None => {
            // SAFETY: `module` was just loaded by LoadLibraryW and is no longer needed.
            unsafe { FreeLibrary(module) };
            None
        }
    }
}

fn windows_kits_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(pf) = std::env::var("ProgramFiles(x86)") {
        let kits = PathBuf::from(pf).join(r"Windows Kits\10\bin");
        if let Ok(entries) = std::fs::read_dir(&kits) {
            let mut vers: Vec<PathBuf> = entries
                .filter_map(|e| e.ok().map(|e| e.path().join("x64")))
                .filter(|p| p.join("dxcompiler.dll").is_file())
                .collect();
            vers.sort();
            vers.reverse();
            dirs.extend(vers);
        }
    }
    dirs.push(PathBuf::from(LEGACY_WINDOWS_KITS_FALLBACK));
    dirs
}

fn fallback_candidate_dirs() -> Vec<PathBuf> {
    let mut dirs = vec![PathBuf::from(REFS_DXC_DIR)];
    dirs.extend(windows_kits_dirs());
    dirs
}

fn try_load_candidate(
    dir: &Path,
    attempted: &mut Vec<String>,
    last_err: &mut String,
) -> Option<DxcSession> {
    let key = dir_key(dir);
    if key.is_empty() || attempted.iter().any(|k| k == &key) {
        return None;
    }
    attempted.push(key);
    if !dir.join("dxcompiler.dll").is_file() {
        return None;
    }
    match DxcSession::load_from_dir(dir) {
        Ok(session) => Some(session),
        Err(e) => {
            *last_err = e;
            None
        }
    }
}

fn resolve_dxc_create(module: HMODULE) -> Option<PfnDxcCreateInstance> {
    if module.is_null() {
        return None;
    }
    // SAFETY: `module` is a valid loaded DLL handle; symbol name is static NUL-terminated ASCII.
    let proc = unsafe { GetProcAddress(module, c"DxcCreateInstance".as_ptr() as *const u8) }?;
    // SAFETY: `DxcCreateInstance` matches `PfnDxcCreateInstance` (`extern "system"`).
    let typed: PfnDxcCreateInstance = unsafe { core::mem::transmute_copy(&proc) };
    Some(typed)
}

fn blob_bytes(blob: *mut IDxcBlob) -> Vec<u8> {
    if blob.is_null() {
        return Vec::new();
    }
    // SAFETY: `blob` is a valid `IDxcBlob`; `GetBufferPointer`/`GetBufferSize` return a valid range.
    unsafe {
        let p = ((*(*blob).vtbl).get_buffer_pointer)(blob as *mut c_void) as *const u8;
        let n = ((*(*blob).vtbl).get_buffer_size)(blob as *mut c_void);
        if p.is_null() || n == 0 {
            Vec::new()
        } else {
            core::slice::from_raw_parts(p, n).to_vec()
        }
    }
}

fn blob_text(blob: *mut IDxcBlob) -> String {
    let mut b = blob_bytes(blob);
    while b.last() == Some(&0) {
        b.pop();
    }
    String::from_utf8_lossy(&b).into_owned()
}

fn check_op_status(op: *mut IDxcOperationResult, what: &str) -> Result<(), String> {
    if op.is_null() {
        return Err(format!("{what}: null operation result"));
    }
    let mut st: HRESULT = 0;
    // SAFETY: `op` is a valid `IDxcOperationResult` and `st` is writable.
    let hr = unsafe { ((*(*op).vtbl).get_status)(op as *mut c_void, &mut st) };
    let effective = if hr < 0 { hr } else { st };
    if effective >= 0 {
        return Ok(());
    }
    let mut err_blob: *mut IDxcBlob = ptr::null_mut();
    // SAFETY: `op` is valid and `err_blob` is an out-pointer.
    let ehr = unsafe { ((*(*op).vtbl).get_error_buffer)(op as *mut c_void, &mut err_blob) };
    // SAFETY: `err_blob` is an owning pointer returned by `GetErrorBuffer` (or null).
    let _guard = unsafe { ComPtr::from_raw(err_blob) };
    let msg = if ehr >= 0 && !err_blob.is_null() {
        blob_text(err_blob)
    } else {
        String::new()
    };
    if msg.is_empty() {
        Err(format!("{what} failed: 0x{:08x}", effective as u32))
    } else {
        Err(format!("{what} failed (0x{:08x}): {msg}", effective as u32))
    }
}

fn get_op_result_blob(op: *mut IDxcOperationResult, what: &str) -> Result<ComPtr<IDxcBlob>, String> {
    check_op_status(op, what)?;
    let mut out: *mut IDxcBlob = ptr::null_mut();
    // SAFETY: `op` is valid and `out` is a writable out-pointer.
    let hr = unsafe { ((*(*op).vtbl).get_result)(op as *mut c_void, &mut out) };
    if hr < 0 || out.is_null() {
        return Err(format!("{what}: GetResult failed (0x{:08x})", hr as u32));
    }
    // SAFETY: `out` is non-null owning `IDxcBlob` returned by `GetResult`.
    unsafe { ComPtr::from_raw(out) }
        .ok_or_else(|| format!("{what}: GetResult returned null"))
}

/// Dynamically loaded DXC compiler/assembler/validator session.
pub struct DxcSession {
    pub dir: PathBuf,
    _comp_mod: HMODULE,
    _dxil_mod: HMODULE,
    create_comp: PfnDxcCreateInstance,
    create_dxil: PfnDxcCreateInstance,
}

// SAFETY: DXC module handles and factory pointers are safe to share across threads.
unsafe impl Send for DxcSession {}
// SAFETY: DXC module handles and factory pointers are safe to share across threads.
unsafe impl Sync for DxcSession {}

impl DxcSession {
    /// Loads `dxil.dll` (optional, loaded first) and `dxcompiler.dll` from `dir`.
    pub fn load_from_dir(dir: &Path) -> Result<Self, String> {
        let comp_path = dir.join("dxcompiler.dll");
        if !comp_path.is_file() {
            return Err(format!("dxcompiler.dll not found in {}", dir.display()));
        }
        let comp_mod = load_dll(&comp_path);
        if comp_mod.is_null() {
            return Err(format!("failed to load {}", comp_path.display()));
        }
        Self::from_loaded_compiler(comp_mod, dir)
    }

    /// Wraps an already-loaded `dxcompiler.dll` module and loads `dxil.dll` from
    /// the same directory when present.
    fn from_loaded_compiler(comp_mod: HMODULE, dir: &Path) -> Result<Self, String> {
        if comp_mod.is_null() {
            return Err("dxcompiler.dll module handle is null".to_string());
        }
        let dxil_path = dir.join("dxil.dll");
        let dxil_mod = if dxil_path.is_file() {
            load_dll(&dxil_path)
        } else {
            ptr::null_mut()
        };
        let create_comp = resolve_dxc_create(comp_mod)
            .ok_or_else(|| "dxcompiler.dll missing DxcCreateInstance".to_string())?;
        let create_dxil = resolve_dxc_create(dxil_mod).unwrap_or(create_comp);
        Ok(Self {
            dir: dir.to_path_buf(),
            _comp_mod: comp_mod,
            _dxil_mod: dxil_mod,
            create_comp,
            create_dxil,
        })
    }

    /// Discovers DXC in this exact order:
    /// 1. `MESH_HYBRID_DXC_DIR`
    /// 2. directory of the current module (`d3d12.dll` / crate)
    /// 3. directory of the host `.exe`
    /// 4. `LoadLibraryW("dxcompiler.dll")` standard search (use `dxil.dll` from its dir)
    /// 5. `refs/mesh-hybrid-cpp/third_party/dxc` and Windows Kits
    pub fn discover() -> Result<Self, String> {
        let env_dir = std::env::var("MESH_HYBRID_DXC_DIR")
            .ok()
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        let module_dir = current_module_dir();
        let exe_dir = host_exe_dir();
        let fallback_dirs = fallback_candidate_dirs();

        let mut attempted: Vec<String> = Vec::new();
        let mut last_err = "no dxcompiler.dll candidate found".to_string();

        // Steps 1-3: explicit directories (env, own module dir, host exe dir).
        let early = build_candidate_dirs(
            env_dir.as_deref(),
            module_dir.as_deref(),
            exe_dir.as_deref(),
            None,
            &[],
        );
        for dir in early {
            if let Some(session) = try_load_candidate(&dir, &mut attempted, &mut last_err) {
                return Ok(session);
            }
        }

        // Step 4: LoadLibraryW(L"dxcompiler.dll") standard search, then locate
        // dxil.dll in the same directory as the loaded module.
        if let Some((module, loaded_dir)) = probe_default_search_dxc() {
            let key = dir_key(&loaded_dir);
            if key.is_empty() || attempted.iter().any(|k| k == &key) {
                // SAFETY: Probe reference is not adopted by a session.
                unsafe { FreeLibrary(module) };
            } else {
                attempted.push(key);
                match Self::from_loaded_compiler(module, &loaded_dir) {
                    Ok(session) => return Ok(session),
                    Err(e) => {
                        last_err = e;
                        // SAFETY: Failed to resolve DxcCreateInstance; release probe reference.
                        unsafe { FreeLibrary(module) };
                    }
                }
            }
        }

        // Step 5: refs/mesh-hybrid-cpp/third_party/dxc + Windows Kits.
        let late = build_candidate_dirs(None, None, None, None, &fallback_dirs);
        for dir in late {
            if let Some(session) = try_load_candidate(&dir, &mut attempted, &mut last_err) {
                return Ok(session);
            }
        }
        Err(last_err)
    }

    fn create_instance<T: ComInterface>(
        &self,
        factory: PfnDxcCreateInstance,
        clsid: &GUID,
        iid: &GUID,
        what: &str,
    ) -> Result<ComPtr<T>, String> {
        let mut p: *mut c_void = ptr::null_mut();
        // SAFETY: `factory` is a resolved `DxcCreateInstance`; `clsid`/`iid` are valid GUIDs.
        let hr = unsafe { factory(clsid, iid, &mut p) };
        if hr < 0 {
            return Err(format!(
                "DxcCreateInstance({what}) failed: 0x{:08x}",
                hr as u32
            ));
        }
        // SAFETY: `factory` succeeded with `iid` matching `T` and returned an owning COM pointer.
        unsafe { ComPtr::from_raw(p as *mut T) }
            .ok_or_else(|| format!("DxcCreateInstance({what}) returned null"))
    }

    /// Disassembles a DXIL container to LLVM 3.7 IR text.
    pub fn disassemble(&self, container: &[u8]) -> Result<String, String> {
        let comp: ComPtr<IDxcCompiler3> = self.create_instance(
            self.create_comp,
            &CLSID_DXC_COMPILER,
            &IID_IDXC_COMPILER3,
            "IDxcCompiler3",
        )?;
        let buf = DxcBuffer {
            ptr: container.as_ptr() as *const c_void,
            size: container.len(),
            encoding: 0,
        };
        let mut res_raw: *mut c_void = ptr::null_mut();
        // SAFETY: `comp` and `buf` are valid for the duration of the synchronous call.
        let hr = unsafe {
            ((*(*comp.as_ptr()).vtbl).disassemble)(
                comp.as_ptr() as *mut c_void,
                &buf,
                &IID_IDXC_RESULT,
                &mut res_raw,
            )
        };
        // SAFETY: `res_raw` is an owning pointer returned by `Disassemble` (or null).
        let res = unsafe { ComPtr::from_raw(res_raw as *mut IDxcOperationResult) };
        let res = match res {
            Some(r) if hr >= 0 => r,
            _ => return Err(format!("Disassemble failed: 0x{:08x}", hr as u32)),
        };
        let blob = get_op_result_blob(res.as_ptr(), "disassemble")?;
        Ok(blob_text(blob.as_ptr()))
    }

    /// Assembles LLVM 3.7 IR text into a DXIL container and validates/signs it via `IDxcValidator`.
    pub fn assemble_and_validate(&self, ll: &str) -> Result<Vec<u8>, String> {
        let lib: ComPtr<IDxcLibrary> = self.create_instance(
            self.create_comp,
            &CLSID_DXC_LIBRARY,
            &IID_IDXC_LIBRARY,
            "IDxcLibrary",
        )?;
        let assembler: ComPtr<IDxcAssembler> = self.create_instance(
            self.create_comp,
            &CLSID_DXC_ASSEMBLER,
            &IID_IDXC_ASSEMBLER,
            "IDxcAssembler",
        )?;
        let validator: ComPtr<IDxcValidator> = self.create_instance(
            self.create_dxil,
            &CLSID_DXC_VALIDATOR,
            &IID_IDXC_VALIDATOR,
            "IDxcValidator",
        )?;

        let mut src_raw: *mut c_void = ptr::null_mut();
        // SAFETY: `ll` stays pinned and immutable until `assembler` finishes returning `asm_op`.
        let hr = unsafe {
            ((*(*lib.as_ptr()).vtbl).create_blob_with_encoding_from_pinned)(
                lib.as_ptr() as *mut c_void,
                ll.as_ptr() as *const c_void,
                ll.len() as u32,
                DXC_CP_UTF8,
                &mut src_raw,
            )
        };
        // SAFETY: `src_raw` is an owning pointer returned by `CreateBlobWithEncodingFromPinned`.
        let src = unsafe { ComPtr::from_raw(src_raw as *mut IDxcBlob) };
        let src = match src {
            Some(s) if hr >= 0 => s,
            _ => {
                return Err(format!(
                    "CreateBlobWithEncodingFromPinned failed: 0x{:08x}",
                    hr as u32
                ));
            }
        };

        let mut asm_op_raw: *mut IDxcOperationResult = ptr::null_mut();
        // SAFETY: `assembler` and `src` are valid live COM objects.
        let ah = unsafe {
            ((*(*assembler.as_ptr()).vtbl).assemble_to_container)(
                assembler.as_ptr() as *mut c_void,
                src.as_ptr() as *mut c_void,
                &mut asm_op_raw,
            )
        };
        // SAFETY: `asm_op_raw` is an owning pointer returned by `AssembleToContainer` (or null).
        let asm_op = unsafe { ComPtr::from_raw(asm_op_raw) };
        let asm_op = match asm_op {
            Some(op) if ah >= 0 => op,
            Some(op) => {
                let _ = check_op_status(op.as_ptr(), "assembly");
                return Err(format!("AssembleToContainer failed: 0x{:08x}", ah as u32));
            }
            None => return Err(format!("AssembleToContainer failed: 0x{:08x}", ah as u32)),
        };
        let container = get_op_result_blob(asm_op.as_ptr(), "assembly")?;

        let mut val_op_raw: *mut IDxcOperationResult = ptr::null_mut();
        // SAFETY: `validator` and `container` are valid live COM objects.
        let vh = unsafe {
            ((*(*validator.as_ptr()).vtbl).validate)(
                validator.as_ptr() as *mut c_void,
                container.as_ptr() as *mut c_void,
                DXC_VALIDATOR_FLAGS_IN_PLACE_EDIT,
                &mut val_op_raw,
            )
        };
        // SAFETY: `val_op_raw` is an owning pointer returned by `Validate` (or null).
        let val_op = unsafe { ComPtr::from_raw(val_op_raw) };
        let val_op = match val_op {
            Some(op) if vh >= 0 => op,
            Some(op) => {
                let _ = check_op_status(op.as_ptr(), "validation");
                return Err(format!("Validate failed: 0x{:08x}", vh as u32));
            }
            None => return Err(format!("Validate failed: 0x{:08x}", vh as u32)),
        };
        check_op_status(val_op.as_ptr(), "validation")?;
        Ok(blob_bytes(container.as_ptr()))
    }

    /// Validates an existing DXBC/DXIL container via `IDxcValidator`.
    pub fn validate_container(&self, container_bytes: &[u8]) -> Result<Vec<u8>, String> {
        let lib: ComPtr<IDxcLibrary> = self.create_instance(
            self.create_comp,
            &CLSID_DXC_LIBRARY,
            &IID_IDXC_LIBRARY,
            "IDxcLibrary",
        )?;
        let validator: ComPtr<IDxcValidator> = self.create_instance(
            self.create_dxil,
            &CLSID_DXC_VALIDATOR,
            &IID_IDXC_VALIDATOR,
            "IDxcValidator",
        )?;
        let mut src_raw: *mut c_void = ptr::null_mut();
        // SAFETY: `container_bytes` outlives `src` copy; on-heap copy allows in-place edit safely.
        let hr = unsafe {
            ((*(*lib.as_ptr()).vtbl).create_blob_with_encoding_on_heap_copy)(
                lib.as_ptr() as *mut c_void,
                container_bytes.as_ptr() as *const c_void,
                container_bytes.len() as u32,
                0,
                &mut src_raw,
            )
        };
        // SAFETY: `src_raw` is an owning pointer returned by `CreateBlobWithEncodingOnHeapCopy`.
        let src = unsafe { ComPtr::from_raw(src_raw as *mut IDxcBlob) };
        let src = match src {
            Some(s) if hr >= 0 => s,
            _ => return Err(format!("CreateBlob failed: 0x{:08x}", hr as u32)),
        };
        let mut val_op_raw: *mut IDxcOperationResult = ptr::null_mut();
        // SAFETY: `validator` and `src` are valid live COM objects.
        let vh = unsafe {
            ((*(*validator.as_ptr()).vtbl).validate)(
                validator.as_ptr() as *mut c_void,
                src.as_ptr() as *mut c_void,
                DXC_VALIDATOR_FLAGS_IN_PLACE_EDIT,
                &mut val_op_raw,
            )
        };
        // SAFETY: `val_op_raw` is an owning pointer returned by `Validate` (or null).
        let val_op = unsafe { ComPtr::from_raw(val_op_raw) };
        let val_op = match val_op {
            Some(op) if vh >= 0 => op,
            Some(op) => {
                let _ = check_op_status(op.as_ptr(), "validation");
                return Err(format!("Validate failed: 0x{:08x}", vh as u32));
            }
            None => return Err(format!("Validate failed: 0x{:08x}", vh as u32)),
        };
        check_op_status(val_op.as_ptr(), "validation")?;
        Ok(blob_bytes(src.as_ptr()))
    }

    /// Compiles HLSL source with `-T <target> -E <entry> -O3`.
    pub fn compile_hlsl(&self, hlsl: &str, target: &str, entry: &str) -> Result<Vec<u8>, String> {
        let comp: ComPtr<IDxcCompiler3> = self.create_instance(
            self.create_comp,
            &CLSID_DXC_COMPILER,
            &IID_IDXC_COMPILER3,
            "IDxcCompiler3",
        )?;
        let buf = DxcBuffer {
            ptr: hlsl.as_ptr() as *const c_void,
            size: hlsl.len(),
            encoding: DXC_CP_UTF8,
        };
        let a_t: Vec<u16> = "-T\0".encode_utf16().collect();
        let a_target: Vec<u16> = target.encode_utf16().chain(Some(0)).collect();
        let a_e: Vec<u16> = "-E\0".encode_utf16().collect();
        let a_entry: Vec<u16> = entry.encode_utf16().chain(Some(0)).collect();
        let a_o3: Vec<u16> = "-O3\0".encode_utf16().collect();
        let args = [
            a_t.as_ptr(),
            a_target.as_ptr(),
            a_e.as_ptr(),
            a_entry.as_ptr(),
            a_o3.as_ptr(),
        ];
        let mut res_raw: *mut c_void = ptr::null_mut();
        // SAFETY: `comp`, `buf`, and all UTF-16 argument slices remain live throughout `Compile`.
        let hr = unsafe {
            ((*(*comp.as_ptr()).vtbl).compile)(
                comp.as_ptr() as *mut c_void,
                &buf,
                args.as_ptr(),
                args.len() as u32,
                ptr::null_mut(),
                &IID_IDXC_RESULT,
                &mut res_raw,
            )
        };
        // SAFETY: `res_raw` is an owning pointer returned by `Compile` (or null).
        let res = unsafe { ComPtr::from_raw(res_raw as *mut IDxcOperationResult) };
        let res = match res {
            Some(r) if hr >= 0 => r,
            _ => return Err(format!("Compile failed: 0x{:08x}", hr as u32)),
        };
        let blob = get_op_result_blob(res.as_ptr(), "compile")?;
        Ok(blob_bytes(blob.as_ptr()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn candidate_dirs_follow_priority_order_1_to_5() {
        let env = PathBuf::from(r"C:\test\env_dxc");
        let module = PathBuf::from(r"C:\test\module_dir");
        let exe = PathBuf::from(r"C:\test\exe_dir");
        let loaded = PathBuf::from(r"C:\test\loaded_dxc_dir");
        let refs = PathBuf::from(r"refs\mesh-hybrid-cpp\third_party\dxc");
        let kits = PathBuf::from(r"C:\test\Windows Kits\10\bin\10.0.26100.0\x64");
        let fallback = vec![refs.clone(), kits.clone()];

        let got = build_candidate_dirs(
            Some(&env),
            Some(&module),
            Some(&exe),
            Some(&loaded),
            &fallback,
        );
        assert_eq!(got, vec![env, module, exe, loaded, refs, kits]);
    }

    #[test]
    fn candidate_dirs_ignore_empty_and_duplicate_paths() {
        let same = PathBuf::from(r"C:\test\dxc");
        let loaded = PathBuf::from(r"C:\test\loaded");
        let got = build_candidate_dirs(
            Some(Path::new("")),
            Some(&same),
            None,
            Some(&loaded),
            &[
                PathBuf::new(),
                PathBuf::from(r"C:\Test\DXC"),
                same.clone(),
                PathBuf::from(r"c:/test/loaded"),
            ],
        );
        assert_eq!(got, vec![same, loaded]);
    }
}
