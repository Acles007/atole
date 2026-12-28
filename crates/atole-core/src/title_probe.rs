//! Diagnostic-only detours on title entry points known from `refs/vodka`
//! (`crates/larp-game/src/hooks.rs`, build 1.0.2.1) that report loading /
//! world progress (render phases, ingame tick, streaming pager, video
//! write-back). Enabled only when `ATOLE_TRACE_TITLE=1`; otherwise nothing is
//! patched.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};

use windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache;
use windows_sys::Win32::System::Memory::{
    VirtualAlloc, VirtualProtect, MEM_COMMIT, MEM_RESERVE, PAGE_EXECUTE_READ,
    PAGE_EXECUTE_READWRITE, PAGE_READWRITE,
};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

use crate::logging;

#[derive(Clone, Copy, PartialEq, Eq)]
enum ProbeMode {
    Off,
    StateOnly,
    Full,
}

fn mode() -> ProbeMode {
    static MODE: OnceLock<ProbeMode> = OnceLock::new();
    *MODE.get_or_init(|| match std::env::var_os("ATOLE_TRACE_TITLE") {
        None => ProbeMode::Off,
        Some(v) if v.is_empty() || v == "0" => ProbeMode::Off,
        Some(v) if v.eq_ignore_ascii_case("state") => ProbeMode::StateOnly,
        Some(_) => ProbeMode::Full,
    })
}

fn enabled() -> bool {
    mode() != ProbeMode::Off
}

const JUMP_ABS: [u8; 6] = [0xFF, 0x25, 0, 0, 0, 0];
const RELAY_STEP: usize = 0x1_0000;

fn alloc_code(code: &[u8]) -> Option<usize> {
    // SAFETY: fresh process memory, filled below.
    let page = unsafe {
        VirtualAlloc(
            std::ptr::null(),
            0x1000,
            MEM_COMMIT | MEM_RESERVE,
            PAGE_EXECUTE_READWRITE,
        )
    };
    if page.is_null() {
        return None;
    }
    finish_code(page as usize, code)
}

/// Temporary diagnostic: logs `ReleaseSemaphore` calls made by the title so
/// the loading-screen semaphore waiter can be traced. Full trace mode only.
static ORIG_RELEASE_SEM: AtomicUsize = AtomicUsize::new(0);
type ReleaseSemaphoreFn = unsafe extern "system" fn(*mut c_void, i32, *mut i32) -> i32;

extern "system" fn release_semaphore_hook(
    handle: *mut c_void,
    release_count: i32,
    previous_count: *mut i32,
) -> i32 {
    let base = MAIN_BASE.load(Ordering::Acquire);
    let cf8 = if base != 0 {
        // SAFETY: offset lies inside the mapped title image.
        unsafe { *(base.wrapping_add(0xA21_0CF8) as *const u64) }
    } else {
        0
    };
    static LOGGED: AtomicU64 = AtomicU64::new(0);
    let count = LOGGED.fetch_add(1, Ordering::Relaxed);
    if handle as usize == cf8 as usize || count < 24 {
        logging::info(format_args!(
            "stage=title_sync release_sem handle=0x{:x} count={release_count} prev_out={} cf8=0x{cf8:x}",
            handle as usize,
            if previous_count.is_null() {
                "null".to_owned()
            } else {
                format!("{}", previous_count as usize)
            }
        ));
    }
    let original = ORIG_RELEASE_SEM.load(Ordering::Acquire);
    if original == 0 {
        return 0;
    }
    // SAFETY: `original` is the IAT-resolved ReleaseSemaphore pointer.
    let f: ReleaseSemaphoreFn = unsafe { std::mem::transmute(original) };
    unsafe { f(handle, release_count, previous_count) }
}

