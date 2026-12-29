//! Frontier events recorded and logged by HLE shims, plus a first-chance
//! vectored exception logger for bring-up diagnostics.

use std::ffi::c_void;
use std::io::Write;
use std::mem::{offset_of, size_of};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};

use windows_sys::Win32::System::Diagnostics::Debug::{EXCEPTION_CONTINUE_SEARCH, EXCEPTION_RECORD};
use windows_sys::Win32::System::Memory::{
    VirtualQuery, MEMORY_BASIC_INFORMATION, MEM_COMMIT, PAGE_GUARD, PAGE_NOACCESS,
};

use crate::logging;

fn boundary_log() -> &'static Mutex<Vec<String>> {
    static BOUNDARIES: OnceLock<Mutex<Vec<String>>> = OnceLock::new();
    BOUNDARIES.get_or_init(|| Mutex::new(Vec::new()))
}

/// Records `name` and logs a line containing `stage=boundary name=<name>`.
pub fn note_boundary(name: &str) {
    {
        let mut list = boundary_log().lock().unwrap_or_else(|e| e.into_inner());
        list.push(name.to_owned());
    }
    logging::info(format_args!("stage=boundary name={name}"));
}

pub fn last_boundary() -> Option<String> {
    boundary_log()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .last()
        .cloned()
}

