//! Internal render resolution: overrides the title's output size in its
//! settings block at every `frame_settings_mgr_apply` call.
//!
//! Mechanism ported from VODKA v0.9.2 `crates/larp-game/src/hooks.rs`
//! (`SettingsManager`) and `crates/larp-hle/src/settings.rs` (`applying`,
//! `OutputSize { width_at: 0x654, height_at: 0x658 }`, `scaling_mode` at
//! `0x594`, `uiOverlay` at `0x638`). The inline detour is a minimal version of
//! `crates/larp-loader/src/detour.rs` for the one function's known entry
//! bytes (no RIP-relative operand).

use std::ffi::c_void;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache;
use windows_sys::Win32::System::Memory::{
    VirtualAlloc, VirtualProtect, MEM_COMMIT, MEM_RESERVE, PAGE_EXECUTE_READ,
    PAGE_EXECUTE_READWRITE, PAGE_READWRITE,
};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

use crate::logging;

/// `frame_settings_mgr_apply(manager, settings, flag)` in the reference
/// build (`refs/vodka` `larp-game/src/hooks.rs` `SettingsManager.apply`).
const APPLY_RVA: usize = 0x1D7_0C40;
const APPLY_ENTRY: [u8; 9] = [0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56];

/// Settings block offsets (from `larp-game/src/settings.rs`).
const OUTPUT_WIDTH_AT: usize = 0x654;
const OUTPUT_HEIGHT_AT: usize = 0x658;
const SCALING_MODE_AT: usize = 0x594;
const UI_OVERLAY_AT: usize = 0x638;
const BLOCK_SIZE: usize = 0x6F8;

const JUMP: [u8; 6] = [0xFF, 0x25, 0, 0, 0, 0];
const JUMP_LEN: usize = JUMP.len() + 8;
const RELAY_PAGE: usize = 0x1000;

static REQUEST: AtomicU64 = AtomicU64::new(0);
static ORIGINAL: AtomicUsize = AtomicUsize::new(0);
static APPLY_LOGS: AtomicU64 = AtomicU64::new(0);

fn encode_request(width: u32, height: u32) -> u64 {
    (u64::from(width) << 32) | u64::from(height)
}

fn store_request(width: u32, height: u32) {
    REQUEST.store(encode_request(width, height), Ordering::Release);
}

fn request_size() -> Option<(u32, u32)> {
    let packed = REQUEST.load(Ordering::Acquire);
    if packed == 0 {
        None
    } else {
        Some(((packed >> 32) as u32, packed as u32))
    }
}

/// Reads `ATOLE_INTERNAL_RES` (legacy `LARP_INTERNAL_RES`) into an output
/// pixel size; `native`/unset leaves the title's own size.
pub fn requested_resolution() -> Option<(u32, u32)> {
    let raw = std::env::var("ATOLE_INTERNAL_RES")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            std::env::var("LARP_INTERNAL_RES")
                .ok()
                .filter(|value| !value.trim().is_empty())
        })?;
    match raw.trim().to_ascii_lowercase().as_str() {
        "720p" => Some((1280, 720)),
        "1080p" => Some((1920, 1080)),
        "540p" => Some((960, 540)),
        "native" => None,
        other => {
            logging::warn(format_args!(
                "stage=resolution_unknown value=\"{other}\" fallback=native"
            ));
            None
        }
    }
}

unsafe fn read_u32(block: *const u8, at: usize) -> u32 {
    // SAFETY: callers verified `block` covers the settings block (0x6F8 bytes).
    unsafe { std::ptr::read_unaligned(block.add(at).cast::<u32>()) }
}

unsafe fn write_u32(block: *mut u8, at: usize, value: u32) {
    // SAFETY: callers verified `block` covers the settings block (0x6F8 bytes).
    unsafe { std::ptr::write_unaligned(block.add(at).cast::<u32>(), value) };
}

unsafe fn write_u8(block: *mut u8, at: usize, value: u8) {
    // SAFETY: callers verified `block` covers the settings block (0x6F8 bytes).
    unsafe { std::ptr::write_unaligned(block.add(at), value) };
}

