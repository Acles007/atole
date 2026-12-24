//! Loading a prepared image as a real Windows module and binding it.
//!
//! Ported from `refs/vodka` `crates/larp-loader/src/windows.rs` (v0.9.2),
//! keeping only the Hito 2 bootstrap subset (no hooks, thread notifications,
//! or console-instruction patching).

use std::collections::HashSet;
use std::ffi::{CString, c_void};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicU64;

use windows_sys::Win32::Foundation::HMODULE;
use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryExW};
use windows_sys::Win32::System::Memory::{
    PAGE_PROTECTION_FLAGS, PAGE_READWRITE, VirtualProtect,
};

use crate::pe::{ImageInfo, ImportSymbol};

use super::prepare::{PreparedImage, prepare};
use super::resolve::{
    BindReport, ImportResolver, Provenance, Resolution, plan_bindings_detailed,
};
use super::thunks::{ImportSite, ThunkBlock, UnimplementedPolicy};
use super::tls;
use super::{DLL_PROCESS_ATTACH, DLL_PROCESS_DETACH, LoaderError};

/// A title image mapped into this process. A clone names the same mapping
/// (no reference of its own): unload one copy only.
#[derive(Debug, Clone)]
pub struct LoadedImage {
    module: usize,
    path: PathBuf,
    info: ImageInfo,
}

/// Writes the prepared copy into `dir` and maps it with the Windows loader.
///
/// `dir` receives derived game data, so it must be outside the repository.
pub fn load(prepared: &PreparedImage, dir: &Path) -> Result<LoadedImage, LoaderError> {
    crate::policy::ensure_outside_repo(dir)?;
    std::fs::create_dir_all(dir)
        .map_err(|err| LoaderError::Load(format!("creating {}: {err}", dir.display())))?;
    let path = dir.join(prepared.file_name());
    write_if_changed(&path, &prepared.bytes)?;

    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(Some(0))
        .collect();
    // SAFETY: `wide` is a NUL-terminated path; the prepared image has no
    // entry point and no imports, so the Windows loader runs no title code.
    let module = unsafe { LoadLibraryExW(wide.as_ptr(), std::ptr::null_mut(), 0) };
    if module.is_null() {
        return Err(LoaderError::Load(format!(
            "LoadLibraryExW({}) failed: {}{}",
            path.display(),
            std::io::Error::last_os_error(),
            if prepared.info.has_relocations {
                ""
            } else {
                " (image has no relocations; its preferred base may be taken)"
            }
        )));
    }
    let loaded = LoadedImage {
        module: module as usize,
        path,
        info: prepared.info.clone(),
    };
    // A DLL indexes its TLS properly; only an exe assumes index 0.
    if !loaded.info.is_dll() {
        // SAFETY: just mapped, and no title code has run.
        let patched = unsafe { tls::redirect(loaded.base(), &loaded.info) }?;
        if patched > 0 {
            crate::logging::debug(format_args!(
                "static TLS redirected loads={patched}"
            ));
        }
    }
    crate::logging::debug(format_args!(
        "image mapped base={:#x} preferred={:#x} path={}",
        loaded.base(),
        loaded.info.image_base,
        loaded.path.display()
    ));
    crate::loader::threads::mapped(&loaded);
    Ok(loaded)
}

/// Maps the DLLs the title ships in `title_dir` that `main` imports,
/// directly or through each other, in initialisation order (dependencies
/// first). Only DLL names `wanted` accepts are considered, so DLLs the host
/// or our runtime provide stay with them. Imports are not bound.
pub fn load_title_dlls(
    main: &ImageInfo,
    title_dir: &Path,
    cache_dir: &Path,
    wanted: &dyn Fn(&str) -> bool,
) -> Result<Vec<(String, LoadedImage)>, LoaderError> {
    let mut loaded = Vec::new();
    let dirs = (title_dir, cache_dir);
    map_imports(main, dirs, wanted, &mut HashSet::new(), &mut loaded)?;
    Ok(loaded)
}