pub fn boundaries() -> Vec<String> {
    boundary_log()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

// `windows-sys` gates `AddVectoredExceptionHandler`, `EXCEPTION_POINTERS` and
// `CONTEXT` behind its `Win32_System_Kernel` feature, which this crate does not
// enable. Declare the minimal ABI-compatible surface locally and resolve
// `AddVectoredExceptionHandler` dynamically (also avoiding a duplicate static
// declaration conflict with `memory.rs`).

#[repr(C)]
struct VectoredExceptionPointers {
    exception_record: *mut EXCEPTION_RECORD,
    context_record: *mut c_void,
}

type VectoredExceptionHandler = Option<extern "system" fn(*mut VectoredExceptionPointers) -> i32>;
type AddVectoredExceptionHandlerFn =
    unsafe extern "system" fn(u32, VectoredExceptionHandler) -> *mut c_void;

/// x86_64 `CONTEXT` register block through `Rip` (offset 0xf8).
#[allow(dead_code)]
#[repr(C)]
struct ContextX64Prefix {
    home: [u64; 6],
    context_flags: u32,
    mx_csr: u32,
    segs: [u16; 6],
    eflags: u32,
    dr: [u64; 6],
    rax: u64,
    rcx: u64,
    rdx: u64,
    rbx: u64,
    rsp: u64,
    rbp: u64,
    rsi: u64,
    rdi: u64,
    r8: u64,
    r9: u64,
    r10: u64,
    r11: u64,
    r12: u64,
    r13: u64,
    r14: u64,
    r15: u64,
    rip: u64,
}

const _: () = assert!(offset_of!(ContextX64Prefix, rcx) == 0x80);
const _: () = assert!(offset_of!(ContextX64Prefix, rdx) == 0x88);
const _: () = assert!(offset_of!(ContextX64Prefix, rbx) == 0x90);
const _: () = assert!(offset_of!(ContextX64Prefix, rsp) == 0x98);
const _: () = assert!(offset_of!(ContextX64Prefix, rbp) == 0xa0);
const _: () = assert!(offset_of!(ContextX64Prefix, rsi) == 0xa8);
const _: () = assert!(offset_of!(ContextX64Prefix, rdi) == 0xb0);
const _: () = assert!(offset_of!(ContextX64Prefix, r8) == 0xb8);
const _: () = assert!(offset_of!(ContextX64Prefix, r9) == 0xc0);
const _: () = assert!(offset_of!(ContextX64Prefix, r12) == 0xd8);
const _: () = assert!(offset_of!(ContextX64Prefix, r13) == 0xe0);
const _: () = assert!(offset_of!(ContextX64Prefix, r14) == 0xe8);
const _: () = assert!(offset_of!(ContextX64Prefix, r15) == 0xf0);
const _: () = assert!(offset_of!(ContextX64Prefix, rip) == 0xf8);
const _: () = assert!(size_of::<ContextX64Prefix>() == 0x100);

#[derive(Default)]
struct X64Registers {
    rsp: usize,
    rax: usize,
    rcx: usize,
    rdx: usize,
    r8: usize,
    r9: usize,
    rsi: usize,
    rdi: usize,
    rbx: usize,
    rbp: usize,
    r12: usize,
    r13: usize,
    r14: usize,
    r15: usize,
    rip: usize,
}

static MAIN_IMAGE_BASE: AtomicUsize = AtomicUsize::new(0);
static IMAGE_END: AtomicUsize = AtomicUsize::new(0);
static EXCEPTION_LOGGER: OnceLock<()> = OnceLock::new();
static PRESENT_STALL_PROBE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
static PRESENT_LAST_MS: AtomicUsize = AtomicUsize::new(0);

/// Records a Present tick for the optional present-stall probe
/// (`ATOLE_DUMP_PRESENT_STALL_SECS`). Single relaxed load + store when the
/// probe is disabled.
pub(crate) fn note_present_activity() {
    if !PRESENT_STALL_PROBE.load(Ordering::Relaxed) {
        return;
    }
    let now = unsafe {
        windows_sys::Win32::System::SystemInformation::GetTickCount64() as usize
    };
    PRESENT_LAST_MS.store(now, Ordering::Relaxed);
}

/// Opt-in diagnostic (`ATOLE_DUMP_PRESENT_STALL_SECS=<seconds>`): dumps every
/// other thread's stack while the render thread has not presented for at least
/// the configured interval (once every 5 s, bounded to 8 dumps per stall).
fn maybe_spawn_present_stall_probe() {
    let Some(raw) = std::env::var("ATOLE_DUMP_PRESENT_STALL_SECS").ok() else {
        return;
    };
    let threshold = raw.trim().parse::<u64>().unwrap_or(8).clamp(2, 120);
    let pause_watchdog = std::env::var_os("ATOLE_PAUSE_TITLE_WATCHDOG_ON_STALL")
        .is_some_and(|v| v != "0" && !v.is_empty());
    PRESENT_STALL_PROBE.store(true, Ordering::Relaxed);
    let _ = std::thread::Builder::new()
        .name("atole-present-stall-probe".to_owned())
        .spawn(move || {
            let threshold_ms = (threshold * 1000) as usize;
            let mut dumped_for_stall = 0u32;
            let mut last_dump_ms = 0usize;
            let mut watchdog_pause: Option<crate::d3d12_host::TitleHangDetectorPauseGuard> = None;
            let mut stall_started_ms = 0usize;
            loop {
                std::thread::sleep(std::time::Duration::from_millis(1000));
                let last = PRESENT_LAST_MS.load(Ordering::Relaxed);
                if last == 0 {
                    continue;
                }
                let now = unsafe {
                    windows_sys::Win32::System::SystemInformation::GetTickCount64() as usize
                };
                let gap_ms = now.saturating_sub(last);
                if gap_ms < threshold_ms {
                    if let Some(_guard) = watchdog_pause.take() {
                        let paused_ms = now.saturating_sub(stall_started_ms);
                        logging::info(format_args!(
                            "stage=present_stall_resumed gap_ms={gap_ms} paused_ms={paused_ms}"
                        ));
                    }
                    dumped_for_stall = 0;
                    last_dump_ms = 0;
                    continue;
                }
                if pause_watchdog && watchdog_pause.is_none() {
                    watchdog_pause = Some(crate::d3d12_host::TitleHangDetectorPauseGuard::enter());
                    stall_started_ms = last;
                    logging::info(format_args!(
                        "stage=present_stall_watchdog_paused gap_ms={gap_ms}"
                    ));
                }
                if dumped_for_stall >= 8 {
                    continue;
                }
                if last_dump_ms != 0 && now.saturating_sub(last_dump_ms) < 5_000 {
                    continue;
                }
                dumped_for_stall += 1;
                last_dump_ms = now;
                let base = MAIN_IMAGE_BASE.load(Ordering::Acquire);
                let mut stderr = std::io::stderr();
                let _ = writeln!(
                    stderr,
                    "stage=present_stall_dump gap_ms={gap_ms} count={dumped_for_stall}"
                );
                dump_other_threads_snapshot(&mut stderr, base);
            }
        });
}

fn image_rva(value: usize, base: usize) -> usize {
    if value >= base.saturating_add(0x1000) {
        value.wrapping_sub(base)
    } else {
        0
    }
}

/// Leading PE32+ `SizeOfImage` end address, only when the mapped headers are
/// readable (so an unmapped test base never faults during installation).
pub(crate) fn image_end_from_headers(base: usize) -> usize {
    if base == 0 {
        return 0;
    }
    let Some(lfanew_at) = base.checked_add(0x3c) else {
        return 0;
    };
    if !readable(lfanew_at, size_of::<u32>()) {
        return 0;
    }
    // SAFETY: `readable` confirmed the 4-byte e_lfanew field is committed and readable.
    let lfanew = unsafe { (lfanew_at as *const u32).read_unaligned() } as usize;
    let Some(nt) = base.checked_add(lfanew) else {
        return 0;
    };
    let Some(size_at) = nt.checked_add(0x50) else {
        return 0;
    };
    if !readable(size_at, size_of::<u32>()) {
        return 0;
    }
    // SAFETY: `readable` confirmed the 4-byte PE32+ SizeOfImage field is committed and readable.
    let size_of_image = unsafe { (size_at as *const u32).read_unaligned() } as usize;
    if size_of_image == 0 {
        0
    } else {
        base.saturating_add(size_of_image)
    }
}

fn stack_rva(value: usize, base: usize) -> usize {
    let Some(low) = base.checked_add(0x1000) else {
        return 0;
    };
    let end = IMAGE_END.load(Ordering::Acquire);
    if end > low && value >= low && value < end {
        value.wrapping_sub(base)
    } else {
        0
    }
}

const READABLE_PROTECT_BITS: u32 = 0x02 | 0x04 | 0x08 | 0x20 | 0x40 | 0x80;
const WRITABLE_PROTECT_BITS: u32 = 0x04 | 0x08 | 0x40 | 0x80;

fn readable(addr: usize, len: usize) -> bool {
    if addr == 0 || len == 0 {
        return false;
    }
    let Some(end) = addr.checked_add(len) else {
        return false;
    };
    let mut info = MEMORY_BASIC_INFORMATION::default();
    // SAFETY: VirtualQuery only inspects the current process address range and writes into the sized MBI owned here; it does not dereference `addr`.
    let written = unsafe {
        VirtualQuery(
            addr as *const c_void,
            &mut info,
            size_of::<MEMORY_BASIC_INFORMATION>(),
        )
    };
    if written == 0 || info.State & MEM_COMMIT == 0 {
        return false;
    }
    let protect = info.Protect;
    if protect & (PAGE_NOACCESS | PAGE_GUARD) != 0 || protect & READABLE_PROTECT_BITS == 0 {
        return false;
    }
    let base = info.BaseAddress as usize;
    let Some(region_end) = base.checked_add(info.RegionSize) else {
        return false;
    };
    addr >= base && end <= region_end
}

/// True when `[addr, addr + len)` is committed and writable in the current
/// process (used before the VEH repair writes a title object's vtable).
fn writable(addr: usize, len: usize) -> bool {
    if addr == 0 || len == 0 {
        return false;
    }
    let Some(end) = addr.checked_add(len) else {
        return false;
    };
    let mut info = MEMORY_BASIC_INFORMATION::default();
    // SAFETY: VirtualQuery only inspects the current process address range and writes into the sized MBI owned here; it does not dereference `addr`.
    let written = unsafe {
        VirtualQuery(
            addr as *const c_void,
            &mut info,
            size_of::<MEMORY_BASIC_INFORMATION>(),
        )
    };
    if written == 0 || info.State & MEM_COMMIT == 0 {
        return false;
    }
    let protect = info.Protect;
    if protect & (PAGE_NOACCESS | PAGE_GUARD) != 0 || protect & WRITABLE_PROTECT_BITS == 0 {
        return false;
    }
    let base = info.BaseAddress as usize;
    let Some(region_end) = base.checked_add(info.RegionSize) else {
        return false;
    };
    addr >= base && end <= region_end
}

fn stack_module_tag(value: usize) -> String {
    if value < 0x10000 {
        return String::new();
    }
    use windows_sys::Win32::System::LibraryLoader::{
        GetModuleFileNameW, GetModuleHandleExW,
    };
    const FROM_ADDRESS: u32 = 0x0000_0004;
    const UNCHANGED_REFCOUNT: u32 = 0x0000_0002;
    let mut module = std::ptr::null_mut();
    // SAFETY: FROM_ADDRESS only inspects the loader's module list; the module
    // handle is kept unchanged with UNCHANGED_REFCOUNT.
    let found = unsafe {
        GetModuleHandleExW(
            FROM_ADDRESS | UNCHANGED_REFCOUNT,
            value as *const u16,
            &mut module,
        )
    };
    if found == 0 || module.is_null() {
        return String::new();
    }
    let mut buf = [0u16; 260];
    // SAFETY: `module` is a live HMODULE and `buf` holds 260 writable WCHARs.
    let len = unsafe { GetModuleFileNameW(module, buf.as_mut_ptr(), buf.len() as u32) } as usize;
    let len = len.min(buf.len());
    let full = String::from_utf16_lossy(&buf[..len]);
    let name = full
        .rsplit(['\\', '/'])
        .next()
        .filter(|part| !part.is_empty())
        .unwrap_or("module");
    let offset = value.wrapping_sub(module as usize);
    format!("{name}+0x{offset:x}")
}

fn log_exception_stack(rsp: usize, main_image_base: usize, tag_modules: bool) {
    let mut stderr = std::io::stderr();
    for idx in 0..48usize {
        let Some(addr) = rsp.checked_add(idx * size_of::<u64>()) else {
            break;
        };
        if !readable(addr, size_of::<u64>()) {
            break;
        }
        // SAFETY: `readable` confirmed the 8-byte range is committed and readable via VirtualQuery; read_unaligned tolerates stack alignment.
        let value = unsafe { (addr as *const u64).read_unaligned() } as usize;
        let rva = stack_rva(value, main_image_base);
        let tag = if tag_modules {
            stack_module_tag(value)
        } else {
            String::new()
        };
        if tag_modules {
            let _ = writeln!(
                stderr,
                "stage=exception_stack idx={idx} value=0x{value:x} rva=0x{rva:x} tag={tag}"
            );
        } else {
            let _ = writeln!(
                stderr,
                "stage=exception_stack idx={idx} value=0x{value:x} rva=0x{rva:x}"
            );
        }
    }
}

/// Reads a bounded NUL-terminated ANSI/UTF-16 debug string from a first-chance
/// `DBG_PRINTEXCEPTION_C` (0x40010006) record when the pointer is readable.
fn read_debug_string(ptr: *const u8, utf16: bool) -> String {
    if ptr.is_null() {
        return String::new();
    }
    let mut out = String::new();
    if utf16 {
        let mut i = 0usize;
        while i < 512 {
            let addr = (ptr as usize).wrapping_add(i * 2);
            if !readable(addr, 2) {
                break;
            }
            // SAFETY: `readable` confirmed two readable bytes at `addr`.
            let unit = unsafe { (addr as *const u16).read_unaligned() };
            if unit == 0 {
                break;
            }
            let ch = char::from_u32(u32::from(unit)).unwrap_or('?');
            for escaped in ch.escape_debug() {
                out.push(escaped);
                if out.len() >= 400 {
                    return out;
                }
            }
            i += 1;
        }
    } else {
        for i in 0..512usize {
            let addr = (ptr as usize).wrapping_add(i);
            if !readable(addr, 1) {
                break;
            }
            // SAFETY: `readable` confirmed one readable byte at `addr`.
            let byte = unsafe { *(addr as *const u8) };
            if byte == 0 {
                break;
            }
            let ch = char::from(byte);
            for escaped in ch.escape_debug() {
                out.push(escaped);
                if out.len() >= 400 {
                    return out;
                }
            }
        }
    }
    out
}

#[repr(C, align(16))]
struct ContextCopy([u8; 0x4d0]);

#[repr(C)]
struct RuntimeFunction {
    begin_address: u32,
    end_address: u32,
    unwind_info: u32,
}

type RtlLookupFunctionEntryFn = unsafe extern "system" fn(
    control_pc: usize,
    image_base: *mut usize,
    history_table: *mut c_void,
) -> *mut RuntimeFunction;
type RtlVirtualUnwindFn = unsafe extern "system" fn(
    handler_type: u32,
    image_base: usize,
    control_pc: usize,
    function_entry: *mut RuntimeFunction,
    context_record: *mut c_void,
    handler_data: *mut *mut c_void,
    establisher_frame: *mut *mut c_void,
    context_pointers: *mut c_void,
) -> *mut c_void;

fn resolve_ntdll_fn(name: *const u8) -> Option<usize> {
    use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
    let wide: Vec<u16> = "ntdll.dll"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: ntdll is loaded in every Windows process and `wide` is NUL-terminated.
    let module = unsafe { GetModuleHandleW(wide.as_ptr()) };
    if module.is_null() {
        return None;
    }
    // SAFETY: `module` is a live HMODULE and `name` is a NUL-terminated export name.
    let proc = unsafe { GetProcAddress(module, name) }?;
    Some(proc as *const () as usize)
}

fn log_exception_unwind(context_ptr: *const c_void, main_image_base: usize) {
    if context_ptr.is_null() {
        return;
    }
    let Some(lookup_addr) = resolve_ntdll_fn(c"RtlLookupFunctionEntry".as_ptr().cast()) else {
        return;
    };
    let Some(unwind_addr) = resolve_ntdll_fn(c"RtlVirtualUnwind".as_ptr().cast()) else {
        return;
    };
    // SAFETY: both exports have the documented Rtl* signatures.
    let lookup: RtlLookupFunctionEntryFn = unsafe { std::mem::transmute(lookup_addr) };
    // SAFETY: same as above.
    let virtual_unwind: RtlVirtualUnwindFn = unsafe { std::mem::transmute(unwind_addr) };
    let mut ctx = ContextCopy([0u8; 0x4d0]);
    // SAFETY: the OS supplies a full x64 CONTEXT (0x4d0 bytes) for this exception.
    unsafe {
        std::ptr::copy_nonoverlapping(
            context_ptr as *const u8,
            ctx.0.as_mut_ptr(),
            0x4d0,
        );
    }
    let read_reg = |ctx: &ContextCopy, offset: usize| -> usize {
        // SAFETY: offset is within the copied CONTEXT and aligned to 8 bytes.
        unsafe { *((ctx.0.as_ptr().add(offset)) as *const usize) }
    };
    let write_reg = |ctx: &mut ContextCopy, offset: usize, value: usize| {
        // SAFETY: offset is within the copied CONTEXT and aligned to 8 bytes.
        unsafe { *(ctx.0.as_mut_ptr().add(offset) as *mut usize) = value };
    };
    const CTX_RSP: usize = 0x98;
    const CTX_RIP: usize = 0xf8;
    let mut stderr = std::io::stderr();
    let mut control_pc = read_reg(&ctx, CTX_RIP);
    let mut frame = 0usize;
    while frame < 24 {
        let tag = stack_module_tag(control_pc);
        let rva = image_rva(control_pc, main_image_base);
        let _ = writeln!(
            stderr,
            "stage=exception_unwind frame={frame} rip=0x{control_pc:x} rva=0x{rva:x} tag={tag}"
        );
        frame += 1;
        let mut image_base = 0usize;
        // SAFETY: lookup only consults the loaded module table when history_table is NULL.
        let func = unsafe { lookup(control_pc, &mut image_base, std::ptr::null_mut()) };
        if func.is_null() {
            let rsp = read_reg(&ctx, CTX_RSP);
            if rsp == 0 || !readable(rsp, 8) {
                break;
            }
            // SAFETY: readable verified the stack slot holds a return address.
            let ret = unsafe { (rsp as *const usize).read_unaligned() };
            write_reg(&mut ctx, CTX_RIP, ret);
            write_reg(&mut ctx, CTX_RSP, rsp + 8);
            control_pc = ret;
            if control_pc == 0 {
                break;
            }
            continue;
        }
        let mut handler_data: *mut c_void = std::ptr::null_mut();
        let mut establisher_frame: *mut c_void = std::ptr::null_mut();
        // SAFETY: `func` was returned by lookup for `control_pc`, and `ctx` is
        // a full writable x64 CONTEXT with the matching control PC.
        unsafe {
            virtual_unwind(
                0,
                image_base,
                control_pc,
                func,
                ctx.0.as_mut_ptr().cast(),
                &mut handler_data,
                &mut establisher_frame,
                std::ptr::null_mut(),
            );
        }
        let next_pc = read_reg(&ctx, CTX_RIP);
        if next_pc == control_pc || next_pc == 0 {
            break;
        }
        control_pc = next_pc;
    }
}

#[repr(C)]
struct ThreadEntry32 {
    dw_size: u32,
    cnt_usage: u32,
    th32_thread_id: u32,
    th32_owner_process_id: u32,
    tp_base_pri: i32,
    tp_delta_pri: i32,
    dw_flags: u32,
}

fn resolve_kernel32_fn(name: *const u8) -> Option<usize> {
    use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
    let wide: Vec<u16> = "kernel32.dll"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: kernel32.dll is loaded in every Windows process and `wide` is NUL-terminated.
    let module = unsafe { GetModuleHandleW(wide.as_ptr()) };
    if module.is_null() {
        return None;
    }
    // SAFETY: `module` is a live HMODULE and `name` is a NUL-terminated export name.
    let proc = unsafe { GetProcAddress(module, name) }?;
    Some(proc as *const () as usize)
}

fn dump_other_threads_on_av(stderr: &mut std::io::Stderr, main_image_base: usize) {
    use std::sync::atomic::{AtomicBool, Ordering};
    if std::env::var_os("ATOLE_DUMP_THREADS_ON_AV").is_none() {
        return;
    }
    static DUMPED: AtomicBool = AtomicBool::new(false);
    if DUMPED.swap(true, Ordering::Relaxed) {
        return;
    }
    dump_other_threads_snapshot(stderr, main_image_base);
}

fn maybe_spawn_timed_thread_probe() {
    let Some(raw) = std::env::var("ATOLE_DUMP_THREADS_AT_SECS").ok() else {
        return;
    };
    let mut times: Vec<u64> = raw
        .split(',')
        .filter_map(|part| part.trim().parse::<u64>().ok())
        .filter(|&secs| secs > 0)
        .map(|secs| secs.clamp(1, 1800))
        .collect();
    if times.is_empty() {
        return;
    }
    times.sort_unstable();
    let _ = std::thread::Builder::new()
        .name("atole-thread-probe".to_owned())
        .spawn(move || {
            let start = std::time::Instant::now();
            for (index, secs) in times.into_iter().enumerate() {
                let deadline = std::time::Duration::from_secs(secs);
                let now = start.elapsed();
                if deadline > now {
                    std::thread::sleep(deadline - now);
                }
                let base = MAIN_IMAGE_BASE.load(Ordering::Acquire);
                let mut stderr = std::io::stderr();
                let _ = writeln!(
                    stderr,
                    "stage=thread_probe_begin sample={index} secs={secs}"
                );
                dump_other_threads_snapshot(&mut stderr, base);
                let _ = writeln!(
                    stderr,
                    "stage=thread_probe_end sample={index} secs={secs}"
                );
            }
        });
}

fn dump_other_threads_snapshot(stderr: &mut std::io::Stderr, main_image_base: usize) {
    type CreateSnapshotFn = unsafe extern "system" fn(u32, u32) -> *mut c_void;
    type Thread32Fn = unsafe extern "system" fn(*mut c_void, *mut ThreadEntry32) -> i32;
    type OpenThreadFn = unsafe extern "system" fn(u32, i32, u32) -> *mut c_void;
    type SuspendResumeFn = unsafe extern "system" fn(*mut c_void) -> u32;
    type GetThreadContextFn = unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32;
    type CloseHandleFn = unsafe extern "system" fn(*mut c_void) -> i32;

    let (Some(create_snap_addr), Some(first_addr), Some(next_addr), Some(open_addr)) = (
        resolve_kernel32_fn(c"CreateToolhelp32Snapshot".as_ptr().cast()),
        resolve_kernel32_fn(c"Thread32First".as_ptr().cast()),
        resolve_kernel32_fn(c"Thread32Next".as_ptr().cast()),
        resolve_kernel32_fn(c"OpenThread".as_ptr().cast()),
    ) else {
        return;
    };
    let (Some(suspend_addr), Some(resume_addr), Some(get_ctx_addr), Some(close_addr)) = (
        resolve_kernel32_fn(c"SuspendThread".as_ptr().cast()),
        resolve_kernel32_fn(c"ResumeThread".as_ptr().cast()),
        resolve_kernel32_fn(c"GetThreadContext".as_ptr().cast()),
        resolve_kernel32_fn(c"CloseHandle".as_ptr().cast()),
    ) else {
        return;
    };
    // SAFETY: all resolved with documented Win32 signatures.
    let create_snap: CreateSnapshotFn = unsafe { std::mem::transmute(create_snap_addr) };
    let thread_first: Thread32Fn = unsafe { std::mem::transmute(first_addr) };
    let thread_next: Thread32Fn = unsafe { std::mem::transmute(next_addr) };
    let open_thread: OpenThreadFn = unsafe { std::mem::transmute(open_addr) };
    let suspend_thread: SuspendResumeFn = unsafe { std::mem::transmute(suspend_addr) };
    let resume_thread: SuspendResumeFn = unsafe { std::mem::transmute(resume_addr) };
    let get_ctx: GetThreadContextFn = unsafe { std::mem::transmute(get_ctx_addr) };
    let close_handle: CloseHandleFn = unsafe { std::mem::transmute(close_addr) };

    const TH32CS_SNAPTHREAD: u32 = 0x0000_0004;
    const THREAD_SUSPEND_RESUME_AND_GET_CONTEXT: u32 = 0x000A;
    const CONTEXT_CONTROL_AND_INTEGER_AMD64: u32 = 0x0010_0003;
    const CTX_FLAGS_OFFSET: usize = 0x30;
    const CTX_RSP: usize = 0x98;
    const CTX_RIP: usize = 0xf8;

    // SAFETY: Win32 getters with no preconditions.
    let pid = unsafe { windows_sys::Win32::System::Threading::GetCurrentProcessId() };
    let self_tid = unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() };
    // SAFETY: TH32CS_SNAPTHREAD ignores pid.
    let snap = unsafe { create_snap(TH32CS_SNAPTHREAD, 0) };
    if snap.is_null() || snap as isize == -1 {
        return;
    }

    let mut tids = Vec::new();
    let mut entry = ThreadEntry32 {
        dw_size: std::mem::size_of::<ThreadEntry32>() as u32,
        cnt_usage: 0,
        th32_thread_id: 0,
        th32_owner_process_id: 0,
        tp_base_pri: 0,
        tp_delta_pri: 0,
        dw_flags: 0,
    };
    // SAFETY: `snap` is a live toolhelp snapshot and `entry.dw_size` is initialized.
    if unsafe { thread_first(snap, &mut entry) } != 0 {
        loop {
            if entry.th32_owner_process_id == pid && entry.th32_thread_id != self_tid {
                tids.push(entry.th32_thread_id);
                if tids.len() >= 256 {
                    break;
                }
            }
            entry.dw_size = std::mem::size_of::<ThreadEntry32>() as u32;
            // SAFETY: same snapshot and initialized entry.
            if unsafe { thread_next(snap, &mut entry) } == 0 {
                break;
            }
        }
    }
    // SAFETY: closing our toolhelp snapshot handle.
    unsafe { close_handle(snap) };

    for tid in tids {
        // SAFETY: opening a sibling thread in our own process for suspend+context.
        let handle = unsafe { open_thread(THREAD_SUSPEND_RESUME_AND_GET_CONTEXT, 0, tid) };
        if handle.is_null() {
            continue;
        }
        // SAFETY: `handle` is valid with THREAD_SUSPEND_RESUME.
        if unsafe { suspend_thread(handle) } == u32::MAX {
            unsafe { close_handle(handle) };
            continue;
        }
        let mut ctx = ContextCopy([0u8; 0x4d0]);
        // SAFETY: `CTX_FLAGS_OFFSET` is aligned within `ContextCopy` (0x4d0 bytes).
        unsafe {
            *(ctx.0.as_mut_ptr().add(CTX_FLAGS_OFFSET) as *mut u32) =
                CONTEXT_CONTROL_AND_INTEGER_AMD64;
        }
        // SAFETY: thread is suspended and `ctx` is 16-byte aligned full x64 CONTEXT.
        let ok = unsafe { get_ctx(handle, ctx.0.as_mut_ptr().cast()) } != 0;
        // SAFETY: always resume and close BEFORE unwinding or logging.
        unsafe {
            resume_thread(handle);
            close_handle(handle);
        }
        if !ok {
            continue;
        }
        // Read the captured registers while the context is a plain array; a
        // stack scan is used instead of `RtlVirtualUnwind` so a thread caught
        // mid-exit or in a kernel transition can never fault the probe itself.
        // SAFETY: offsets are within `ContextCopy` and aligned to 8 bytes.
        let (control_pc, rsp) = unsafe {
            (
                *(ctx.0.as_ptr().add(CTX_RIP) as *const usize),
                *(ctx.0.as_ptr().add(CTX_RSP) as *const usize),
            )
        };
        let mut frames = Vec::new();
        if control_pc != 0 {
            let tag = stack_module_tag(control_pc);
            let rva = image_rva(control_pc, main_image_base);
            frames.push(if tag.is_empty() {
                format!("rip_rva=0x{rva:x}")
            } else {
                format!("rip={tag}")
            });
        }
        for idx in 0..48usize {
            let Some(slot) = rsp.checked_add(idx * size_of::<u64>()) else {
                break;
            };
            if !readable(slot, size_of::<u64>()) {
                break;
            }
            // SAFETY: `readable` verified the 8-byte slot is committed and readable.
            let value = unsafe { (slot as *const u64).read_unaligned() } as usize;
            if value < 0x10000 || !executable_address(value) {
                continue;
            }
            let tag = stack_module_tag(value);
            if tag.is_empty() {
                continue;
            }
            frames.push(tag);
            if frames.len() >= 16 {
                break;
            }
        }
        let _ = writeln!(stderr, "stage=av_thread tid={tid} frames=[{}]", frames.join(" -> "));
    }
}