fn install_release_semaphore_probe(base: usize) -> bool {
    const IAT_RVA: usize = 0x679_3B08;
    let slot = base.wrapping_add(IAT_RVA) as *mut usize;
    // SAFETY: the IAT slot lies inside the mapped title image.
    let original = unsafe { slot.read() };
    if original == 0 || ORIG_RELEASE_SEM.load(Ordering::Acquire) != 0 {
        return false;
    }
    ORIG_RELEASE_SEM.store(original, Ordering::Release);
    // SAFETY: toggles page protection for the single IAT pointer word.
    unsafe {
        let mut old = 0u32;
        if VirtualProtect(
            slot.cast(),
            std::mem::size_of::<usize>(),
            PAGE_READWRITE,
            &mut old,
        ) == 0
        {
            return false;
        }
        slot.write(release_semaphore_hook as *const () as usize);
        let mut ignored = 0u32;
        VirtualProtect(slot.cast(), std::mem::size_of::<usize>(), old, &mut ignored);
    }
    true
}

fn alloc_code_near(target: usize, code: &[u8]) -> Option<usize> {
    for k in 0..(1usize << 14) {
        for hint in [
            target.checked_sub(RELAY_STEP + k * RELAY_STEP),
            target.checked_add(RELAY_STEP + k * RELAY_STEP),
        ] {
            let Some(hint) = hint else { continue };
            // SAFETY: a fresh allocation at a free address (or null).
            let page = unsafe {
                VirtualAlloc(
                    hint as *const c_void,
                    0x1000,
                    MEM_COMMIT | MEM_RESERVE,
                    PAGE_READWRITE,
                )
            };
            if !page.is_null() {
                return finish_code(page as usize, code);
            }
        }
    }
    None
}

fn finish_code(page: usize, code: &[u8]) -> Option<usize> {
    // SAFETY: fresh 0x1000-byte page; source is a short local slice.
    unsafe {
        std::ptr::copy_nonoverlapping(code.as_ptr(), page as *mut u8, code.len());
        let mut old = 0u32;
        if VirtualProtect(page as *const c_void, 0x1000, PAGE_EXECUTE_READ, &mut old) == 0 {
            return None;
        }
        FlushInstructionCache(GetCurrentProcess(), page as *const c_void, code.len());
    }
    Some(page)
}

fn install_detour(
    name: &'static str,
    base: usize,
    rva: usize,
    entry: &'static [u8],
    handler: usize,
    trampoline: &'static AtomicUsize,
) -> bool {
    let target = base + rva;
    if entry.len() < 5 {
        return false;
    }
    // SAFETY: target lies in the mapped title image.
    let matches = unsafe {
        std::slice::from_raw_parts(target as *const u8, entry.len()) == entry
    };
    if !matches {
        logging::warn(format_args!(
            "stage=title_probe_skipped name={name} reason=entry_mismatch rva=0x{rva:x}"
        ));
        return false;
    }
    let mut tramp = Vec::with_capacity(entry.len() + 14);
    tramp.extend_from_slice(entry);
    tramp.extend_from_slice(&JUMP_ABS);
    tramp.extend_from_slice(&((target + entry.len()) as u64).to_le_bytes());
    let Some(tramp_addr) = alloc_code(&tramp) else {
        logging::warn(format_args!("stage=title_probe_skipped name={name} reason=tramp_alloc"));
        return false;
    };
    let mut relay = Vec::with_capacity(14);
    relay.extend_from_slice(&JUMP_ABS);
    relay.extend_from_slice(&(handler as u64).to_le_bytes());
    let Some(relay_addr) = alloc_code_near(target, &relay) else {
        logging::warn(format_args!("stage=title_probe_skipped name={name} reason=relay_alloc"));
        return false;
    };
    let Ok(rel) = i32::try_from(relay_addr as i64 - (target + 5) as i64) else {
        logging::warn(format_args!("stage=title_probe_skipped name={name} reason=relay_range"));
        return false;
    };
    let mut patch = vec![0x90u8; entry.len()];
    patch[0] = 0xE9;
    patch[1..5].copy_from_slice(&rel.to_le_bytes());
    // SAFETY: verified site in the mapped title image; no title code runs yet.
    unsafe {
        let mut old = 0u32;
        if VirtualProtect(
            target as *const c_void,
            entry.len(),
            PAGE_EXECUTE_READWRITE,
            &mut old,
        ) == 0
        {
            return false;
        }
        std::ptr::copy_nonoverlapping(patch.as_ptr(), target as *mut u8, patch.len());
        let mut ignored = 0u32;
        VirtualProtect(target as *const c_void, entry.len(), old, &mut ignored);
        FlushInstructionCache(GetCurrentProcess(), target as *const c_void, entry.len());
    }
    trampoline.store(tramp_addr, Ordering::Release);
    logging::info(format_args!(
        "stage=title_probe_installed name={name} rva=0x{rva:x} trampoline=0x{tramp_addr:x}"
    ));
    true
}