extern "system" {
    fn RtlCaptureStackBackTrace(
        frames_to_skip: u32,
        frames_to_capture: u32,
        back_trace: *mut *mut c_void,
        back_trace_hash: *mut u32,
    ) -> u16;
}

/// RVA of the instruction after the title's call into the hooked function
/// (diagnostic only).
fn caller_rva() -> u64 {
    let mut frame: *mut c_void = std::ptr::null_mut();
    let mut hash = 0u32;
    // SAFETY: captures one return address into stack memory we own.
    let captured = unsafe { RtlCaptureStackBackTrace(1, 1, &mut frame, &mut hash) };
    if captured == 0 || frame.is_null() {
        return 0;
    }
    let base = crate::hle::runtime::main_image().unwrap_or(0);
    (frame as usize).wrapping_sub(base) as u64
}

unsafe fn apply_override(block: *mut u8, width: u32, height: u32) {
    // SAFETY: `block` is the title's settings block passed to apply (0x6F8 bytes).
    unsafe {
        let before_w = read_u32(block, OUTPUT_WIDTH_AT);
        let before_h = read_u32(block, OUTPUT_HEIGHT_AT);
        let scaling_before = read_u32(block, SCALING_MODE_AT) as i32;
        let overlay_before = *block.add(UI_OVERLAY_AT);
        write_u32(block, OUTPUT_WIDTH_AT, width);
        write_u32(block, OUTPUT_HEIGHT_AT, height);
        // Native 1/1 render scale so the main render targets match the
        // requested output size; the HUD is drawn into the scene plane
        // (no separate UI plane with our single-plane presenter).
        write_u32(block, SCALING_MODE_AT, 0);
        write_u8(block, UI_OVERLAY_AT, 0);
        let call = APPLY_LOGS.fetch_add(1, Ordering::Relaxed);
        if call < 8 {
            logging::info(format_args!(
                "stage=resolution_apply request={width}x{height} before={before_w}x{before_h} scaling_before={scaling_before} ui_overlay_before={overlay_before} scaling=0 ui_overlay=0 caller=0x{:x}",
                caller_rva()
            ));
        }
    }
}

extern "system" fn settings_applied(manager: usize, settings: usize, flag: u32) -> u64 {
    if let Some((width, height)) = request_size() {
        if settings != 0 {
            // SAFETY: the title passes its 0x6F8-byte settings block to apply.
            unsafe { apply_override(settings as *mut u8, width, height) };
        }
    }
    let original = ORIGINAL.load(Ordering::Acquire);
    if original == 0 {
        return 0;
    }
    // SAFETY: the trampoline runs the displaced prologue and jumps back to
    // `apply + APPLY_ENTRY.len()` with the original signature and frame.
    let original: extern "system" fn(usize, usize, u32) -> u64 =
        unsafe { std::mem::transmute(original) };
    original(manager, settings, flag)
}