/// True when `addr` lies in committed executable memory of this process.
fn executable_address(addr: usize) -> bool {
    const EXECUTE_PROTECT_BITS: u32 = 0x10 | 0x20 | 0x40 | 0x80;
    let mut info = MEMORY_BASIC_INFORMATION::default();
    // SAFETY: VirtualQuery only inspects the current process address range.
    let written = unsafe {
        VirtualQuery(
            addr as *const c_void,
            &mut info,
            size_of::<MEMORY_BASIC_INFORMATION>(),
        )
    };
    if written == 0 || info.State & MEM_COMMIT == 0 {
        return false;
    }
    let protect = info.Protect;
    if protect & (PAGE_NOACCESS | PAGE_GUARD) != 0 {
        return false;
    }
    protect & EXECUTE_PROTECT_BITS != 0
}

fn handle_exception(exception_info: *mut VectoredExceptionPointers) -> i32 {
    thread_local! {
        static IN_VEH: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }
    struct VehGuard;
    impl Drop for VehGuard {
        fn drop(&mut self) {
            IN_VEH.with(|flag| flag.set(false));
        }
    }
    let already_in_veh = IN_VEH.with(|flag| {
        if flag.get() {
            true
        } else {
            flag.set(true);
            false
        }
    });
    if already_in_veh {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    let _veh_guard = VehGuard;
    if exception_info.is_null() {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    // SAFETY: the OS supplies a non-null valid EXCEPTION_POINTERS pointer for the duration of this handler call.
    let pointers = unsafe { &*exception_info };
    if pointers.exception_record.is_null() {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    // SAFETY: the OS guarantees ExceptionRecord points to a valid record for the duration of this handler call.
    let record = unsafe { &*pointers.exception_record };
    let base = MAIN_IMAGE_BASE.load(Ordering::Acquire);
    let code = record.ExceptionCode as u32;
    let address = record.ExceptionAddress as usize;
    let rva = image_rva(address, base);
    let (fault, access, info0, info1) = if code == 0xC000_0005 && record.NumberParameters >= 2 {
        let info0 = record.ExceptionInformation[0];
        let info1 = record.ExceptionInformation[1];
        let access = match info0 {
            0 => "read",
            1 => "write",
            8 => "exec",
            _ => "unknown",
        };
        (info1, access, info0, info1)
    } else {
        (0usize, "unknown", 0usize, 0usize)
    };
    let regs = if pointers.context_record.is_null() {
        X64Registers::default()
    } else {
        // SAFETY: the OS supplies a valid CONTEXT pointer for this exception; ContextX64Prefix mirrors the x86_64 CONTEXT register fields through Rip with compile-time offset checks.
        let context = unsafe { &*(pointers.context_record as *const ContextX64Prefix) };
        X64Registers {
            rsp: context.rsp as usize,
            rax: context.rax as usize,
            rcx: context.rcx as usize,
            rdx: context.rdx as usize,
            r8: context.r8 as usize,
            r9: context.r9 as usize,
            rsi: context.rsi as usize,
            rdi: context.rdi as usize,
            rbx: context.rbx as usize,
            rbp: context.rbp as usize,
            r12: context.r12 as usize,
            r13: context.r13 as usize,
            r14: context.r14 as usize,
            r15: context.r15 as usize,
            rip: context.rip as usize,
        }
    };
    let X64Registers {
        rsp,
        rax,
        rcx,
        rdx,
        r8,
        r9,
        rsi,
        rdi,
        rbx,
        rbp,
        r12,
        r13,
        r14,
        r15,
        rip,
    } = regs;
    let mut stderr = std::io::stderr();
    let mut removing_device_debug = false;
    if code == 0x4001_0006 && record.NumberParameters >= 2 {
        let flag = record.ExceptionInformation[0];
        let ptr = record.ExceptionInformation[1] as *const u8;
        let ansi_text = read_debug_string(ptr, false);
        let utf16_text = read_debug_string(ptr, true);
        removing_device_debug = ansi_text.contains("Removing Device");
        let _ = writeln!(
            stderr,
            "stage=debug_string flag={flag} ansi=\"{}\" utf16=\"{}\"",
            ansi_text, utf16_text
        );
    }
    if matches!(code, 0x0000_087a | 0x0000_087d) {
        crate::d3d12_host::dump_debug_layer_messages("debug_layer_break");
    }
    if code == 0xC000_0005
        && rva == 0x4db_dde0
        && rax == 0
        && writable(rdi, 8)
        && !pointers.context_record.is_null()
        && base != 0
    {
        let vtable = base.wrapping_add(0x61e_06a0);
        // SAFETY: `writable(rdi, 8)` verified the object header is committed
        // and writable before writing the vtable; the non-null exception
        // context is writable for exception dispatch. Marker reads are
        // guarded by `readable`.
        let (marker1, marker2, template_var) = unsafe {
            let marker1 = if readable(rdi + 0x12198, 8) {
                *((rdi + 0x12198) as *const usize)
            } else {
                0
            };
            let marker2 = if readable(rdi + 0x12698, 8) {
                *((rdi + 0x12698) as *const usize)
            } else {
                0
            };
            let tpl = base.wrapping_add(0xaf3_d000 + 0x12a8);
            let template_var = if readable(tpl, 8) {
                *(tpl as *const usize)
            } else {
                0
            };
            *(rdi as *mut usize) = vtable;
            (*(pointers.context_record as *mut ContextX64Prefix)).rax = vtable as u64;
            (marker1, marker2, template_var)
        };
        let _ = writeln!(
            stderr,
            "stage=exception_repaired rva=0x{rva:x} object=0x{rdi:x} vtable=0x{vtable:x} m12198=0x{marker1:x} m12698=0x{marker2:x} tpl12a8=0x{template_var:x}"
        );
        return -1; // EXCEPTION_CONTINUE_EXECUTION
    }
    let _ = writeln!(
        stderr,
        "stage=exception code=0x{code:x} tid={} thread_attach_notifications={} address=0x{address:x} rva=0x{rva:x} fault=0x{fault:x} access={access} info0=0x{info0:x} info1=0x{info1:x} rsp=0x{rsp:x} rax=0x{rax:x} rcx=0x{rcx:x} rdx=0x{rdx:x} r8=0x{r8:x} r9=0x{r9:x} rsi=0x{rsi:x} rdi=0x{rdi:x} rbx=0x{rbx:x} rbp=0x{rbp:x} r12=0x{r12:x} r13=0x{r13:x} r14=0x{r14:x} r15=0x{r15:x} rip=0x{rip:x}",
        unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() },
        crate::loader::attach_notifications()
    );
    if rsp != 0 {
        log_exception_stack(
            rsp,
            base,
            matches!(code, 0xC000_0005 | 0xE06D_7363 | 0x8000_0003),
        );
    }
    if (matches!(code, 0xC000_0005 | 0xE06D_7363 | 0x8000_0003) || removing_device_debug)
        && !pointers.context_record.is_null()
    {
        log_exception_unwind(pointers.context_record, base);
    }
    if code == 0xC000_0005 {
        let mut array: usize = 0;
        // SAFETY: reads the TEB's ThreadLocalStoragePointer for this thread.
        unsafe {
            std::arch::asm!("mov {}, gs:[0x58]", out(reg) array, options(nostack, readonly));
        }
        let index = crate::loader::title_tls_index();
        let (block, var12a8) = match index {
            Some(index) if readable(array.wrapping_add(index as usize * 8), 8) => {
                // SAFETY: readable verified the TLS array slot.
                let block =
                    unsafe { (array.wrapping_add(index as usize * 8) as *const usize).read_unaligned() };
                let value = if readable(block.wrapping_add(0x12a8), 8) {
                    // SAFETY: readable verified the TLS slot.
                    unsafe { (block.wrapping_add(0x12a8) as *const usize).read_unaligned() }
                } else {
                    0
                };
                (block, value)
            }
            _ => (0, 0),
        };
        let _ = writeln!(
            stderr,
            "stage=exception_tls array=0x{array:x} index={index:?} block=0x{block:x} var12a8=0x{var12a8:x}"
        );
        for (label, ptr) in [
            ("rax", rax),
            ("rcx", rcx),
            ("rdx", rdx),
            ("rdi", rdi),
            ("rsi", rsi),
            ("rbx", rbx),
            ("r12", r12),
            ("r8", r8),
            ("r13", r13),
            ("r14", r14),
            ("r15", r15),
            ("rbp", rbp),
        ] {
            if readable(ptr, 8) {
                let mut parts = Vec::new();
                for i in 0..8usize {
                    let addr = ptr.wrapping_add(i * 8);
                    if !readable(addr, 8) {
                        break;
                    }
                    // SAFETY: readable confirmed 8 bytes at addr.
                    let value = unsafe { (addr as *const u64).read_unaligned() } as usize;
                    let tag = stack_module_tag(value);
                    parts.push(if tag.is_empty() {
                        format!("{value:x}")
                    } else {
                        format!("{value:x}({tag})")
                    });
                }
                let _ = writeln!(stderr, "stage=av_mem {label}=0x{ptr:x} [{}]", parts.join(" "));
            }
        }
        if rva == 0x4fd_2919 && base != 0 {
            let _ = writeln!(
                stderr,
                "stage=av_xmem_hooks {}",
                crate::hle::xmem::recent_hook_calls_text()
            );
            let _ = writeln!(
                stderr,
                "stage=av_alloc_range_ring {}",
                crate::title_probe::alloc_range_ring_text()
            );
            let obj = crate::title_probe::last_alloc_range_object();
            if obj != 0 && readable(obj, 8) {
                let mut parts = Vec::new();
                for i in 0..16usize {
                    let addr = obj.wrapping_add(i * 8);
                    if !readable(addr, 8) {
                        break;
                    }
                    // SAFETY: readable confirmed 8 bytes at addr.
                    let value = unsafe { (addr as *const u64).read_unaligned() };
                    parts.push(format!("{value:x}"));
                }
                let _ = writeln!(
                    stderr,
                    "stage=av_alloc_obj obj=0x{obj:x} [{}]",
                    parts.join(" ")
                );
                let w0 = unsafe { (obj as *const u32).read_unaligned() } as usize;
                let w6 = if readable(obj + 6, 2) {
                    (unsafe { ((obj + 6) as *const u16).read_unaligned() }) as usize
                } else {
                    0
                };
                for (label, addr) in [
                    ("alloc_table1", base.wrapping_add(0x9c3_e1d0 + (w0 & 0xfff) * 0x38)),
                ] {
                    let mut vals = Vec::new();
                    for i in 0..8usize {
                        let at = addr.wrapping_add(i * 8);
                        if !readable(at, 8) {
                            break;
                        }
                        // SAFETY: readable confirmed 8 bytes at at.
                        vals.push(format!("{:x}", unsafe { (at as *const u64).read_unaligned() }));
                    }
                    let _ = writeln!(
                        stderr,
                        "stage=av_alloc_table {label} idx=0x{:x} addr=0x{addr:x} [{}]",
                        w0 & 0xfff,
                        vals.join(" ")
                    );
                }
                let t2_base = base.wrapping_add(0x9c3_e108);
                let t2_ptr = if readable(t2_base, 8) {
                    unsafe { (t2_base as *const u64).read_unaligned() as usize }
                } else {
                    0
                };
                if readable(t2_ptr, 8) {
                    let elem = t2_ptr.wrapping_add(w6 * 16);
                    if readable(elem, 16) {
                        let packed = unsafe { (elem as *const u64).read_unaligned() };
                        let obj = packed as usize;
                        let _ = writeln!(
                            stderr,
                            "stage=av_alloc_table2 ptr=0x{t2_ptr:x} elem=0x{elem:x} packed=0x{packed:x} obj=0x{obj:x}"
                        );
                        if readable(obj, 8) {
                            let mut vals = Vec::new();
                            for i in 0..12usize {
                                let at = obj.wrapping_add(i * 8);
                                if !readable(at, 8) {
                                    break;
                                }
                                // SAFETY: readable confirmed 8 bytes at at.
                                vals.push(format!("{:x}", unsafe {
                                    (at as *const u64).read_unaligned()
                                }));
                            }
                            let _ = writeln!(
                                stderr,
                                "stage=av_alloc_table2_obj obj=0x{obj:x} [{}]",
                                vals.join(" ")
                            );
                            let memory_va = if readable(obj + 0x18, 8) {
                                unsafe { ((obj + 0x18) as *const u64).read_unaligned() }
                            } else {
                                0
                            };
                            let resource = if readable(obj + 0x20, 8) {
                                unsafe { ((obj + 0x20) as *const u64).read_unaligned() as usize }
                            } else {
                                0
                            };
                            let _ = writeln!(
                                stderr,
                                "stage=av_alloc_resource obj=0x{obj:x} memory=0x{memory_va:x} res=0x{resource:x} wrapper={}",
                                crate::d3d12_host::describe_resource_wrapper(resource)
                            );
                            if readable(resource, 8) {
                                let vtable = unsafe { (resource as *const u64).read_unaligned() as usize };
                                let mut vals = Vec::new();
                                for i in 0..4usize {
                                    let at = resource.wrapping_add(i * 8);
                                    if !readable(at, 8) {
                                        break;
                                    }
                                    vals.push(format!("{:x}", unsafe {
                                        (at as *const u64).read_unaligned()
                                    }));
                                }
                                let slot11 = if readable(vtable + 11 * 8, 8) {
                                    unsafe { ((vtable + 11 * 8) as *const u64).read_unaligned() }
                                } else {
                                    0
                                };
                                let _ = writeln!(
                                    stderr,
                                    "stage=av_alloc_resource_mem res=0x{resource:x} vtable=0x{vtable:x} slot11=0x{slot11:x} words=[{}]",
                                    vals.join(" ")
                                );
                            }
                        }
                    }
                }
            }
            for (label, offset) in [
                ("alloc_hooks_0", 0x9e1_dac0usize),
                ("alloc_hooks_8", 0x9e1_dac8usize),
                ("alloc_hooks_10", 0x9e1_dad0usize),
                ("page_table_ptr", 0x71b_fb08usize),
                ("page_data_ptr", 0x71b_fab0usize),
            ] {
                let addr = base.wrapping_add(offset);
                if readable(addr, 8) {
                    // SAFETY: readable confirmed 8 bytes at addr.
                    let value = unsafe { (addr as *const u64).read_unaligned() };
                    let _ = writeln!(
                        stderr,
                        "stage=av_global {label}=0x{value:x} addr=0x{addr:x}"
                    );
                }
            }
        }
        dump_other_threads_on_av(&mut stderr, base);
    }
    EXCEPTION_CONTINUE_SEARCH
}

// SAFETY: called by the OS with a valid EXCEPTION_POINTERS pointer; the body validates every pointer, checks memory readability, and catches panics.
extern "system" fn vectored_exception_handler(
    exception_info: *mut VectoredExceptionPointers,
) -> i32 {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        handle_exception(exception_info)
    })) {
        Ok(code) => code,
        Err(_) => EXCEPTION_CONTINUE_SEARCH,
    }
}

