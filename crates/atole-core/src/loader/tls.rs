//! Static TLS of an executable mapped as a DLL.
//!
//! An exe always gets TLS index 0, so title code reaches its thread-local
//! block as `mov r64, gs:[0x58]` (the thread's TLS array) followed by
//! `[r64]`, without reading `_tls_index`. Mapped as a DLL, the image gets
//! another index. Every such load is turned into a call to a thunk that
//! yields `&array[index]` instead, and the image's `_tls_index` (which CRT
//! code does read, and adds to the array pointer) is set to 0.
//!
//! Ported from `refs/vodka` `crates/larp-loader/src/tls.rs` (v0.9.2).

use std::ffi::c_void;
use std::sync::atomic::{AtomicU32, Ordering};

use windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache;
use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEM_RESERVE, PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE, PAGE_PROTECTION_FLAGS,
    PAGE_READWRITE, VirtualAlloc, VirtualProtect,
};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

use crate::pe::ImageInfo;

use super::LoaderError;

const SCN_MEM_EXECUTE: u32 = 0x2000_0000;
const TLS64_ADDRESS_OF_INDEX: usize = 16;
/// `mov r64, gs:[0x58]` is `65 REX 8B ModRM 25 58 00 00 00`.
const LOAD_LEN: usize = 9;
const THUNK_SIZE: usize = 32;

/// The TLS index the OS gave the title's image (`u32::MAX`: none yet).
static TITLE_INDEX: AtomicU32 = AtomicU32::new(u32::MAX);

/// The slot of the thread's TLS array that holds the title's static TLS
/// block (`gs:[0x58]` then `[index]`): what the title's `[gs:58h][0]`
/// reads once its loads are redirected. `None` before the image is mapped,
/// or if it has no static TLS.
pub fn title_tls_index() -> Option<u32> {
    let index = TITLE_INDEX.load(Ordering::Relaxed);
    (index != u32::MAX).then_some(index)
}

/// The current thread's title static TLS block pointer, when mapped.
pub fn current_thread_block() -> Option<usize> {
    let index = title_tls_index()? as usize;
    let mut array: usize = 0;
    // SAFETY: reads the TEB ThreadLocalStoragePointer for this thread.
    unsafe {
        std::arch::asm!("mov {}, gs:[0x58]", out(reg) array, options(nostack, readonly));
    }
    if array == 0 {
        return None;
    }
    // SAFETY: the TLS array has a slot for every module TLS index.
    let block = unsafe { *((array + index * 8) as *const usize) };
    (block != 0).then_some(block)
}

/// Redirects the image's TLS-array loads if the OS gave it an index other
/// than 0. Returns the number of loads patched.
///
/// # Safety
/// `base` is the image `info` describes, mapped and not yet running.
pub(crate) unsafe fn redirect(base: usize, info: &ImageInfo) -> Result<usize, LoaderError> {
    let Some(tls) = &info.tls else {
        return Ok(0);
    };
    let directory_at = base
        .checked_add(tls.directory_rva as usize)
        .and_then(|at| at.checked_add(TLS64_ADDRESS_OF_INDEX))
        .ok_or_else(|| LoaderError::Load("TLS directory address overflow".to_owned()))?;
    // SAFETY: the TLS directory is part of the mapped image; the OS relocated
    // its pointer fields and wrote the static TLS index.
    let index_ptr = unsafe { (directory_at as *const usize).read() } as *const u32;
    if index_ptr.is_null() {
        return Err(LoaderError::Load(
            "TLS AddressOfIndex pointer is null".to_owned(),
        ));
    }
    // SAFETY: `AddressOfIndex` points into the image's writable data area.
    let index = unsafe { index_ptr.read() };
    TITLE_INDEX.store(index, Ordering::Relaxed);
    if index == 0 {
        return Ok(0);
    }
    let thunks = thunks(near(base, info.size_of_image as usize)?, index)?;
    let mut patched = 0;
    for section in info
        .sections
        .iter()
        .filter(|s| s.characteristics & SCN_MEM_EXECUTE != 0)
    {
        let len = section.virtual_size as usize;
        if len == 0 {
            continue;
        }
        let start = base
            .checked_add(section.rva as usize)
            .ok_or_else(|| LoaderError::Load("code section address overflow".to_owned()))?;
        let mut old: PAGE_PROTECTION_FLAGS = 0;
        // SAFETY: the section is part of the mapped image.
        if unsafe {
            VirtualProtect(
                start as *const c_void,
                len,
                PAGE_EXECUTE_READWRITE,
                &mut old,
            )
        } == 0
        {
            return Err(LoaderError::Io(std::io::Error::last_os_error()));
        }
        // SAFETY: writable now, and no title code runs yet.
        let code = unsafe { std::slice::from_raw_parts_mut(start as *mut u8, len) };
        patched += patch(code, start, thunks);
        let restore = old;
        let mut ignored: PAGE_PROTECTION_FLAGS = 0;
        // SAFETY: restoring the protection we changed and flushing our own code.
        unsafe {
            VirtualProtect(start as *const c_void, len, restore, &mut ignored);
            FlushInstructionCache(GetCurrentProcess(), start as *const c_void, len);
        }
    }
    // SAFETY: see `index_ptr`; `.data` is writable and the index is ours.
    unsafe { (index_ptr as *mut u32).write(0) };
    crate::logging::debug(format_args!(
        "static TLS: redirected index={index} patched={patched}"
    ));
    Ok(patched)
}