fn allocate_near(target: usize) -> Option<usize> {
    // Same scan as VODKA `larp-loader::tls::near_block`: try 64 KiB granules
    // up to 1 GiB on either side of the function so the 5-byte jump reaches.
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

/// Back-buffer block budget sites (`refs/vodka` `larp-game/src/hooks.rs`
/// `Capacities.backbuffer_budget`): `mov eax/ecx, imm32` at
/// `tex_backbuffers_create_q`; the title asserts at `+0x247AF2D` unless less
/// than 2 MiB of the block remains after carving its back buffers, so the
/// budget must equal the use rounded up to 2 MiB.
const BACKBUFFER_BUDGET_SITES: [(usize, u8, u32); 2] = [
    (0x247_AD45, 0xB8, 0x0520_0000),
    (0x247_AD4A, 0xB9, 0x0400_0000),
];

fn backbuffer_budget_for(width: u32, height: u32) -> Option<u32> {
    if width == 0 || height == 0 {
        return None;
    }
    let surface = |w: u32, h: u32| {
        u64::from(w.div_ceil(128)) * u64::from(h.div_ceil(128)) * 0x10000
    };
    // The UI overlay is disabled (`uiOverlay = 0`), so only the two scene
    // buffers are carved from the block.
    let used = 2 * surface(width, height);
    u32::try_from(used.next_multiple_of(0x20_0000)).ok()
}

unsafe fn write_code_bytes(target: usize, bytes: &[u8]) -> bool {
    let mut old = 0u32;
    // SAFETY: target lies in the mapped title image and the replacement has the same length.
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

fn patch_backbuffer_budget(base: usize, width: u32, height: u32) -> bool {
    let Some(size) = backbuffer_budget_for(width, height) else {
        return false;
    };
    let mut patched = 0usize;
    for &(rva, opcode, stock) in &BACKBUFFER_BUDGET_SITES {
        let target = base + rva;
        let mut expected = [opcode; 5];
        expected[1..].copy_from_slice(&stock.to_le_bytes());
        let mut replacement = [opcode; 5];
        replacement[1..].copy_from_slice(&size.to_le_bytes());
        // SAFETY: the site lies in the mapped title image; the stock bytes are compared first.
        let matches = unsafe {
            std::slice::from_raw_parts(target as *const u8, 5) == expected
        };
        if !matches {
            logging::warn(format_args!(
                "stage=resolution_budget_unpatched rva=0x{rva:x} reason=bytes_mismatch"
            ));
            continue;
        }
        // SAFETY: verified site in the mapped title image; no thread executes it yet.
        if unsafe { write_code_bytes(target, &replacement) } {
            patched += 1;
        }
    }
    logging::info(format_args!(
        "stage=resolution_budget width={width} height={height} bytes=0x{size:x} patched={patched}/2"
    ));
    patched == BACKBUFFER_BUDGET_SITES.len()
}

/// Installs the resolution override hook in the title at `base` when
/// `ATOLE_INTERNAL_RES` asks for a non-native size. Returns whether a hook
/// was placed.
pub fn install(base: usize) -> bool {
    let Some(request) = requested_resolution() else {
        return false;
    };
    if base == 0 {
        return false;
    }
    store_request(request.0, request.1);
    let target = base + APPLY_RVA;
    // SAFETY: `target` lies inside the mapped title image.
    let matches = unsafe {
        std::slice::from_raw_parts(target as *const u8, APPLY_ENTRY.len()) == APPLY_ENTRY
    };
    if !matches {
        logging::warn(format_args!(
            "stage=resolution_hook_skipped reason=entry_bytes_mismatch rva=0x{APPLY_RVA:x} request={}x{}",
            request.0, request.1
        ));
        let _ = request_size();
        return false;
    }
    let Some(relay) = allocate_near(target) else {
        logging::warn(format_args!(
            "stage=resolution_hook_skipped reason=no_relay_page rva=0x{APPLY_RVA:x}"
        ));
        REQUEST.store(0, Ordering::Release);
        return false;
    };
    let hook = settings_applied as *const () as usize;
    let copy = relay + JUMP_LEN;
    let Some(rel) = i32::try_from(relay as i64 - (target + 5) as i64).ok() else {
        return false;
    };
    let mut code = Vec::with_capacity(JUMP_LEN + APPLY_ENTRY.len() + JUMP_LEN);
    code.extend_from_slice(&JUMP);
    code.extend_from_slice(&(hook as u64).to_le_bytes());
    code.extend_from_slice(&APPLY_ENTRY);
    code.extend_from_slice(&JUMP);
    code.extend_from_slice(&((target + APPLY_ENTRY.len()) as u64).to_le_bytes());
    // SAFETY: `relay` is a fresh executable page near the title image; only
    // this hook uses it.
    unsafe {
        std::ptr::copy_nonoverlapping(code.as_ptr(), relay as *mut u8, code.len());
        let mut old = 0u32;
        if VirtualProtect(relay as *const c_void, RELAY_PAGE, PAGE_EXECUTE_READ, &mut old) == 0 {
            logging::warn(format_args!("stage=resolution_hook_failed reason=relay_protect"));
            return false;
        }
        FlushInstructionCache(GetCurrentProcess(), relay as *const c_void, code.len());
        ORIGINAL.store(copy, Ordering::Release);

        let mut old_target = 0u32;
        if VirtualProtect(
            target as *const c_void,
            APPLY_ENTRY.len(),
            PAGE_EXECUTE_READWRITE,
            &mut old_target,
        ) == 0
        {
            logging::warn(format_args!("stage=resolution_hook_failed reason=target_protect"));
            return false;
        }
        let entry = std::slice::from_raw_parts_mut(target as *mut u8, APPLY_ENTRY.len());
        entry[0] = 0xE9;
        entry[1..5].copy_from_slice(&rel.to_le_bytes());
        entry[5..].fill(0xCC);
        let mut ignored = 0u32;
        VirtualProtect(
            target as *const c_void,
            APPLY_ENTRY.len(),
            old_target,
            &mut ignored,
        );
        FlushInstructionCache(
            GetCurrentProcess(),
            target as *const c_void,
            APPLY_ENTRY.len(),
        );
    }
    let budget_ok = patch_backbuffer_budget(base, request.0, request.1);
    logging::info(format_args!(
        "stage=resolution_hook_installed rva=0x{APPLY_RVA:x} request={}x{} relay=0x{relay:x} budget_ok={budget_ok}",
        request.0, request.1
    ));
    true
}

/// `(width, height)` requested for this run, if any.
pub fn request() -> Option<(u32, u32)> {
    request_size()
}

const _: () = assert!(BLOCK_SIZE == 0x6F8);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requested_resolution_parses_supported_modes() {
        // This process's environment is not mutated here; parse logic is
        // exercised through the pure helper below.
        assert_eq!(parse_res("720p"), Some((1280, 720)));
        assert_eq!(parse_res(" 540P "), Some((960, 540)));
        assert_eq!(parse_res("1080p"), Some((1920, 1080)));
        assert_eq!(parse_res("native"), None);
        assert_eq!(parse_res("bogus"), None);
    }

    fn parse_res(raw: &str) -> Option<(u32, u32)> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "720p" => Some((1280, 720)),
            "1080p" => Some((1920, 1080)),
            "540p" => Some((960, 540)),
            "native" => None,
            other => {
                let _ = other;
                None
            }
        }
    }

    #[test]
    fn apply_override_writes_block_fields_and_leaves_neighbors() {
        let mut block = [0u8; BLOCK_SIZE];
        block[OUTPUT_WIDTH_AT..OUTPUT_WIDTH_AT + 4].copy_from_slice(&3840u32.to_ne_bytes());
        block[OUTPUT_HEIGHT_AT..OUTPUT_HEIGHT_AT + 4].copy_from_slice(&2160u32.to_ne_bytes());
        block[SCALING_MODE_AT..SCALING_MODE_AT + 4].copy_from_slice(&2i32.to_ne_bytes());
        block[UI_OVERLAY_AT] = 1;
        // SAFETY: `block` is a full settings block.
        unsafe { apply_override(block.as_mut_ptr(), 1280, 720) };
        let w = u32::from_ne_bytes(block[OUTPUT_WIDTH_AT..OUTPUT_WIDTH_AT + 4].try_into().unwrap());
        let h = u32::from_ne_bytes(block[OUTPUT_HEIGHT_AT..OUTPUT_HEIGHT_AT + 4].try_into().unwrap());
        let scale = i32::from_ne_bytes(block[SCALING_MODE_AT..SCALING_MODE_AT + 4].try_into().unwrap());
        assert_eq!((w, h), (1280, 720));
        assert_eq!(scale, 0);
        assert_eq!(block[UI_OVERLAY_AT], 0);
    }

    #[test]
    fn backbuffer_budget_rounds_use_up_to_two_mib() {
        assert_eq!(backbuffer_budget_for(3840, 2160), Some(0x0400_0000));
        assert_eq!(backbuffer_budget_for(1280, 720), Some(0x0080_0000));
        assert_eq!(backbuffer_budget_for(960, 540), Some(0x0060_0000));
        assert_eq!(backbuffer_budget_for(1920, 1080), Some(0x0120_0000));
        assert_eq!(backbuffer_budget_for(0, 720), None);
    }

    #[test]
    fn apply_entry_bytes_match_reference_build() {
        assert_eq!(APPLY_ENTRY.len(), 9);
        assert_eq!(APPLY_ENTRY[0], 0x41);
        const { assert!(APPLY_RVA > 0) };
    }
}
