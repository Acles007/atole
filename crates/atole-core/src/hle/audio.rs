//! `AcpHal.dll` audio coprocessor & APU heap HLE module ported from
//! `refs/vodka/crates/larp-hle/src/modules/audio.rs` (v0.9.2, GPL-3.0).
//!
//! Provides:
//! - Host-backed APU heap with 32-bit device addresses and safe notification writes.
//! - `AcpHalAllocateShapeContexts` / `AcpHalReleaseShapeContexts`.
//! - `AcpHalCreate` channel with command/message queue that immediately
//!   acknowledges `REGISTER_MESSAGES`, `UNREGISTER_MESSAGES`, `LOAD_FLOWGRAPH`,
//!   and command completion IDs so audio middleware threads never stall.
//! - Bounded message queue protection against underrun/overflow panics.
//!
//! Host audio output flows through Windows WASAPI COM directly; if the title
//! enables XMA hardware contexts (`ENABLE_XMA`), the call is logged so the
//! minimal XMA decoder can be activated without blocking the caller.
#![allow(non_snake_case)]
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::collections::VecDeque;
use std::ffi::c_void;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::Instant;

use windows_sys::core::HRESULT;
use windows_sys::Win32::Foundation::{E_INVALIDARG, E_OUTOFMEMORY, S_OK};

use super::{HleExport, HleModule};
use crate::logging;
use crate::memory::admit_global_allocation;

const APU_ADDRESS_BASE: u32 = 0x4000_0000;
const APU_MAX_KIND_BYTES: usize = 64 * 1024 * 1024;

/// Command identifiers matching `AcpHal`.
const REGISTER_MESSAGES: u32 = 1;
const UNREGISTER_MESSAGES: u32 = 2;
const ENABLE_XMA: u32 = 5;
const ENABLE_XMAS: u32 = 6;
const DISABLE_XMA: u32 = 7;
const DISABLE_XMAS: u32 = 8;
const ADVANCE_XMA_READ: u32 = 18;
const LOAD_FLOWGRAPH: u32 = 0x20;

/// Message types pushed to the title's message queue.
const MSG_COMMAND_COMPLETED: u32 = 0x01;
const MSG_FLOWGRAPH_COMPLETED: u32 = 0x02;
const MSG_DISCONNECTED: u32 = 0x80;

/// Maximum queued ACP messages if the title reports 0 or an extreme limit.
const DEFAULT_MESSAGE_CAP: usize = 256;
const MAX_MESSAGE_CAP: usize = 4_096;

/// `SHAPE_CONTEXTS` field offsets: count, host ptr, APU addr, size per context.
const SHAPE_CONTEXT_KINDS: [(usize, usize, usize, usize); 6] = [
    (0x00, 0x18, 0x48, 32),  // SRC
    (0x04, 0x20, 0x4c, 160), // EQ/Comp
    (0x08, 0x28, 0x50, 32),  // Filt/Vol
    (0x0c, 0x30, 0x54, 16),  // DMA
    (0x10, 0x38, 0x58, 64),  // XMA
    (0x14, 0x40, 0x5c, 32),  // PCM
];

#[derive(Clone, Copy)]
struct ApuBlock {
    host: usize,
    size: usize,
    apu: u32,
    align: usize,
    from_contexts: bool,
}

struct ApuState {
    heap: Option<(u32, u32)>,
    next_apu: u32,
    blocks: Vec<ApuBlock>,
}

impl ApuState {
    const fn new() -> Self {
        Self {
            heap: None,
            next_apu: APU_ADDRESS_BASE,
            blocks: Vec::new(),
        }
    }

    fn allocate(&mut self, size: usize, align: usize, from_contexts: bool) -> Option<(usize, u32)> {
        let size = size.max(1);
        let layout_align = align.max(64).next_power_of_two();
        let layout = std::alloc::Layout::from_size_align(size, layout_align).ok()?;
        // SAFETY: `layout` has non-zero size and power-of-two alignment.
        let host = unsafe { std::alloc::alloc_zeroed(layout) } as usize;
        if host == 0 {
            return None;
        }
        let apu_align = layout_align.min(0x10000) as u32;
        let apu = (self.next_apu.checked_add(apu_align - 1)?) & !(apu_align - 1);
        let next = apu.checked_add(size as u32)?;
        if next > 0xf000_0000 {
            // SAFETY: `host` came from `alloc_zeroed` with `layout`.
            unsafe { std::alloc::dealloc(host as *mut u8, layout) };
            return None;
        }
        self.next_apu = next;
        self.blocks.push(ApuBlock {
            host,
            size,
            apu,
            align: layout_align,
            from_contexts,
        });
        Some((host, apu))
    }