/// Maps the DLL `name` from `title_dir` like [`load_title_dlls`] does, with
/// the title DLLs it imports (dependencies first, `name` last); empty if
/// `wanted` refuses it or the folder has no such file. For DLLs a title
/// loads itself; `wanted` must refuse those already mapped.
pub fn load_title_dll(
    name: &str,
    title_dir: &Path,
    cache_dir: &Path,
    wanted: &dyn Fn(&str) -> bool,
) -> Result<Vec<(String, LoadedImage)>, LoaderError> {
    let mut loaded = Vec::new();
    let dirs = (title_dir, cache_dir);
    map_dll(name, dirs, wanted, &mut HashSet::new(), &mut loaded)?;
    Ok(loaded)
}

fn map_imports(
    info: &ImageInfo,
    dirs: (&Path, &Path),
    wanted: &dyn Fn(&str) -> bool,
    seen: &mut HashSet<String>,
    loaded: &mut Vec<(String, LoadedImage)>,
) -> Result<(), LoaderError> {
    for module in info.imports.iter().chain(&info.delay_imports) {
        map_dll(&module.dll, dirs, wanted, seen, loaded)?;
    }
    Ok(())
}

fn map_dll(
    name: &str,
    dirs: (&Path, &Path),
    wanted: &dyn Fn(&str) -> bool,
    seen: &mut HashSet<String>,
    loaded: &mut Vec<(String, LoadedImage)>,
) -> Result<(), LoaderError> {
    let name = name.to_ascii_lowercase();
    if !seen.insert(name.clone()) || !wanted(&name) {
        return Ok(());
    }
    let Some(path) = resolve_title_dll_path(&name, dirs.0) else {
        return Ok(());
    };
    let original = std::fs::read(&path)
        .map_err(|err| LoaderError::Load(format!("reading {}: {err}", path.display())))?;
    let prepared = prepare(&original)
        .map_err(|err| LoaderError::Load(format!("preparing {}: {err}", path.display())))?;
    let image = load(&prepared, dirs.1)
        .map_err(|err| LoaderError::Load(format!("loading {}: {err}", path.display())))?;
    map_imports(&image.info, dirs, wanted, seen, loaded)?;
    loaded.push((name, image));
    Ok(())
}

/// Finds `name` in `title_dir`, falling back to a case-insensitive scan so
/// mixed-case imports resolve on any filesystem.
fn resolve_title_dll_path(name: &str, title_dir: &Path) -> Option<PathBuf> {
    let direct = title_dir.join(name);
    if direct.is_file() {
        return Some(direct);
    }
    let entries = std::fs::read_dir(title_dir).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        if entry.file_name().to_string_lossy().eq_ignore_ascii_case(name) {
            return Some(path);
        }
    }
    None
}

/// Resolves through `inner`, then through the exports of the title's DLLs.
pub struct WithTitleDlls<'a> {
    pub inner: &'a dyn ImportResolver,
    pub dlls: &'a [(String, LoadedImage)],
}

impl ImportResolver for WithTitleDlls<'_> {
    fn resolve(&self, dll: &str, symbol: &ImportSymbol) -> Resolution {
        let found = self.inner.resolve(dll, symbol);
        if found != Resolution::Missing {
            return found;
        }
        self.dlls
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(dll))
            .and_then(|(_, image)| image.export_symbol(symbol))
            .map_or(Resolution::Missing, |address| Resolution::Found {
                address,
                provenance: Provenance::Title,
            })
    }
}

fn write_if_changed(path: &Path, bytes: &[u8]) -> Result<(), LoaderError> {
    if std::fs::read(path).is_ok_and(|existing| existing == bytes) {
        return Ok(());
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, bytes)
        .map_err(|err| LoaderError::Load(format!("writing {}: {err}", tmp.display())))?;
    std::fs::rename(&tmp, path).map_err(|err| {
        LoaderError::Load(format!(
            "renaming {} to {}: {err}",
            tmp.display(),
            path.display()
        ))
    })?;
    Ok(())
}