fn call_trampoline(slot: &AtomicUsize, a: usize, b: usize, c: usize, d: usize) -> usize {
    let address = slot.load(Ordering::Acquire);
    if address == 0 {
        return 0;
    }
    // SAFETY: the trampoline runs the displaced prologue and jumps back into
    // the original function with the same arguments.
    let f: unsafe extern "system" fn(usize, usize, usize, usize) -> usize =
        unsafe { std::mem::transmute(address) };
    unsafe { f(a, b, c, d) }
}

fn log_every(name: &'static str, count: u64, limit: u64, every: u64, detail: impl FnOnce() -> String) {
    if count <= limit || count.is_multiple_of(every) {
        logging::info(format_args!(
            "stage=title_probe name={name} count={count} {}",
            detail()
        ));
    }
}

/// Logs the title's streaming pager budget counters (`refs/vodka`
/// `hooks::StreamPager`: `used=0x98D26D8`, `starved=0x98D26D0`,
/// `budget=0x9C3E060`, windows at `0x9E1DAC0`/`0x9E1DAC8`/`0x9E1DAD0`).
pub(crate) fn log_pager_state(frame: u64) {
    if !enabled() {
        return;
    }
    let base = MAIN_BASE.load(Ordering::Acquire);
    if base == 0 {
        return;
    }
    // SAFETY: offsets lie inside the mapped title image, which stays mapped
    // for the process lifetime.
    unsafe {
        let read_u64 = |rva: usize| -> u64 { *(base.wrapping_add(rva) as *const u64) };
        let read_u32 = |rva: usize| -> u32 { *(base.wrapping_add(rva) as *const u32) };
        let read_u8 = |rva: usize| -> u8 { *(base.wrapping_add(rva) as *const u8) };
        let (ts_live, ts_retired, ts_pending, ts_live_n, ts_retired_n, ts_pending_n) =
            crate::d3d12_host::title_shadow_budget_snapshot();
        logging::info(format_args!(
            "stage=title_pager frame={frame} used={} budget={} starved={} window_a=0x{:x} window_size=0x{:x} window_b=0x{:x} state={} step={} done_flag={} pending_a=0x{:x} pending_b=0x{:x} h_ce0=0x{:x} h_ce8=0x{:x} h_cf0=0x{:x} h_cf8=0x{:x} h_d00=0x{:x} h_d08=0x{:x} d18=0x{:x} tick_flag={} mgr={} loadcam_en={} loadcam_a=0x{:x} loadcam_b=0x{:x} shadow_live={} shadow_retired={} shadow_pending={} shadow_n={}/{}/{}",
            read_u64(0x98D_26D8),
            read_u64(0x9C3_E060),
            read_u32(0x98D_26D0),
            read_u64(0x9E1_DAC0),
            read_u64(0x9E1_DAC8),
            read_u64(0x9E1_DAD0),
            read_u32(0x98F_828C),
            read_u32(0x684_2894),
            read_u8(0x712_7450),
            read_u64(0xA21_0D60),
            read_u64(0xA21_0D70),
            read_u64(0xA21_0CE0),
            read_u64(0xA21_0CE8),
            read_u64(0xA21_0CF0),
            read_u64(0xA21_0CF8),
            read_u64(0xA21_0D00),
            read_u64(0xA21_0D08),
            read_u64(0xA21_0D18),
            read_u8(0x745_3DB8),
            read_u64(0xA21_0CC0),
            read_u8(0x745_3CC0),
            read_u64(0x713_4AB0),
            read_u64(0x713_4AB8),
            ts_live,
            ts_retired,
            ts_pending,
            ts_live_n,
            ts_retired_n,
            ts_pending_n,
        ));
    }
}