    fn find_virtual(&self, ptr: usize) -> Option<&ApuBlock> {
        self.blocks
            .iter()
            .find(|b| ptr >= b.host && ptr - b.host < b.size)
    }

    fn find_apu(&self, apu: u32) -> Option<&ApuBlock> {
        self.blocks
            .iter()
            .find(|b| apu >= b.apu && ((apu - b.apu) as usize) < b.size)
    }

    fn write_notification(&self, apu: u32) -> bool {
        let Some(block) = self.find_apu(apu) else {
            return false;
        };
        let off = (apu - block.apu) as usize;
        if !off.is_multiple_of(4) || off + 4 > block.size {
            return false;
        }
        // SAFETY: offset is 4-byte aligned and fully contained in `block`.
        unsafe {
            let slot = (block.host + off) as *const AtomicU32;
            (*slot).store(1, Ordering::Release);
        }
        true
    }

    fn free_host(&mut self, host: usize) {
        if let Some(index) = self.blocks.iter().position(|b| b.host == host) {
            let block = self.blocks.swap_remove(index);
            dealloc_apu_block(&block);
        }
    }

    fn free_contexts(&mut self) -> usize {
        let mut count = 0;
        self.blocks.retain(|b| {
            if b.from_contexts {
                dealloc_apu_block(b);
                count += 1;
                false
            } else {
                true
            }
        });
        count
    }
}

fn dealloc_apu_block(block: &ApuBlock) {
    let layout = std::alloc::Layout::from_size_align(block.size, block.align)
        .expect("ApuBlock layout validated at allocation");
    // SAFETY: `block.host` was allocated with this exact layout.
    unsafe { std::alloc::dealloc(block.host as *mut u8, layout) };
}