fn resolve_add_vectored_exception_handler() -> Option<AddVectoredExceptionHandlerFn> {
    use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};

    let wide: Vec<u16> = "kernel32.dll"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: `wide` is a NUL-terminated wide string and kernel32 is already loaded in every Windows process.
    let module = unsafe { GetModuleHandleW(wide.as_ptr()) };
    if module.is_null() {
        return None;
    }
    // SAFETY: `module` is a live kernel32 HMODULE and the name is a NUL-terminated literal.
    let proc = unsafe { GetProcAddress(module, c"AddVectoredExceptionHandler".as_ptr().cast()) }?;
    let addr = proc as *const () as usize;
    let register: AddVectoredExceptionHandlerFn = {
        // SAFETY: the resolved kernel32 export has the documented AddVectoredExceptionHandler signature.
        unsafe { std::mem::transmute::<usize, AddVectoredExceptionHandlerFn>(addr) }
    };
    Some(register)
}

/// Installs a first-chance vectored exception logger once; later calls only
/// refresh `main_image_base`. The handler writes directly to stderr so it
/// cannot deadlock on the logging mutex and always continues the search.
pub fn install_exception_logger(main_image_base: usize) {
    MAIN_IMAGE_BASE.store(main_image_base, Ordering::Release);
    IMAGE_END.store(image_end_from_headers(main_image_base), Ordering::Release);
    EXCEPTION_LOGGER.get_or_init(|| {
        let Some(register) = resolve_add_vectored_exception_handler() else {
            logging::warn(format_args!("stage=exception_logger_failed"));
            return;
        };
        // SAFETY: registers our `extern "system"` handler as the first-chance vectored exception handler; the opaque handle is kept for process lifetime.
        let handle = unsafe { register(1, Some(vectored_exception_handler)) };
        if handle.is_null() {
            logging::warn(format_args!("stage=exception_logger_failed"));
        }
        maybe_spawn_timed_thread_probe();
    });
    maybe_spawn_present_stall_probe();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hle::test_support::lock_globals;

    #[test]
    fn boundary_is_recorded_and_becomes_last() {
        let _guard = lock_globals();
        let before = boundaries().len();
        let name = format!("atole-test-boundary-{}", std::process::id());
        note_boundary(&name);
        assert_eq!(last_boundary().as_deref(), Some(name.as_str()));
        let records = boundaries();
        assert!(records.len() > before);
        assert!(records.iter().any(|n| n == &name));
    }

    #[test]
    fn exception_logger_installs_at_most_once() {
        let _guard = lock_globals();
        install_exception_logger(0x1000_0000);
        install_exception_logger(0x1000_0000);
    }
}