// --- frame_render_phase_invoke(record) -------------------------------------

static PHASE_TRAMP: AtomicUsize = AtomicUsize::new(0);
static PHASE_COUNT: AtomicU64 = AtomicU64::new(0);

extern "system" fn phase_invoke_handler(record: usize) -> usize {
    let id = if record == 0 {
        0
    } else {
        // SAFETY: the record's phase number is its dword at +0x18
        // (refs/vodka hooks::RenderPhases.id).
        unsafe { *((record + 0x18) as *const u32) }
    };
    let count = PHASE_COUNT.fetch_add(1, Ordering::Relaxed) + 1;
    static SEEN: OnceLock<std::sync::Mutex<Vec<u32>>> = OnceLock::new();
    let seen = SEEN.get_or_init(|| std::sync::Mutex::new(Vec::new()));
    let is_new = {
        let mut seen = seen.lock().unwrap_or_else(|e| e.into_inner());
        if seen.contains(&id) {
            false
        } else if seen.len() < 64 {
            seen.push(id);
            true
        } else {
            false
        }
    };
    if is_new || count.is_multiple_of(2048) {
        logging::info(format_args!(
            "stage=title_probe name=phase_invoke count={count} id={id} record=0x{record:x}"
        ));
    }
    call_trampoline(&PHASE_TRAMP, record, 0, 0, 0)
}

// --- frame_render_phases_create() ------------------------------------------

static PHASES_CREATE_TRAMP: AtomicUsize = AtomicUsize::new(0);
static PHASES_CREATE_COUNT: AtomicU64 = AtomicU64::new(0);

extern "system" fn phases_create_handler() -> usize {
    let count = PHASES_CREATE_COUNT.fetch_add(1, Ordering::Relaxed) + 1;
    logging::info(format_args!(
        "stage=title_probe name=render_phases_create count={count} event=enter"
    ));
    let result = call_trampoline(&PHASES_CREATE_TRAMP, 0, 0, 0, 0);
    logging::info(format_args!(
        "stage=title_probe name=render_phases_create count={count} event=exit"
    ));
    result
}

// --- frame_game_state_ingame_tick_q(state) ---------------------------------

static INGAME_TRAMP: AtomicUsize = AtomicUsize::new(0);
static INGAME_COUNT: AtomicU64 = AtomicU64::new(0);

extern "system" fn ingame_tick_handler(state: usize) -> usize {
    let count = INGAME_COUNT.fetch_add(1, Ordering::Relaxed) + 1;
    log_every("ingame_tick", count, 4, 4096, || format!("state=0x{state:x}"));
    call_trampoline(&INGAME_TRAMP, state, 0, 0, 0)
}

// --- tex_bink_writeback_frame_planes(player) --------------------------------

static VIDEO_TRAMP: AtomicUsize = AtomicUsize::new(0);
static VIDEO_COUNT: AtomicU64 = AtomicU64::new(0);

extern "system" fn video_writeback_handler(player: usize) -> usize {
    let count = VIDEO_COUNT.fetch_add(1, Ordering::Relaxed) + 1;
    if count <= 8 || count.is_multiple_of(128) {
        let (no_textures, state, set) = if player != 0 {
            // SAFETY: offsets in the title's video player
            // (refs/vodka hooks::VideoPlanes).
            unsafe {
                (
                    *((player + 408) as *const u8),
                    *((player + 452) as *const u8),
                    *((player + 108) as *const u32),
                )
            }
        } else {
            (0, 0, 0)
        };
        logging::info(format_args!(
            "stage=title_probe name=video_writeback count={count} player=0x{player:x} no_textures={no_textures} state={state} set={set}"
        ));
    }
    call_trampoline(&VIDEO_TRAMP, player, 0, 0, 0)
}