fn apu_state() -> MutexGuard<'static, ApuState> {
    static STATE: OnceLock<Mutex<ApuState>> = OnceLock::new();
    STATE
        .get_or_init(|| Mutex::new(ApuState::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct AcpMessage {
    msg_type: u32,
    _pad: u32,
    payload: [u8; 16],
}

const _: () = assert!(size_of::<AcpMessage>() == 24);

struct ChannelState {
    connected: bool,
    mask: u32,
    capacity: usize,
    dropped: u64,
    messages: VecDeque<AcpMessage>,
    since: Instant,
}

impl ChannelState {
    fn new() -> Self {
        Self {
            connected: false,
            mask: 0,
            capacity: DEFAULT_MESSAGE_CAP,
            dropped: 0,
            messages: VecDeque::new(),
            since: Instant::now(),
        }
    }

    fn frame(&self) -> u32 {
        // Console audio frame rate: 1 frame = 5.333 ms (~187.5 Hz, 256 samples @ 48 kHz).
        (self.since.elapsed().as_micros() * 48 / 256_000) as u32
    }

    fn post(&mut self, msg_type: u32, payload: &[u8]) {
        if self.mask != 0 && (self.mask & msg_type) == 0 && msg_type != MSG_DISCONNECTED {
            return;
        }
        if self.messages.len() >= self.capacity {
            self.dropped = self.dropped.saturating_add(1);
            self.messages.pop_front();
        }
        let mut msg = AcpMessage {
            msg_type,
            _pad: 0,
            payload: [0; 16],
        };
        let n = payload.len().min(16);
        msg.payload[..n].copy_from_slice(&payload[..n]);
        self.messages.push_back(msg);
    }
}

#[repr(C)]
struct AcpChannel {
    vtable: *const (),
    refs: AtomicU32,
    state: Mutex<ChannelState>,
}

fn acp_channel(this: *mut c_void) -> Option<&'static AcpChannel> {
    if this.is_null() {
        return None;
    }
    // SAFETY: created by `AcpHalCreate`, alive while refs > 0.
    Some(unsafe { &*(this as *const AcpChannel) })
}

extern "system" fn acp_connect(
    this: *mut c_void,
    command_limit: u32,
    message_limit: u32,
) -> HRESULT {
    if let Some(ch) = acp_channel(this) {
        let mut st = ch.state.lock().unwrap_or_else(|e| e.into_inner());
        st.connected = true;
        st.capacity = if message_limit == 0 {
            DEFAULT_MESSAGE_CAP
        } else {
            (message_limit as usize).clamp(16, MAX_MESSAGE_CAP)
        };
        st.messages.clear();
        logging::info(format_args!(
            "stage=acphal_connect commands={command_limit} messages={} cap={}",
            message_limit, st.capacity
        ));
    }
    S_OK
}

extern "system" fn acp_disconnect(this: *mut c_void) -> HRESULT {
    if let Some(ch) = acp_channel(this) {
        let mut st = ch.state.lock().unwrap_or_else(|e| e.into_inner());
        st.connected = false;
        st.post(MSG_DISCONNECTED, &[]);
        logging::info(format_args!("stage=acphal_disconnect dropped={}", st.dropped));
    }
    S_OK
}

extern "system" fn acp_submit_command(
    this: *mut c_void,
    command: u32,
    command_id: u64,
    _audio_frame: u32,
    data: *const c_void,
    notification: u32,
) -> HRESULT {
    static XMA_SEEN: AtomicU32 = AtomicU32::new(0);
    let read_u32 = |index: usize| -> Option<u32> {
        // SAFETY: command payload starts with u32 fields when non-null.
        (!data.is_null()).then(|| unsafe { data.cast::<u32>().add(index).read_unaligned() })
    };

    if let Some(ch) = acp_channel(this) {
        let mut st = ch.state.lock().unwrap_or_else(|e| e.into_inner());
        match command {
            REGISTER_MESSAGES => {
                st.mask |= read_u32(0).unwrap_or(0);
            }
            UNREGISTER_MESSAGES => {
                st.mask &= !read_u32(0).unwrap_or(0);
            }
            LOAD_FLOWGRAPH => {
                let fg = read_u32(1).unwrap_or(0);
                st.post(MSG_FLOWGRAPH_COMPLETED, &fg.to_le_bytes());
            }
            ENABLE_XMA | ENABLE_XMAS | DISABLE_XMA | DISABLE_XMAS | ADVANCE_XMA_READ
                if XMA_SEEN.fetch_add(1, Ordering::Relaxed) < 8 =>
            {
                logging::warn(format_args!(
                    "stage=acphal_xma_cmd command={command} id={command_id:#x} (xma_decode_not_needed_yet)"
                ));
            }
            _ => {}
        }
        if command_id != 0 {
            let mut done = [0u8; 16];
            done[..4].copy_from_slice(&command.to_le_bytes());
            done[4..12].copy_from_slice(&command_id.to_le_bytes());
            done[12..16].copy_from_slice(&st.frame().to_le_bytes());
            st.post(MSG_COMMAND_COMPLETED, &done);
        }
    }

    if notification != 0 && !apu_state().write_notification(notification) {
        logging::warn(format_args!(
            "stage=acphal_notify_rejected apu={notification:#x}"
        ));
        return E_INVALIDARG;
    }
    S_OK
}

extern "system" fn acp_pop_message(this: *mut c_void, message: *mut c_void) -> u8 {
    let Some(ch) = acp_channel(this) else {
        return 0;
    };
    let mut st = ch.state.lock().unwrap_or_else(|e| e.into_inner());
    let Some(msg) = st.messages.pop_front() else {
        return 0;
    };
    if !message.is_null() {
        // SAFETY: caller provides room for a 24-byte `ACP_MESSAGE`.
        unsafe { message.cast::<AcpMessage>().write_unaligned(msg) };
    }
    1
}

extern "system" fn acp_get_num_messages(this: *mut c_void) -> u32 {
    let Some(ch) = acp_channel(this) else {
        return 0;
    };
    ch.state
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .messages
        .len() as u32
}

extern "system" fn acp_release(this: *mut c_void) -> u32 {
    let Some(ch) = acp_channel(this) else {
        return 0;
    };
    let old = ch.refs.fetch_sub(1, Ordering::AcqRel);
    if old == 0 {
        ch.refs.store(0, Ordering::Release);
        return 0;
    }
    if old == 1 {
        // SAFETY: allocated with `Box::into_raw` in `AcpHalCreate`.
        drop(unsafe { Box::from_raw(this as *mut AcpChannel) });
        0
    } else {
        old - 1
    }
}

extern "system" fn acp_stub_slot(_: *mut c_void) -> HRESULT {
    S_OK
}

#[repr(transparent)]
struct Table<const N: usize>([*const (); N]);
// SAFETY: function pointers only.
unsafe impl<const N: usize> Sync for Table<N> {}

static ACP_VTABLE: Table<8> = Table([
    acp_connect as *const (),
    acp_disconnect as *const (),
    acp_submit_command as *const (),
    acp_pop_message as *const (),
    acp_get_num_messages as *const (),
    acp_release as *const (),
    acp_stub_slot as *const (),
    acp_stub_slot as *const (),
]);

pub extern "system" fn AcpHalCreate(out: *mut *mut c_void) -> HRESULT {
    if out.is_null() {
        return E_INVALIDARG;
    }
    let ch = Box::into_raw(Box::new(AcpChannel {
        vtable: &ACP_VTABLE as *const Table<8> as *const (),
        refs: AtomicU32::new(1),
        state: Mutex::new(ChannelState::new()),
    }));
    // SAFETY: `out` checked non-null.
    unsafe { out.write(ch.cast()) };
    logging::info(format_args!("stage=acphal_create channel=0x{:x}", ch as usize));
    S_OK
}

pub extern "system" fn AcpHalAllocateShapeContexts(contexts: *mut c_void) -> HRESULT {
    if contexts.is_null() {
        return E_INVALIDARG;
    }
    let base = contexts.cast::<u8>();
    let mut counts = [0u32; 6];
    let mut total_bytes = 0usize;
    for (i, &(count_off, _, _, elem_size)) in SHAPE_CONTEXT_KINDS.iter().enumerate() {
        // SAFETY: `contexts` is a caller-provided SHAPE_CONTEXTS struct (0x60 B).
        let count = unsafe { base.add(count_off).cast::<u32>().read_unaligned() };
        let bytes = match (count as usize).checked_mul(elem_size) {
            Some(b) if b <= APU_MAX_KIND_BYTES => b,
            _ => return E_INVALIDARG,
        };
        total_bytes = match total_bytes.checked_add(bytes) {
            Some(t) => t,
            None => return E_INVALIDARG,
        };
        counts[i] = count;
    }
    if total_bytes > 0 && !admit_global_allocation(total_bytes, "AcpHalAllocateShapeContexts") {
        return E_OUTOFMEMORY;
    }
    let mut state = apu_state();
    let mut allocated = Vec::new();
    for (i, &(_, host_off, apu_off, elem_size)) in SHAPE_CONTEXT_KINDS.iter().enumerate() {
        let bytes = (counts[i] as usize) * elem_size;
        if bytes == 0 {
            // SAFETY: within SHAPE_CONTEXTS.
            unsafe {
                base.add(host_off).cast::<usize>().write_unaligned(0);
                base.add(apu_off).cast::<u32>().write_unaligned(0);
            }
            continue;
        }
        let Some((host, apu)) = state.allocate(bytes, 64, true) else {
            for h in allocated {
                state.free_host(h);
            }
            return E_OUTOFMEMORY;
        };
        allocated.push(host);
        // SAFETY: within SHAPE_CONTEXTS.
        unsafe {
            base.add(host_off).cast::<usize>().write_unaligned(host);
            base.add(apu_off).cast::<u32>().write_unaligned(apu);
        }
    }
    logging::info(format_args!(
        "stage=acphal_shape_contexts allocated={} counts={counts:?}",
        allocated.len()
    ));
    S_OK
}

pub extern "system" fn AcpHalReleaseShapeContexts() -> HRESULT {
    let freed = apu_state().free_contexts();
    logging::info(format_args!("stage=acphal_release_shape_contexts freed={freed}"));
    S_OK
}

pub extern "system" fn ApuCreateHeap(cached: u32, non_cached: u32) -> HRESULT {
    apu_state().heap = Some((cached, non_cached));
    logging::info(format_args!(
        "stage=apu_create_heap cached={cached} non_cached={non_cached}"
    ));
    S_OK
}

pub extern "system" fn ApuAlloc(
    out: *mut *mut c_void,
    apu: *mut u32,
    size: u32,
    align: u32,
    _flags: u32,
) -> HRESULT {
    if out.is_null() {
        return E_INVALIDARG;
    }
    let size = size as usize;
    if size > 0 && !admit_global_allocation(size, "ApuAlloc") {
        return E_OUTOFMEMORY;
    }
    let Some((host, addr)) = apu_state().allocate(size, align as usize, false) else {
        return E_OUTOFMEMORY;
    };
    // SAFETY: `out` checked non-null; `apu` checked before write.
    unsafe {
        out.write(host as *mut c_void);
        if !apu.is_null() {
            apu.write(addr);
        }
    }
    S_OK
}

pub extern "system" fn ApuFree(ptr: *mut c_void) {
    if !ptr.is_null() {
        apu_state().free_host(ptr as usize);
    }
}

pub extern "system" fn ApuMapVirtualAddress(ptr: *const c_void) -> u32 {
    if ptr.is_null() {
        return 0;
    }
    let state = apu_state();
    state
        .find_virtual(ptr as usize)
        .map_or(0, |b| b.apu + (ptr as usize - b.host) as u32)
}

pub extern "system" fn ApuMapApuAddress(apu: u32) -> *mut c_void {
    if apu == 0 {
        return std::ptr::null_mut();
    }
    let state = apu_state();
    state
        .find_apu(apu)
        .map_or(std::ptr::null_mut(), |b| (b.host + (apu - b.apu) as usize) as *mut c_void)
}

pub extern "system" fn ApuIsVirtualAddressValid(ptr: *const c_void, align: u32) -> bool {
    if ptr.is_null() {
        return false;
    }
    let addr = ptr as usize;
    if align > 1 && !(addr as u64).is_multiple_of(u64::from(align)) {
        return false;
    }
    apu_state().find_virtual(addr).is_some()
}

macro_rules! export {
    ($f:ident) => {
        HleExport {
            name: stringify!($f),
            address: $f as *const () as usize,
        }
    };
}

pub(crate) fn module() -> HleModule {
    HleModule {
        name: "audio",
        dlls: &["acphal.dll"],
        exports: vec![
            export!(AcpHalAllocateShapeContexts),
            export!(AcpHalReleaseShapeContexts),
            export!(AcpHalCreate),
            export!(ApuAlloc),
            export!(ApuCreateHeap),
            export!(ApuFree),
            export!(ApuIsVirtualAddressValid),
            export!(ApuMapApuAddress),
            export!(ApuMapVirtualAddress),
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apu_heap_alloc_map_notify_and_free() {
        let mut host: *mut c_void = std::ptr::null_mut();
        let mut apu: u32 = 0;
        assert_eq!(ApuAlloc(&mut host, &mut apu, 256, 64, 0), S_OK);
        assert!(!host.is_null());
        assert_ne!(apu, 0);
        assert_eq!(ApuMapVirtualAddress(host), apu);
        assert_eq!(ApuMapApuAddress(apu), host);
        assert!(ApuIsVirtualAddressValid(host, 64));

        assert!(apu_state().write_notification(apu));
        // SAFETY: `host` points to 256 zeroed bytes we own until `ApuFree`.
        let val = unsafe { (host as *const AtomicU32).as_ref().unwrap().load(Ordering::Acquire) };
        assert_eq!(val, 1);
        ApuFree(host);
        assert_eq!(ApuMapApuAddress(apu), std::ptr::null_mut());
    }

    #[test]
    fn acp_channel_acks_commands_and_bounds_queue() {
        let mut ch: *mut c_void = std::ptr::null_mut();
        assert_eq!(AcpHalCreate(&mut ch), S_OK);
        assert_eq!(acp_connect(ch, 64, 16), S_OK);
        let mask: u32 = MSG_COMMAND_COMPLETED | MSG_FLOWGRAPH_COMPLETED;
        assert_eq!(
            acp_submit_command(ch, REGISTER_MESSAGES, 0, 0, (&raw const mask).cast(), 0),
            S_OK
        );
        let fg_data: [u32; 2] = [0, 0x42];
        assert_eq!(
            acp_submit_command(ch, LOAD_FLOWGRAPH, 7, 0, fg_data.as_ptr().cast(), 0),
            S_OK
        );
        assert_eq!(acp_get_num_messages(ch), 2);
        let mut msg = AcpMessage::default();
        assert_eq!(acp_pop_message(ch, (&raw mut msg).cast()), 1);
        assert_eq!(msg.msg_type, MSG_FLOWGRAPH_COMPLETED);
        assert_eq!(u32::from_le_bytes(msg.payload[..4].try_into().unwrap()), 0x42);
        assert_eq!(acp_pop_message(ch, (&raw mut msg).cast()), 1);
        assert_eq!(msg.msg_type, MSG_COMMAND_COMPLETED);
        assert_eq!(acp_get_num_messages(ch), 0);

        for i in 1..=30u64 {
            let _ = acp_submit_command(ch, 99, i, 0, std::ptr::null(), 0);
        }
        assert_eq!(acp_get_num_messages(ch), 16);
        assert_eq!(acp_release(ch), 0);
    }
}
