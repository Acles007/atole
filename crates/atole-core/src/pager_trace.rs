//! Diagnostic-only tracing of the title's mip-class bookkeeping
//! (`ATOLE_TRACE_PAGER=1`).
//!
//! Installs minimal detours on two title functions to log their arguments
//! and the shared mip-class table entry each call sees, so a mismatch between
//! a texture's declared mip pages and its streamed extents can be traced to
//! the texture description that produced it. Off by default; never part of a
//! scored run.

use std::ffi::c_void;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache;
use windows_sys::Win32::System::Memory::{
    VirtualAlloc, VirtualProtect, MEM_COMMIT, MEM_RESERVE, PAGE_EXECUTE_READ,
    PAGE_EXECUTE_READWRITE, PAGE_READWRITE,
};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

use crate::logging;

/// `tex_mip_commit_levels_q`: commits a texture's streamed mip levels.
const COMMIT_RVA: usize = 0x43C_4850;
/// `tex_mip_class_lookup_or_build_q`: resolves (or builds) a mip-class entry.
const CLASS_RVA: usize = 0x51F_B680;
/// First 9 entry bytes of both functions: `push r15; push r14; push r13;
/// push r12; push rsi`.
const ENTRY: [u8; 9] = [0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56];
/// Shared mip-class table in the title image.
const CLASS_TABLE_RVA: usize = 0x9C3_E1D0;
const CLASS_STRIDE: usize = 0x38;

const RELAY_PAGE: usize = 0x1000;
const JUMP_INDIRECT: [u8; 6] = [0xFF, 0x25, 0, 0, 0, 0];

static BASE: AtomicUsize = AtomicUsize::new(0);
static COMMIT_LOGS: AtomicU64 = AtomicU64::new(0);
static CLASS_LOGS: AtomicU64 = AtomicU64::new(0);

fn enabled() -> bool {
    static ON: AtomicUsize = AtomicUsize::new(0);
    match ON.load(Ordering::Relaxed) {
        0 => {
            let on = std::env::var_os("ATOLE_TRACE_PAGER")
                .is_some_and(|value| value != "0" && !value.is_empty());
            ON.store(if on { 2 } else { 1 }, Ordering::Relaxed);
            on
        }
        2 => true,
        _ => false,
    }
}

unsafe fn read_u16(address: usize) -> u16 {
    // SAFETY: caller passes a mapped address inside the title image.
    unsafe { std::ptr::read_unaligned(address as *const u16) }
}

unsafe fn read_u32(address: usize) -> u32 {
    // SAFETY: caller passes a mapped address inside the title image.
    unsafe { std::ptr::read_unaligned(address as *const u32) }
}

unsafe fn read_u64(address: usize) -> u64 {
    // SAFETY: caller passes a mapped address inside the title image.
    unsafe { std::ptr::read_unaligned(address as *const u64) }
}