// --- streaming pager entries -----------------------------------------------

static SPAN_ENCODE_TRAMP: AtomicUsize = AtomicUsize::new(0);
static SPAN_ENCODE_COUNT: AtomicU64 = AtomicU64::new(0);

extern "system" fn span_encode_handler(address: usize, size: usize) -> usize {
    let count = SPAN_ENCODE_COUNT.fetch_add(1, Ordering::Relaxed) + 1;
    log_every("span_encode", count, 4, 1024, || {
        format!("address=0x{address:x} size={size}")
    });
    call_trampoline(&SPAN_ENCODE_TRAMP, address, size, 0, 0)
}

static ALLOC_MAP_TRAMP: AtomicUsize = AtomicUsize::new(0);
static ALLOC_MAP_COUNT: AtomicU64 = AtomicU64::new(0);

extern "system" fn alloc_map_handler(cmds: usize, map: usize) -> usize {
    let count = ALLOC_MAP_COUNT.fetch_add(1, Ordering::Relaxed) + 1;
    log_every("pager_alloc_map", count, 4, 1024, || {
        format!("cmds=0x{cmds:x} map=0x{map:x}")
    });
    call_trampoline(&ALLOC_MAP_TRAMP, cmds, map, 0, 0)
}

static FREE_MAP_TRAMP: AtomicUsize = AtomicUsize::new(0);
static FREE_MAP_COUNT: AtomicU64 = AtomicU64::new(0);

extern "system" fn free_map_handler(cmds: usize, map: usize) -> usize {
    let count = FREE_MAP_COUNT.fetch_add(1, Ordering::Relaxed) + 1;
    log_every("pager_free_map", count, 4, 1024, || {
        format!("cmds=0x{cmds:x} map=0x{map:x}")
    });
    call_trampoline(&FREE_MAP_TRAMP, cmds, map, 0, 0)
}

static PAGER_INIT_TRAMP: AtomicUsize = AtomicUsize::new(0);
static PAGER_INIT_COUNT: AtomicU64 = AtomicU64::new(0);

extern "system" fn pager_init_handler(window_size: usize, pool_size: usize) -> usize {
    let count = PAGER_INIT_COUNT.fetch_add(1, Ordering::Relaxed) + 1;
    log_every("pager_init", count, 4, 1024, || {
        format!("window_size={window_size} pool_size={pool_size}")
    });
    call_trampoline(&PAGER_INIT_TRAMP, window_size, pool_size, 0, 0)
}

static ALLOC_RANGE_TRAMP: AtomicUsize = AtomicUsize::new(0);

fn alloc_range_ring() -> &'static Mutex<VecDeque<(usize, usize)>> {
    static RING: OnceLock<Mutex<VecDeque<(usize, usize)>>> = OnceLock::new();
    RING.get_or_init(|| Mutex::new(VecDeque::with_capacity(64)))
}

extern "system" fn alloc_range_handler(obj: usize, tag: usize, _: usize, _: usize) -> usize {
    {
        let mut ring = alloc_range_ring()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if ring.len() >= 64 {
            ring.pop_front();
        }
        ring.push_back((obj, tag));
    }
    call_trampoline(&ALLOC_RANGE_TRAMP, obj, tag, 0, 0)
}

pub(crate) fn alloc_range_ring_text() -> String {
    let ring = alloc_range_ring()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    ring.iter()
        .map(|&(obj, tag)| format!("obj=0x{obj:x}/tag=0x{tag:x}"))
        .collect::<Vec<_>>()
        .join(",")
}

pub(crate) fn last_alloc_range_object() -> usize {
    alloc_range_ring()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .back()
        .map_or(0, |&(obj, _)| obj)
}

static MAIN_BASE: AtomicUsize = AtomicUsize::new(0);