/// Rewrites each `mov r64, gs:[0x58]` in `code` (at address `at`) as
/// `call thunks[r]; nop4`. `thunks` must be within 2 GiB of `code`.
pub(crate) fn patch(code: &mut [u8], at: usize, thunks: usize) -> usize {
    let mut count = 0;
    let mut i = 0;
    while i + LOAD_LEN <= code.len() {
        let c = &code[i..i + LOAD_LEN];
        let rex = c[1];
        let reg = usize::from((c[3] >> 3) & 7) | if rex & 4 != 0 { 8 } else { 0 };
        // Shortcut: a byte match, not a decode.
        if c[0] == 0x65
            && (rex == 0x48 || rex == 0x4C)
            && c[2] == 0x8B
            && c[3] & 0xC7 == 0x04
            && c[4..] == [0x25, 0x58, 0, 0, 0]
            && reg != 4
        {
            let target = thunks.wrapping_add(reg * THUNK_SIZE);
            let next = at.wrapping_add(i + 5);
            let rel = target.wrapping_sub(next) as i32;
            code[i] = 0xE8;
            code[i + 1..i + 5].copy_from_slice(&rel.to_le_bytes());
            code[i + 5..i + 9].copy_from_slice(&[0x0F, 0x1F, 0x40, 0x00]);
            count += 1;
            i += LOAD_LEN;
        } else {
            i += 1;
        }
    }
    count
}

/// Pure encoding of one TLS redirect thunk: `mov r, gs:[0x58];
/// lea r, [r + index * 8]; ret` (flags untouched, like the load it replaces).
fn thunk_code(reg: u8, index: u32) -> Result<Vec<u8>, LoaderError> {
    debug_assert!(reg < 16);
    let disp = index
        .checked_mul(8)
        .ok_or_else(|| LoaderError::Load("TLS index displacement overflow".to_owned()))?
        .to_le_bytes();
    let (r, low) = (reg >> 3, reg & 7);
    let mut code = vec![
        0x65,
        0x48 | r << 2,
        0x8B,
        low << 3 | 4,
        0x25,
        0x58,
        0,
        0,
        0,
    ];
    code.extend([0x48 | r << 2 | r, 0x8D, 0x80 | low << 3 | low]);
    if low == 4 {
        code.push(0x24); // SIB: [r12 + disp32]
    }
    code.extend(disp);
    code.push(0xC3);
    Ok(code)
}

/// Fills `block` with one thunk per register: `mov r, gs:[0x58];
/// lea r, [r + index * 8]; ret` (flags untouched, like the load it replaces).
fn thunks(block: *mut u8, index: u32) -> Result<usize, LoaderError> {
    for reg in 0..16u8 {
        let code = thunk_code(reg, index)?;
        if code.len() > THUNK_SIZE {
            return Err(LoaderError::Load("TLS thunk exceeds slot".to_owned()));
        }
        // SAFETY: `block` holds 16 slots of `THUNK_SIZE` bytes and is still
        // writable.
        unsafe {
            std::ptr::copy_nonoverlapping(
                code.as_ptr(),
                block.add(usize::from(reg) * THUNK_SIZE),
                code.len(),
            );
        }
    }
    let mut old: PAGE_PROTECTION_FLAGS = 0;
    // SAFETY: `block` is our allocation of one page.
    if unsafe {
        VirtualProtect(
            block as *const c_void,
            4096,
            PAGE_EXECUTE_READ,
            &mut old,
        )
    } == 0
    {
        return Err(LoaderError::Io(std::io::Error::last_os_error()));
    }
    Ok(block as usize)
}