impl LoadedImage {
    pub fn base(&self) -> usize {
        self.module
    }

    /// Parsed from the original image (imports, entry point, TLS callbacks).
    pub fn info(&self) -> &ImageInfo {
        &self.info
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Address of an export of the image, if it has one by that name.
    pub fn export(&self, name: &str) -> Option<usize> {
        let name = CString::new(name).ok()?;
        // SAFETY: valid module handle and NUL-terminated name.
        unsafe { GetProcAddress(self.module as HMODULE, name.as_ptr().cast()) }
            .map(|function| function as *const () as usize)
    }

    /// Address of an export, by name or ordinal.
    pub fn export_symbol(&self, symbol: &ImportSymbol) -> Option<usize> {
        match symbol {
            ImportSymbol::Name { name, .. } => self.export(name),
            ImportSymbol::Ordinal(ordinal) => {
                // SAFETY: MAKEINTRESOURCE-style ordinal lookup on a valid module.
                unsafe { GetProcAddress(self.module as HMODULE, *ordinal as usize as *const u8) }
                    .map(|function| function as *const () as usize)
            }
        }
    }

    /// Fills every IAT slot of the image.
    ///
    /// Each import goes to `resolver`; whatever it cannot resolve gets an
    /// unimplemented-import stub that behaves according to `policy`.
    pub fn bind_imports(
        &self,
        resolver: &dyn ImportResolver,
        policy: UnimplementedPolicy,
    ) -> Result<BindReport, LoaderError> {
        let (mut slots, report, missing) = plan_bindings_detailed(&self.info, resolver);
        if !missing.is_empty() {
            let mut block = ThunkBlock::new(missing.len())?;
            for entry in missing {
                let site: &'static ImportSite = Box::leak(Box::new(ImportSite {
                    dll: entry.dll,
                    symbol: entry.symbol.to_string(),
                    policy,
                    calls: AtomicU64::new(0),
                }));
                let stub = block.emit(site)?;
                slots.push((entry.slot_rva, stub));
            }
            block.seal()?;
        }
        self.write_slots(&slots)?;
        Ok(report)
    }

    /// Protects and restores each slot on its own: import tables can sit in
    /// sections with different protections (delay-load tables in `.didat`).
    fn write_slots(&self, slots: &[(u32, usize)]) -> Result<(), LoaderError> {
        let slot_size = std::mem::size_of::<u64>();
        for &(rva, address) in slots {
            let end = u64::from(rva)
                .checked_add(slot_size as u64)
                .ok_or_else(|| LoaderError::Slot(format!("IAT slot RVA {rva:#x} overflows")))?;
            if end > u64::from(self.info.size_of_image) {
                return Err(LoaderError::Slot(format!(
                    "IAT slot RVA {rva:#x} is outside the image"
                )));
            }
            let slot_addr = self.base().checked_add(rva as usize).ok_or_else(|| {
                LoaderError::Slot(format!("IAT slot RVA {rva:#x} overflows the image base"))
            })?;
            if !slot_addr.is_multiple_of(8) {
                return Err(LoaderError::Slot(format!(
                    "IAT slot RVA {rva:#x} is not 8-byte aligned"
                )));
            }
            let slot = slot_addr as *mut u64;
            let mut old: PAGE_PROTECTION_FLAGS = 0;
            // SAFETY: the slot is inside the mapped image and 8-byte aligned.
            if unsafe {
                VirtualProtect(
                    slot as *const c_void,
                    slot_size,
                    PAGE_READWRITE,
                    &mut old,
                )
            } == 0
            {
                return Err(LoaderError::Slot(format!(
                    "VirtualProtect(IAT slot {rva:#x}) failed: {}",
                    std::io::Error::last_os_error()
                )));
            }
            // SAFETY: inside the image, now writable and aligned.
            unsafe { slot.write_volatile(address as u64) };
            let restore = old;
            let mut ignored: PAGE_PROTECTION_FLAGS = 0;
            // SAFETY: restoring the protection we just changed.
            unsafe {
                VirtualProtect(slot as *const c_void, slot_size, restore, &mut ignored);
            }
        }
        Ok(())
    }

    /// Calls the image's TLS callbacks with `reason` (e.g. `DLL_PROCESS_ATTACH`).
    ///
    /// # Safety
    /// Runs title code. Imports must be bound first.
    pub unsafe fn run_tls_callbacks(&self, reason: u32) {
        // SAFETY: forwarded from the caller.
        unsafe { self.tls_callbacks(reason, std::ptr::null_mut()) }
    }

    /// # Safety
    /// See [`Self::run_tls_callbacks`].
    unsafe fn tls_callbacks(&self, reason: u32, reserved: *mut c_void) {
        let Some(tls) = &self.info.tls else {
            return;
        };
        type TlsCallback = unsafe extern "system" fn(*mut c_void, u32, *mut c_void);
        for &rva in &tls.callback_rvas {
            if u64::from(rva) >= u64::from(self.info.size_of_image) {
                crate::logging::warn(format_args!(
                    "skipping TLS callback outside image rva={rva:#x}"
                ));
                continue;
            }
            let Some(address) = self.base().checked_add(rva as usize) else {
                continue;
            };
            // SAFETY: the RVA came from the image's own TLS directory and
            // points into the mapped image's executable code.
            let callback: TlsCallback = unsafe { std::mem::transmute(address) };
            // SAFETY: the caller guarantees imports are bound and title code
            // may run.
            unsafe { callback(self.module as HMODULE, reason, reserved) };
        }
    }

    /// Initialises a DLL as the Windows loader would: its TLS callbacks,
    /// then `DllMain(DLL_PROCESS_ATTACH)`.
    ///
    /// # Safety
    /// Runs title code. Imports must be bound first, and the DLLs this one
    /// depends on attached.
    pub unsafe fn attach(&self) -> Result<(), LoaderError> {
        // SAFETY: forwarded from the caller.
        if unsafe { self.notify(DLL_PROCESS_ATTACH, true, std::ptr::null_mut()) } == Some(0) {
            return Err(LoaderError::Load(format!(
                "DllMain returned FALSE for {}",
                self.path.display()
            )));
        }
        crate::loader::threads::attached(self.base());
        Ok(())
    }

    /// `DLL_PROCESS_DETACH` as `FreeLibrary` sends it (TLS callbacks, then
    /// `DllMain`).
    ///
    /// # Safety
    /// Runs title code. The image must have been attached (or its attach
    /// failed), and no other thread may be using it.
    pub unsafe fn detach(&self) {
        crate::loader::threads::detached(self.base());
        // SAFETY: forwarded from the caller.
        unsafe { self.notify(DLL_PROCESS_DETACH, true, std::ptr::null_mut()) };
    }

    /// Runs the image's TLS callbacks with `reason`, then, if `dll_main` and
    /// the image is a DLL with an entry point, its `DllMain`, whose result
    /// is returned.
    ///
    /// # Safety
    /// Runs title code. Imports must be bound first.
    pub(crate) unsafe fn notify(
        &self,
        reason: u32,
        dll_main: bool,
        reserved: *mut c_void,
    ) -> Option<i32> {
        // SAFETY: forwarded from the caller.
        unsafe { self.tls_callbacks(reason, reserved) };
        if !dll_main || !self.info.is_dll() || self.info.entry_rva == 0 {
            return None;
        }
        type DllMain = unsafe extern "system" fn(*mut c_void, u32, *mut c_void) -> i32;
        let address = self.base().checked_add(self.info.entry_rva as usize)?;
        // SAFETY: the entry RVA came from the original image header and
        // points into the mapped image's executable code.
        let main: DllMain = unsafe { std::mem::transmute(address) };
        // SAFETY: forwarded from the caller; imports are bound.
        Some(unsafe { main(self.module as HMODULE, reason, reserved) })
    }

    /// Starts the title: on a new thread with the stack size from the image
    /// header, attaches `dlls` in order (see [`Self::attach`]), runs the
    /// image's TLS callbacks (`DLL_PROCESS_ATTACH`), then its original entry
    /// point. `on_start` runs first on that thread, before any title code.
    /// Returns the thread so the caller can join it.
    ///
    /// # Safety
    /// Runs title code. Imports of the image and of `dlls` must be bound.
    pub unsafe fn spawn_main(
        self: Arc<Self>,
        dlls: Vec<(String, LoadedImage)>,
        on_start: fn(),
    ) -> Result<std::thread::JoinHandle<Result<u32, LoaderError>>, LoaderError> {
        if self.info.entry_rva == 0 {
            return Err(LoaderError::Load(format!(
                "image has no entry point: {}",
                self.path.display()
            )));
        }
        let stack = usize::try_from(self.info.stack_reserve)
            .unwrap_or(usize::MAX)
            .max(1 << 20);
        std::thread::Builder::new()
            .name("title-main".to_owned())
            .stack_size(stack)
            .spawn(move || -> Result<u32, LoaderError> {
                on_start();
                crate::logging::info(format_args!(
                    "stage=title_main_thread_started tid={}",
                    unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() }
                ));
                for (name, dll) in &dlls {
                    // SAFETY: forwarded from the caller of `spawn_main`; the
                    // DLLs are attached in dependency order.
                    if let Err(err) = unsafe { dll.attach() } {
                        return Err(LoaderError::Load(format!("attaching {name}: {err}")));
                    }
                }
                // SAFETY: forwarded from the caller of `spawn_main`.
                unsafe { self.run_tls_callbacks(DLL_PROCESS_ATTACH) };
                crate::loader::threads::attached(self.base());
                crate::loader::threads::notify_current_thread_attach();
                if let Some(block) = tls::current_thread_block() {
                    // SAFETY: the title TLS block is at least 0x1480 bytes.
                    let (var, vt) = unsafe {
                        let var = *((block + 0x12a8) as *const usize);
                        let vt = if var != 0 {
                            *(var as *const usize)
                        } else {
                            0
                        };
                        (var, vt)
                    };
                    crate::logging::info(format_args!(
                        "stage=title_main_tls block=0x{block:x} var12a8=0x{var:x} vtable=0x{vt:x}"
                    ));
                }
                let entry_addr = self
                    .base()
                    .checked_add(self.info.entry_rva as usize)
                    .ok_or_else(|| {
                        LoaderError::Load("entry point address overflow".to_owned())
                    })?;
                type Entry = unsafe extern "system" fn(*mut c_void) -> u32;
                // SAFETY: the entry RVA came from the original image header
                // and points into the mapped image's executable code.
                let entry: Entry = unsafe { std::mem::transmute(entry_addr) };
                // SAFETY: forwarded from the caller of `spawn_main`.
                Ok(unsafe { entry(std::ptr::null_mut()) })
            })
            .map_err(|err| {
                LoaderError::Thread(format!("spawning title main thread: {err}"))
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn load_refuses_cache_dir_inside_repo() {
        let prepared = PreparedImage {
            info: ImageInfo::default(),
            bytes: Vec::new(),
            original_hash: [0u8; 16],
        };
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target-atole-loader-policy-test-should-not-exist");
        let err = load(&prepared, &dir).unwrap_err();
        assert!(matches!(err, LoaderError::Policy(_)), "{err}");
        assert!(!dir.exists());
    }

    #[test]
    fn load_title_dll_skips_unwanted_and_missing_files() {
        let base = std::env::temp_dir().join(format!(
            "atole-core-loader-title-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let title_dir = base.join("title");
        let cache_dir = base.join("cache");
        std::fs::create_dir_all(&title_dir).unwrap();

        let unwanted = load_title_dll("not-wanted.dll", &title_dir, &cache_dir, &|_| false)
            .unwrap();
        assert!(unwanted.is_empty());
        let missing = load_title_dll("missing.dll", &title_dir, &cache_dir, &|_| true)
            .unwrap();
        assert!(missing.is_empty());

        let _ = std::fs::remove_dir_all(&base);
    }
}