// --- loading tick wrapper (0x220a0b0) --------------------------------------

static TICK_TRAMP: AtomicUsize = AtomicUsize::new(0);
static TICK_COUNT: AtomicU64 = AtomicU64::new(0);

extern "system" fn loading_tick_handler(a: usize, b: usize, c: usize, d: usize) -> usize {
    let count = TICK_COUNT.fetch_add(1, Ordering::Relaxed) + 1;
    if count <= 8 || count.is_multiple_of(128) {
        logging::info(format_args!(
            "stage=title_probe name=loading_tick count={count} a=0x{a:x} b=0x{b:x} c=0x{c:x} d=0x{d:x}"
        ));
    }
    call_trampoline(&TICK_TRAMP, a, b, c, d)
}

// --- loading-screen event handlers (0x2206150 / 0x2205fd0) -----------------

static LOAD_EVENT_TRAMP: AtomicUsize = AtomicUsize::new(0);
static LOAD_EVENT_COUNT: AtomicU64 = AtomicU64::new(0);

extern "system" fn load_event_handler(event: usize) -> usize {
    let count = LOAD_EVENT_COUNT.fetch_add(1, Ordering::Relaxed) + 1;
    if count <= 8 || count.is_multiple_of(512) {
        let (vt, obj, code) = if event != 0 {
            // SAFETY: the title passes its live event object; the first
            // three words are its vtable, payload object and code.
            unsafe {
                (
                    *(event as *const usize),
                    *((event + 8) as *const usize),
                    *((event + 0x0c) as *const u32),
                )
            }
        } else {
            (0, 0, 0)
        };
        logging::info(format_args!(
            "stage=title_probe name=load_event count={count} event=0x{event:x} vt=0x{vt:x} obj=0x{obj:x} code={code}"
        ));
    }
    call_trampoline(&LOAD_EVENT_TRAMP, event, 0, 0, 0)
}

static UI_EVENT_TRAMP: AtomicUsize = AtomicUsize::new(0);
static UI_EVENT_COUNT: AtomicU64 = AtomicU64::new(0);

extern "system" fn ui_event_handler(event: usize) -> usize {
    let count = UI_EVENT_COUNT.fetch_add(1, Ordering::Relaxed) + 1;
    if count <= 8 || count.is_multiple_of(512) {
        let (vt, obj, code) = if event != 0 {
            // SAFETY: the title passes its live event object; the first
            // three words are its vtable, payload object and code.
            unsafe {
                (
                    *(event as *const usize),
                    *((event + 8) as *const usize),
                    *((event + 0x0c) as *const u32),
                )
            }
        } else {
            (0, 0, 0)
        };
        logging::info(format_args!(
            "stage=title_probe name=ui_event count={count} event=0x{event:x} vt=0x{vt:x} obj=0x{obj:x} code={code}"
        ));
    }
    call_trampoline(&UI_EVENT_TRAMP, event, 0, 0, 0)
}

/// Logs app state-machine transitions as observed through the state global
/// (`0x98F828C`), polled once per present. The setter is a single RIP-relative
/// store, so it cannot carry a relocated entry probe.
pub(crate) fn note_state_change(frame: u64) {
    if !enabled() {
        return;
    }
    let base = MAIN_BASE.load(Ordering::Acquire);
    if base == 0 {
        return;
    }
    // SAFETY: the offset lies inside the mapped title image.
    let state = unsafe { *(base.wrapping_add(0x98F_828C) as *const u32) };
    static LAST: AtomicUsize = AtomicUsize::new(usize::MAX);
    let last = LAST.load(Ordering::Relaxed);
    if last != state as usize && LAST.swap(state as usize, Ordering::Relaxed) != state as usize {
        // SAFETY: offsets lie inside the mapped title image.
        let state_flag = unsafe { *(base.wrapping_add(0x712_7450) as *const u8) };
        let step = unsafe { *(base.wrapping_add(0x684_2894) as *const u32) };
        logging::info(format_args!(
            "stage=title_probe name=app_state_change frame={frame} from={} to={state} step={step} done_flag={state_flag}",
            if last == usize::MAX {
                "?".to_string()
            } else {
                last.to_string()
            }
        ));
    }
}