/// One writable page within `rel32` reach of `[base, base + size)`. Leaked:
/// title code calls into it for the life of the process.
pub(crate) fn near(base: usize, size: usize) -> Result<*mut u8, LoaderError> {
    near_block(base, size, 4096)
}

/// `len` writable, zeroed bytes within `rel32` reach of `[base, base +
/// size)`, leaked like [`near`]'s page.
pub(crate) fn near_block(base: usize, size: usize, len: usize) -> Result<*mut u8, LoaderError> {
    const GRANULE: usize = 0x1_0000;
    // The search spans 1 GiB each side, so every call site stays in reach.
    if size >= 1 << 30 {
        return Err(LoaderError::Load(
            "image too large for a page of ours within rel32 reach".to_owned(),
        ));
    }
    let image_end = base
        .checked_add(size)
        .ok_or_else(|| LoaderError::Load("image address range overflow".to_owned()))?;
    let above = align_up(image_end, GRANULE)
        .ok_or_else(|| LoaderError::Load("image address alignment overflow".to_owned()))?;
    let aligned_len = align_up(len, GRANULE)
        .ok_or_else(|| LoaderError::Load("allocation size overflow".to_owned()))?;
    for k in 0..(1usize << 14) {
        let step = k * GRANULE;
        let below = aligned_len
            .checked_add(step)
            .and_then(|offset| base.checked_sub(offset));
        let above_hint = above.checked_add(step);
        for hint in [below, above_hint] {
            let Some(hint) = hint else { continue };
            // SAFETY: a fresh allocation at a free address, or null.
            let p = unsafe {
                VirtualAlloc(
                    hint as *const c_void,
                    len,
                    MEM_COMMIT | MEM_RESERVE,
                    PAGE_READWRITE,
                )
            };
            if !p.is_null() {
                return Ok(p.cast::<u8>());
            }
        }
    }
    Err(LoaderError::Load("no free page near the image".to_owned()))
}

fn align_up(value: usize, align: usize) -> Option<usize> {
    debug_assert!(align.is_power_of_two());
    value
        .checked_add(align - 1)
        .map(|v| v & !(align - 1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tls_patch_rewrites_load_into_call_to_thunk() {
        let pattern = [0x65, 0x48, 0x8B, 0x04, 0x25, 0x58, 0x00, 0x00, 0x00];
        let mut code = vec![0x90u8; 24];
        let offset = 4;
        code[offset..offset + 9].copy_from_slice(&pattern);
        let at = 0x1000_0000usize;
        let thunks = 0x1000_1000usize;
        let patched = patch(&mut code, at, thunks);
        assert_eq!(patched, 1);
        assert_eq!(code[offset], 0xE8);
        let rel = i32::from_le_bytes(code[offset + 1..offset + 5].try_into().unwrap());
        let next = at + offset + 5;
        let target = (next as i64 + i64::from(rel)) as usize;
        assert_eq!(target, thunks);
        assert_eq!(
            &code[offset + 5..offset + 9],
            &[0x0F, 0x1F, 0x40, 0x00]
        );
        assert!(code[..offset].iter().all(|&b| b == 0x90));
        assert!(code[offset + 9..].iter().all(|&b| b == 0x90));

        // A near-miss sequence is left untouched.
        let mut other = pattern;
        other[5] = 0x59;
        let expected = other;
        assert_eq!(patch(&mut other, at, thunks), 0);
        assert_eq!(other, expected);
    }

    #[test]
    fn tls_thunk_encodes_index_displacement_per_register() {
        let code = thunk_code(0, 3).unwrap();
        assert_eq!(
            code,
            vec![
                0x65, 0x48, 0x8B, 0x04, 0x25, 0x58, 0x00, 0x00, 0x00, 0x48, 0x8D, 0x80, 0x18,
                0x00, 0x00, 0x00, 0xC3,
            ]
        );
        assert!(code.len() <= THUNK_SIZE);

        let reg12 = thunk_code(12, 3).unwrap();
        assert_eq!(reg12.len(), 18);
        assert!(reg12.ends_with(&[0x18, 0x00, 0x00, 0x00, 0xC3]));
        assert_eq!(reg12[9], 0x4D); // REX.W|R|B
        assert_eq!(reg12[11], 0xA4); // ModRM mod=10 reg=4 rm=4
        assert_eq!(reg12[12], 0x24); // SIB for r12

        assert!(thunk_code(0, u32::MAX).is_err());
    }
}
