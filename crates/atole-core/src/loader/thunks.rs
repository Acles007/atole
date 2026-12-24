//! Stubs for imports nobody implements yet.
//!
//! Each unresolved import gets 32 bytes of generated x86-64 code:
//!
//! ```text
//! mov rcx, <&'static ImportSite>   ; 48 B9 imm64
//! mov rax, <unimplemented_import>  ; 48 B8 imm64
//! jmp rax                          ; FF E0
//! ```
//!
//! Ported from `refs/vodka` `crates/larp-loader/src/thunks.rs` (v0.9.2).

use std::sync::atomic::{AtomicU64, Ordering};

use windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache;
use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEM_RESERVE, PAGE_EXECUTE_READ, PAGE_READWRITE, PAGE_PROTECTION_FLAGS, VirtualAlloc,
    VirtualProtect,
};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

use super::LoaderError;

/// What an unimplemented import does when called.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UnimplementedPolicy {
    /// Log and trap loudly: silently continuing usually crashes later and
    /// further from the cause.
    #[default]
    Trap,
    /// Log once per import and return 0. Useful to push through bring-up.
    ReturnZero,
}

/// Identifies one unresolved import. Leaked: lives as long as the process.
#[derive(Debug)]
pub struct ImportSite {
    pub dll: String,
    pub symbol: String,
    pub policy: UnimplementedPolicy,
    pub calls: AtomicU64,
}

extern "system" fn unimplemented_import(site: &'static ImportSite) -> u64 {
    let previous = site.calls.fetch_add(1, Ordering::Relaxed);
    let first = previous == 0;
    match site.policy {
        UnimplementedPolicy::ReturnZero => {
            if first {
                crate::logging::warn(format_args!(
                    "unimplemented_import dll={} symbol={} policy=return_zero",
                    site.dll, site.symbol
                ));
            }
            0
        }
        UnimplementedPolicy::Trap => {
            if first {
                crate::logging::warn(format_args!(
                    "unimplemented_import dll={} symbol={} policy=trap",
                    site.dll, site.symbol
                ));
            }
            crate::logging::error(format_args!(
                "unimplemented_import dll={} symbol={} policy=trap calls={} aborting",
                site.dll,
                site.symbol,
                previous.saturating_add(1)
            ));
            std::process::abort();
        }
    }
}

/// Size of one stub slot in bytes.
pub(crate) const THUNK_SIZE: usize = 32;

fn handler_addr() -> usize {
    let handler: extern "system" fn(&'static ImportSite) -> u64 = unimplemented_import;
    handler as *const () as usize
}

/// Pure encoding of one stub slot: `mov rcx, site; mov rax, handler; jmp rax`
/// padded with `int3` bytes.
pub fn stub_bytes(site_addr: usize, handler_addr: usize) -> [u8; THUNK_SIZE] {
    let mut code = [0xCC_u8; THUNK_SIZE]; // int3 padding
    code[0..2].copy_from_slice(&[0x48, 0xB9]);
    code[2..10].copy_from_slice(&(site_addr as u64).to_le_bytes());
    code[10..12].copy_from_slice(&[0x48, 0xB8]);
    code[12..20].copy_from_slice(&(handler_addr as u64).to_le_bytes());
    code[20..22].copy_from_slice(&[0xFF, 0xE0]);
    code
}

/// Executable memory holding one stub per unresolved import.
pub(crate) struct ThunkBlock {
    base: *mut u8,
    len: usize,
    used: usize,
}

impl ThunkBlock {
    /// Reserves room for `count` stubs (writable until [`Self::seal`]).
    pub(crate) fn new(count: usize) -> Result<Self, LoaderError> {
        let raw = count
            .max(1)
            .checked_mul(THUNK_SIZE)
            .ok_or_else(|| LoaderError::Load("import stub count overflow".to_owned()))?;
        let len = raw
            .checked_add(4095)
            .map(|n| n & !4095)
            .ok_or_else(|| LoaderError::Load("import stub allocation size overflow".to_owned()))?;
        // SAFETY: fresh anonymous allocation; no existing memory is touched.
        let base = unsafe {
            VirtualAlloc(
                std::ptr::null(),
                len,
                MEM_COMMIT | MEM_RESERVE,
                PAGE_READWRITE,
            )
        } as *mut u8;
        if base.is_null() {
            return Err(LoaderError::Io(std::io::Error::last_os_error()));
        }
        Ok(Self {
            base,
            len,
            used: 0,
        })
    }

    /// Emits a stub for `site` and returns its address.
    pub(crate) fn emit(&mut self, site: &'static ImportSite) -> Result<usize, LoaderError> {
        let end = self
            .used
            .checked_add(THUNK_SIZE)
            .ok_or_else(|| LoaderError::Load("import stub block is full".to_owned()))?;
        if end > self.len {
            return Err(LoaderError::Load("import stub block is full".to_owned()));
        }
        let code = stub_bytes(site as *const ImportSite as usize, handler_addr());
        // SAFETY: `used + THUNK_SIZE <= len`, and the block is still writable.
        let at = unsafe {
            let at = self.base.add(self.used);
            std::ptr::copy_nonoverlapping(code.as_ptr(), at, THUNK_SIZE);
            at
        };
        self.used = end;
        Ok(at as usize)
    }

    /// Makes the block read+execute. The block is intentionally leaked: title
    /// code may hold these addresses for the life of the process.
    pub(crate) fn seal(self) -> Result<(), LoaderError> {
        let mut old: PAGE_PROTECTION_FLAGS = 0;
        // SAFETY: `base..base+len` is the allocation made in `new`.
        let ok = unsafe {
            VirtualProtect(
                self.base as *const std::ffi::c_void,
                self.len,
                PAGE_EXECUTE_READ,
                &mut old,
            )
        };
        if ok == 0 {
            return Err(LoaderError::Io(std::io::Error::last_os_error()));
        }
        // SAFETY: flushing our own process's instruction cache for our own block.
        unsafe {
            FlushInstructionCache(
                GetCurrentProcess(),
                self.base as *const std::ffi::c_void,
                self.len,
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stub_encoding_matches_x64_thunk_layout() {
        let site = 0x1122_3344_5566_7788usize;
        let handler = 0x99AA_BBCC_DDEE_FF00usize;
        let code = stub_bytes(site, handler);
        assert_eq!(code.len(), 32);
        assert_eq!(&code[0..2], &[0x48, 0xB9]);
        assert_eq!(&code[2..10], &(site as u64).to_le_bytes());
        assert_eq!(&code[10..12], &[0x48, 0xB8]);
        assert_eq!(&code[12..20], &(handler as u64).to_le_bytes());
        assert_eq!(&code[20..22], &[0xFF, 0xE0]);
        assert!(code[22..].iter().all(|&b| b == 0xCC));
        assert_eq!(UnimplementedPolicy::default(), UnimplementedPolicy::Trap);
        assert_ne!(UnimplementedPolicy::ReturnZero, UnimplementedPolicy::Trap);
        assert_ne!(handler_addr(), 0);
    }
}