/// Entry of `tex_mip_commit_levels_q(texinfo, read_item, ...)`.
extern "system" fn trace_commit(texinfo: usize, item: usize, _r8: usize, _r9: usize) {
    let n = COMMIT_LOGS.fetch_add(1, Ordering::Relaxed);
    if n >= 4096 {
        return;
    }
    let base = BASE.load(Ordering::Acquire);
    if texinfo == 0 || base == 0 {
        return;
    }
    // SAFETY: `texinfo` is the title's live texture-info record; the class
    // table lives in the mapped title image.
    let (ti0, ti4, ti6) = unsafe {
        (
            read_u32(texinfo),
            read_u32(texinfo + 4),
            read_u16(texinfo + 6),
        )
    };
    let index = (ti0 & 0xfff) as usize;
    let class = base + CLASS_TABLE_RVA + index * CLASS_STRIDE;
    // SAFETY: class index is masked to the table's 4096 entries.
    let fields = unsafe {
        let key1 = read_u64(class);
        let desc_lo = read_u64(class + 0x08);
        let desc_hi = read_u64(class + 0x10);
        let offset = read_u16(class + 0x16);
        let total = read_u16(class + 0x28);
        let stride = read_u16(class + 0x2a);
        let size = read_u32(class + 0x2c);
        let base_in_place = read_u32(class + 0x30);
        let mut offsets = [0u16; 8];
        let mut pages = [0u16; 8];
        for i in 0..8 {
            offsets[i] = read_u16(class + 0x18 + i * 2);
            pages[i] = read_u16(class + 0x20 + i * 2);
        }
        (
            key1,
            desc_lo,
            desc_hi,
            offset,
            total,
            stride,
            size,
            base_in_place,
            offsets,
            pages,
        )
    };
    let item_words = if item != 0 {
        // SAFETY: `item` is the title's read-item record; the function reads
        // both qwords before using anything else.
        unsafe { (read_u64(item), read_u64(item + 8)) }
    } else {
        (0, 0)
    };
    logging::info(format_args!(
        "stage=trace_mip_commit n={n} ti0=0x{ti0:x} ti4=0x{ti4:x} ti6=0x{ti6:x} cls={index} key1=0x{:x} d0=0x{:x} d1=0x{:x} c16={} c28={} c2a={} c2c=0x{:x} c30=0x{:x} off={:?} pages={:?} item0=0x{:x} item8=0x{:x}",
        fields.0,
        fields.1,
        fields.2,
        fields.3,
        fields.4,
        fields.5,
        fields.6,
        fields.7,
        fields.8,
        fields.9,
        item_words.0,
        item_words.1,
    ));
}

/// Entry of `tex_mip_class_lookup_or_build_q(key1, key2)`.
extern "system" fn trace_class(key1: usize, key2: usize, _r8: usize, _r9: usize) {
    let n = CLASS_LOGS.fetch_add(1, Ordering::Relaxed);
    if n >= 4096 {
        return;
    }
    let xg_path = (key2 & 0x0018_0000_0000_0000) == 0 && ((key1 >> 32) & 0x0700_0000) == 0;
    logging::info(format_args!(
        "stage=trace_mip_class n={n} key1=0x{key1:x} key2=0x{key2:x} xg_path={xg_path}"
    ));
}

unsafe fn write_code(target: usize, bytes: &[u8]) -> bool {
    let mut old = 0u32;
    // SAFETY: target is inside the mapped title image and bytes has the same
    // length as the displaced prologue.
    unsafe {
        if VirtualProtect(
            target as *const c_void,
            bytes.len(),
            PAGE_EXECUTE_READWRITE,
            &mut old,
        ) == 0
        {
            return false;
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), target as *mut u8, bytes.len());
        let mut ignored = 0u32;
        VirtualProtect(target as *const c_void, bytes.len(), old, &mut ignored);
        FlushInstructionCache(GetCurrentProcess(), target as *const c_void, bytes.len());
    }
    true
}

fn allocate_near(target: usize) -> Option<usize> {
    const GRANULE: usize = 0x1_0000;
    let step = RELAY_PAGE.next_multiple_of(GRANULE);
    for k in 0..(1usize << 14) {
        for hint in [
            target.checked_sub(step + k * GRANULE),
            target.checked_add(step + k * GRANULE),
        ] {
            let Some(hint) = hint else { continue };
            // SAFETY: a fresh allocation at a free address (or null); the
            // page is kept for the process lifetime as the detour relay.
            let page = unsafe {
                VirtualAlloc(
                    hint as *const c_void,
                    RELAY_PAGE,
                    MEM_COMMIT | MEM_RESERVE,
                    PAGE_READWRITE,
                )
            };
            if !page.is_null() {
                return Some(page as usize);
            }
        }
    }
    None
}