// --- app state machine probes ----------------------------------------------

static STEP_BEGIN_TRAMP: AtomicUsize = AtomicUsize::new(0);
static STEP_BEGIN_COUNT: AtomicU64 = AtomicU64::new(0);

extern "system" fn step_begin_handler(step: usize) -> usize {
    let count = STEP_BEGIN_COUNT.fetch_add(1, Ordering::Relaxed) + 1;
    if count <= 32 || count.is_multiple_of(512) {
        logging::info(format_args!(
            "stage=title_probe name=loading_step_begin count={count} step={step}"
        ));
    }
    call_trampoline(&STEP_BEGIN_TRAMP, step, 0, 0, 0)
}

static STEP_CHECK_TRAMP: AtomicUsize = AtomicUsize::new(0);
static STEP_CHECK_COUNT: AtomicU64 = AtomicU64::new(0);

extern "system" fn step_check_handler() -> usize {
    let count = STEP_CHECK_COUNT.fetch_add(1, Ordering::Relaxed) + 1;
    if count <= 32 || count.is_multiple_of(4096) {
        logging::info(format_args!(
            "stage=title_probe name=loading_step_check count={count}"
        ));
    }
    call_trampoline(&STEP_CHECK_TRAMP, 0, 0, 0, 0)
}

static STEP_DONE_TRAMP: AtomicUsize = AtomicUsize::new(0);
static STEP_DONE_COUNT: AtomicU64 = AtomicU64::new(0);

extern "system" fn step_done_handler() -> usize {
    let count = STEP_DONE_COUNT.fetch_add(1, Ordering::Relaxed) + 1;
    if count <= 32 || count.is_multiple_of(512) {
        logging::info(format_args!(
            "stage=title_probe name=loading_step_done count={count}"
        ));
    }
    call_trampoline(&STEP_DONE_TRAMP, 0, 0, 0, 0)
}

static STEP_WIDGET_TRAMP: AtomicUsize = AtomicUsize::new(0);
static STEP_WIDGET_COUNT: AtomicU64 = AtomicU64::new(0);

extern "system" fn step_widget_handler(step: usize) -> usize {
    let count = STEP_WIDGET_COUNT.fetch_add(1, Ordering::Relaxed) + 1;
    log_every("loading_step_show", count, 32, 512, || {
        format!("step={step}")
    });
    call_trampoline(&STEP_WIDGET_TRAMP, step, 0, 0, 0)
}