/// Builds the relay stub: save the argument registers and flags, call
/// `logger(rcx, rdx, r8, r9)`, restore, run the displaced entry bytes, and
/// jump to `target + ENTRY.len()`.
fn build_stub(logger: usize, target: usize) -> Vec<u8> {
    let mut code = Vec::with_capacity(96);
    // push rcx, rdx, r8, r9, rax, r10, r11 (7 pushes, 16-byte alignment kept
    // for the following call once the 32-byte shadow space is added).
    code.extend_from_slice(&[
        0x51, 0x52, 0x41, 0x50, 0x41, 0x51, 0x50, 0x41, 0x52, 0x41, 0x53,
    ]);
    // sub rsp, 0x20
    code.extend_from_slice(&[0x48, 0x83, 0xEC, 0x20]);
    // mov rax, logger; call rax
    code.push(0x48);
    code.push(0xB8);
    code.extend_from_slice(&(logger as u64).to_le_bytes());
    code.extend_from_slice(&[0xFF, 0xD0]);
    // add rsp, 0x20
    code.extend_from_slice(&[0x48, 0x83, 0xC4, 0x20]);
    // pop r11, r10, rax, r9, r8, rdx, rcx
    code.extend_from_slice(&[0x41, 0x5B, 0x41, 0x5A, 0x58, 0x41, 0x59, 0x41, 0x58, 0x5A, 0x59]);
    // Displaced original prologue.
    code.extend_from_slice(&ENTRY);
    // jmp [rip+0] -> target + ENTRY.len()
    code.extend_from_slice(&JUMP_INDIRECT);
    code.extend_from_slice(&((target + ENTRY.len()) as u64).to_le_bytes());
    code
}

fn install_one(base: usize, rva: usize, logger: usize) -> bool {
    let target = base + rva;
    // SAFETY: `target` lies inside the mapped title image.
    let matches =
        unsafe { std::slice::from_raw_parts(target as *const u8, ENTRY.len()) == ENTRY };
    if !matches {
        logging::warn(format_args!(
            "stage=pager_trace_skipped rva=0x{rva:x} reason=entry_bytes_mismatch"
        ));
        return false;
    }
    let Some(relay) = allocate_near(target) else {
        logging::warn(format_args!(
            "stage=pager_trace_skipped rva=0x{rva:x} reason=no_relay_page"
        ));
        return false;
    };
    let Some(rel) = i32::try_from(relay as i64 - (target + 5) as i64).ok() else {
        return false;
    };
    let mut patch = [0xE9u8; ENTRY.len()];
    patch[1..5].copy_from_slice(&rel.to_le_bytes());
    patch[5..].fill(0xCC);
    let stub = build_stub(logger, target);
    // SAFETY: `relay` is a fresh page near the title image, owned by this hook.
    unsafe {
        std::ptr::copy_nonoverlapping(stub.as_ptr(), relay as *mut u8, stub.len());
        let mut old = 0u32;
        if VirtualProtect(relay as *const c_void, RELAY_PAGE, PAGE_EXECUTE_READ, &mut old) == 0 {
            logging::warn(format_args!(
                "stage=pager_trace_failed rva=0x{rva:x} reason=relay_protect"
            ));
            return false;
        }
        FlushInstructionCache(GetCurrentProcess(), relay as *const c_void, stub.len());
    }
    // SAFETY: target lies in the mapped title image and patch matches ENTRY.len().
    if !unsafe { write_code(target, &patch) } {
        logging::warn(format_args!(
            "stage=pager_trace_failed rva=0x{rva:x} reason=target_protect"
        ));
        return false;
    }
    logging::info(format_args!(
        "stage=pager_trace_installed rva=0x{rva:x} relay=0x{relay:x}"
    ));
    true
}

/// Installs the diagnostic detours when `ATOLE_TRACE_PAGER=1`.
pub fn install(base: usize) {
    if base == 0 || !enabled() {
        return;
    }
    BASE.store(base, Ordering::Release);
    let _ = install_one(base, COMMIT_RVA, trace_commit as *const () as usize);
    let _ = install_one(base, CLASS_RVA, trace_class as *const () as usize);
}