/// Installs diagnostic entry probes for build 1.0.2.1 when
/// `ATOLE_TRACE_TITLE=1` (all probes) or `ATOLE_TRACE_TITLE=state` (read-only
/// state polling plus cold entry probes only). Safe to call once before title
/// threads run.
pub fn install(base: usize) {
    let mode = mode();
    let alloc_range_trace = std::env::var_os("ATOLE_TRACE_ALLOC_RANGE")
        .is_some_and(|v| v != "0" && !v.is_empty());
    if (mode == ProbeMode::Off && !alloc_range_trace) || base == 0 {
        return;
    }
    MAIN_BASE.store(base, Ordering::Release);
    if alloc_range_trace {
        let _ = install_detour(
            "alloc_range_window",
            base,
            0x4FD_26E0,
            &[0x41, 0x57, 0x41, 0x56, 0x56, 0x57, 0x55, 0x53],
            alloc_range_handler as *const () as usize,
            &ALLOC_RANGE_TRAMP,
        );
    }
    if mode == ProbeMode::Off {
        return;
    }
    let _ = install_detour(
        "loading_step_check",
        base,
        0x21B_9C80,
        &[0x56, 0x57, 0x53, 0x48, 0x83, 0xEC, 0x40],
        step_check_handler as *const () as usize,
        &STEP_CHECK_TRAMP,
    );
    let _ = install_detour(
        "loading_step_done",
        base,
        0x21B_9CF0,
        &[0x41, 0x56, 0x56, 0x57, 0x53, 0x48, 0x83, 0xEC, 0x48],
        step_done_handler as *const () as usize,
        &STEP_DONE_TRAMP,
    );
    let _ = install_detour(
        "render_phases_create",
        base,
        0x1D8_7EF0,
        &[0x41, 0x57, 0x41, 0x56, 0x56, 0x57],
        phases_create_handler as *const () as usize,
        &PHASES_CREATE_TRAMP,
    );
    let _ = install_detour(
        "ingame_tick",
        base,
        0x81_2620,
        &[0x56, 0x48, 0x83, 0xEC, 0x30],
        ingame_tick_handler as *const () as usize,
        &INGAME_TRAMP,
    );
    if mode != ProbeMode::Full {
        return;
    }
    if install_release_semaphore_probe(base) {
        logging::info(format_args!("stage=title_probe_installed name=release_semaphore_iat"));
    } else {
        logging::warn(format_args!("stage=title_probe_skipped name=release_semaphore_iat"));
    }
    let _ = install_detour(
        "loading_tick",
        base,
        0x220_A0B0,
        &[0x56, 0x48, 0x83, 0xEC, 0x30],
        loading_tick_handler as *const () as usize,
        &TICK_TRAMP,
    );
    let _ = install_detour(
        "load_event",
        base,
        0x220_6150,
        &[0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54],
        load_event_handler as *const () as usize,
        &LOAD_EVENT_TRAMP,
    );
    let _ = install_detour(
        "ui_event",
        base,
        0x220_5FD0,
        &[0x56, 0x57, 0x48, 0x83, 0xEC, 0x38],
        ui_event_handler as *const () as usize,
        &UI_EVENT_TRAMP,
    );
    let _ = install_detour(
        "loading_step_begin",
        base,
        0x21B_9B90,
        &[0x56, 0x48, 0x83, 0xEC, 0x20, 0x89, 0xCE],
        step_begin_handler as *const () as usize,
        &STEP_BEGIN_TRAMP,
    );
    let _ = install_detour(
        "loading_step_show",
        base,
        0x21B_7680,
        &[0x56, 0x57, 0x48, 0x83, 0xEC, 0x28, 0x89, 0xCE],
        step_widget_handler as *const () as usize,
        &STEP_WIDGET_TRAMP,
    );
    let _ = install_detour(
        "phase_invoke",
        base,
        0x43C_3890,
        &[0x8B, 0x51, 0x18, 0x48, 0x8B, 0x41, 0x08],
        phase_invoke_handler as *const () as usize,
        &PHASE_TRAMP,
    );
    let _ = install_detour(
        "video_writeback",
        base,
        0x532_F140,
        &[0x56, 0x57, 0x53, 0x48, 0x83, 0xEC, 0x20],
        video_writeback_handler as *const () as usize,
        &VIDEO_TRAMP,
    );
    let _ = install_detour(
        "span_encode",
        base,
        0x4FF_D920,
        &[0x41, 0x56, 0x56, 0x57, 0x53],
        span_encode_handler as *const () as usize,
        &SPAN_ENCODE_TRAMP,
    );
    let _ = install_detour(
        "pager_alloc_map",
        base,
        0x14_C640,
        &[0x41, 0x56, 0x56, 0x57, 0x53],
        alloc_map_handler as *const () as usize,
        &ALLOC_MAP_TRAMP,
    );
    let _ = install_detour(
        "pager_free_map",
        base,
        0x4F8_ED40,
        &[0x41, 0x57, 0x41, 0x56, 0x41, 0x55],
        free_map_handler as *const () as usize,
        &FREE_MAP_TRAMP,
    );
    let _ = install_detour(
        "pager_init",
        base,
        0x1E6_C110,
        &[0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54],
        pager_init_handler as *const () as usize,
        &PAGER_INIT_TRAMP,
    );
}
