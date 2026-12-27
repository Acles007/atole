//! The console's audio decoder (`xapu.dll`): Opus packets in, float PCM out.
//!
//! Ported and adapted from VODKA v0.9.2
//! (`refs/vodka/crates/larp-hle/src/modules/apu.rs`, GPL-3.0-or-later).
//! A title connects once for one kind of processing, gets a block of memory
//! for its packets and output, and then queues per-stream commands
//! (activate, process, reset, deactivate) and dequeues one result per
//! command. Workers decode streams in parallel, but results are dequeued in
//! submission order.
//!
//! Unlike VODKA, only the pure-Rust `opus-pure` decoder is supported; its
//! optional `libopus` path and switch are intentionally omitted.
#![allow(non_snake_case)]
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::alloc::Layout;
use std::cell::{RefCell, UnsafeCell};
use std::collections::VecDeque;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use opus_pure::OpusDecoder;
use windows_sys::core::HRESULT;
use windows_sys::Win32::Foundation::{CloseHandle, E_INVALIDARG, HANDLE, S_OK};
use windows_sys::Win32::System::Threading::{CreateEventW, SetEvent};

use super::{HleExport, HleModule};
use crate::logging;

const E_FAIL: HRESULT = 0x8000_4005_u32 as i32;
const E_NOTIMPL: HRESULT = 0x8000_4001_u32 as i32;
const E_OUTOFMEMORY: HRESULT = 0x8007_000E_u32 as i32;
const QUEUE_FULL: HRESULT = 0x8AC8_1000_u32 as i32;
/// No result yet, which titles poll for.
pub(crate) const PENDING_RESULTS: HRESULT = 0x8AC8_1001_u32 as i32;
const INVALID_COMMAND: HRESULT = 0x8AC8_1002_u32 as i32;
const INVALID_STREAM: HRESULT = 0x8AC8_1003_u32 as i32;
const ALREADY_ACTIVE: HRESULT = 0x8AC8_1005_u32 as i32;
const BAD_PACKET: HRESULT = 0x8AC8_1008_u32 as i32;

/// Processing kinds; only plain decoding is implemented.
const DECODE_OPUS: u32 = 1;

const ACTIVATE: u32 = 1;
const DEACTIVATE: u32 = 2;
const PROCESS: u32 = 3;
const NOTIFY: u32 = 4;
const RESET: u32 = 5;

/// Command option: signal the connection's event when the result is ready.
const SIGNAL: u32 = 1;
/// Connect options.
const DEINTERLEAVED_OUTPUT: u32 = 4;
const RESULT_EVENT: u32 = 8;

/// The longest Opus packet duration at 48 kHz (120 ms).
const MAX_FRAMES: usize = 5760;

#[repr(C)]
pub struct ConnectInput {
    process: u32,
    streams: u32,
    commands_per_stream: u32,
    memory: u32,
    frames_per_output: u32,
    options: u32,
}

#[repr(C)]
pub struct ConnectOutput {
    memory: *mut c_void,
    result_event: HANDLE,
}

/// What every command starts with, and what its result echoes.
#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct CommandId {
    kind: u32,
    stream: u32,
    sequence: u32,
    options: u32,
    context: u64,
}

#[repr(C, packed)]
struct Activate {
    id: CommandId,
    channels: u32,
    init_length: u32,
    init: *const c_void,
    start_pitch: f32,
    processing_length: u32,
    processing: *mut c_void,
}

#[repr(C, packed)]
#[derive(Clone, Copy)]
struct Process {
    id: CommandId,
    pitch_ramp: f32,
    target_pitch: f32,
    first_frame: u32,
    frame_count: u32,
    input_length: u32,
    input: *const u8,
    output_length: u32,
    output: *mut u8,
}

#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct ApuResult {
    id: CommandId,
    state: u32,
    state_data: u64,
    usec: u64,
    error: HRESULT,
    frames: u32,
    output_length: u32,
    output: *mut u8,
    pitch: f32,
    input_length: u32,
    input: *const u8,
}

// SAFETY: the raw pointers are title addresses carried through, never
// dereferenced after the result is made.
unsafe impl Send for ApuResult {}

pub struct Connection {
    memory: *mut u8,
    layout: Layout,
    per_stream: u32,
    asynchronous: bool,
    shared: Arc<Shared>,
    state: Mutex<State>,
}

/// Pure-Rust Opus decoder wrapper (VODKA's `libopus` variant is not ported).
struct Decoder(OpusDecoder);

impl Decoder {
    fn new(rate: u32, channels: usize) -> Result<Self, String> {
        OpusDecoder::new(rate as i32, channels)
            .map(Self)
            .map_err(|e| format!("{e:?}"))
    }

    fn channels(&self) -> usize {
        self.0.channels()
    }

    fn reset_state(&mut self) {
        let _ = self.0.reset_state();
    }

    fn decode(&mut self, packet: &[u8], max_frames: usize, pcm: &mut [f32]) -> Result<usize, String> {
        self.0
            .decode(packet, max_frames, pcm)
            .map_err(|e| format!("{e:?}"))
    }
}

struct Shared {
    event: usize,
    options: u32,
    streams: Vec<Mutex<Option<Decoder>>>,
    spare: Mutex<Vec<Decoder>>,
    /// Commands queued and not yet run: disconnecting waits for them.
    in_flight: AtomicU32,
    /// Signalled results done and not yet dequeued.
    owed: AtomicU32,
}

struct State {
    /// Results not yet dequeued, per stream.
    queued: Vec<u32>,
    results: VecDeque<Arc<Slot>>,
    commands: u32,
    dequeued: u32,
}

struct Slot {
    signal: bool,
    done: AtomicBool,
    result: UnsafeCell<ApuResult>,
}

// SAFETY: enqueue initializes a fresh slot and gives exactly one non-Clone
// Job to run (inline fallback only receives an unsent job). Only that job
// accesses result until it publishes done with Release, including on decode
// failure or caught panic. The queue reads only after an Acquire of true and
// pops once under the state lock. Slots are never reset. Counting, dropping
// a job and disconnecting never read the cell; each owner keeps an Arc alive.
unsafe impl Sync for Slot {}

impl Slot {
    fn is_done(&self) -> bool {
        self.done.load(Ordering::Acquire)
    }
}

enum Command {
    Activate { channels: u32 },
    Deactivate,
    Reset,
    Notify,
    Process(Process),
}

struct Job {
    shared: Arc<Shared>,
    stream: usize,
    signal: bool,
    wake_owed: bool,
    command: Command,
    slot: Arc<Slot>,
}

// SAFETY: `Process` carries title buffer addresses in connection memory, which
// lives until disconnect drains `shared.in_flight` to zero.
unsafe impl Send for Job {}

/// Fixed per-stream FIFO worker pool: a stream always maps to one worker, so
/// all jobs of the same stream run in submission order.
struct Workers<J> {
    queues: Vec<Sender<J>>,
}

impl<J: Send + 'static> Workers<J> {
    fn new(name: &'static str, count: usize, run: impl Fn(J) + Copy + Send + 'static) -> Self {
        let count = count.max(1);
        let queues = (0..count)
            .map(|index| {
                let (tx, rx) = channel();
                std::thread::Builder::new()
                    .name(format!("atole-{name}-{index}"))
                    .spawn(move || {
                        while let Ok(job) = rx.recv() {
                            run(job);
                        }
                    })
                    .expect("audio worker thread");
                tx
            })
            .collect();
        Self { queues }
    }

    /// Returns the unsent job when the worker queue has been closed so the
    /// caller can run it inline.
    fn send(&self, stream: usize, job: J) -> Result<(), J> {
        self.queues[stream % self.queues.len()]
            .send(job)
            .map_err(|e| e.0)
    }
}

/// `ATOLE_AUDIO_ASYNC` (legacy `LARP_AUDIO_ASYNC`, default on): run Opus
/// decode on dedicated threads off the title's audio thread.
fn asynchronous() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = !cfg!(test)
            && logging::env_value("ATOLE_AUDIO_ASYNC", "LARP_AUDIO_ASYNC")
                .is_none_or(|v| v.to_string_lossy().trim() != "0");
        logging::info(format_args!("stage=apu_async on={on}"));
        on
    })
}

fn worker_count() -> usize {
    std::thread::available_parallelism().map_or(1, |n| (n.get() / 4).clamp(1, 4))
}

fn workers() -> &'static Workers<Job> {
    static WORKERS: OnceLock<Workers<Job>> = OnceLock::new();
    WORKERS.get_or_init(|| {
        let count = worker_count();
        logging::info(format_args!("stage=apu_workers count={count}"));
        Workers::new("apu", count, run)
    })
}

thread_local! {
    static PCM: RefCell<Vec<f32>> = const { RefCell::new(Vec::new()) };
}

fn run(job: Job) {
    let Job {
        shared,
        stream,
        signal,
        wake_owed,
        command,
        slot,
    } = job;
    // SAFETY: this job owns the unpublished result (see Slot).
    let before = unsafe { slot.result.get().read() };
    let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        execute(&shared, stream, command, before)
    }));
    let result = ran.unwrap_or_else(|_| {
        logging::warn(format_args!(
            "stage=apu_command_panic stream={stream} action=deactivated"
        ));
        *shared.streams[stream].lock().unwrap_or_else(|e| e.into_inner()) = None;
        ApuResult {
            error: E_FAIL,
            ..before
        }
    });
    // SAFETY: final access by the sole producer, before publishing done.
    unsafe { slot.result.get().write(result) };
    if signal {
        shared.owed.fetch_add(1, Ordering::AcqRel);
    }
    slot.done.store(true, Ordering::Release);
    if shared.event != 0 && (signal || (wake_owed && shared.owed.load(Ordering::Acquire) != 0)) {
        // SAFETY: our event, closed only once `in_flight` reaches zero.
        unsafe { SetEvent(shared.event as HANDLE) };
    }
    shared.in_flight.fetch_sub(1, Ordering::AcqRel);
}

fn execute(shared: &Shared, stream: usize, command: Command, before: ApuResult) -> ApuResult {
    let mut result = before;
    let mut decoder = shared.streams[stream].lock().unwrap_or_else(|e| e.into_inner());
    match command {
        Command::Activate { channels } => {
            odd(
                "Opus stream: activating",
                stream,
                format_args!("channels={channels}"),
            );
            result.error = if decoder.is_some() {
                ALREADY_ACTIVE
            } else {
                let reused = {
                    let mut spare = shared.spare.lock().unwrap_or_else(|e| e.into_inner());
                    spare
                        .iter()
                        .rposition(|d| d.channels() == channels as usize)
                        .map(|at| spare.swap_remove(at))
                };
                if let Some(mut d) = reused {
                    d.reset_state();
                    *decoder = Some(d);
                    S_OK
                } else {
                    match Decoder::new(48_000, channels as usize) {
                        Ok(d) if (1..=2).contains(&channels) => {
                            *decoder = Some(d);
                            S_OK
                        }
                        _ => {
                            odd(
                                "Opus stream: activation refused",
                                stream,
                                format_args!("channels={channels}"),
                            );
                            E_INVALIDARG
                        }
                    }
                }
            };
        }
        Command::Deactivate => {
            if let Some(d) = decoder.take() {
                shared
                    .spare
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(d);
            }
        }
        Command::Reset => {
            if let Some(d) = decoder.as_mut() {
                d.reset_state();
            }
        }
        Command::Notify => {}
        Command::Process(command) => {
            PCM.with_borrow_mut(|pcm| match decoder.as_mut() {
                Some(d) => process(d, shared.options, &command, pcm, &mut result),
                None => {
                    odd(
                        "Opus stream: packet for a stream not active",
                        stream,
                        format_args!(""),
                    );
                    result.error = INVALID_STREAM;
                }
            });
        }
    }
    result
}

fn lock(c: &Connection) -> std::sync::MutexGuard<'_, State> {
    c.state.lock().unwrap_or_else(|e| e.into_inner())
}

pub extern "system" fn XApuConnect(
    input: *const ConnectInput,
    output: *mut ConnectOutput,
    handle: *mut *mut Connection,
) -> HRESULT {
    if input.is_null() || output.is_null() || handle.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: checked non-null.
    let input = unsafe { &*input };
    if !(1..=500).contains(&input.streams)
        || !(1..=16).contains(&input.commands_per_stream)
        || input.memory == 0
    {
        return E_INVALIDARG;
    }
    if input.process != DECODE_OPUS {
        // Shortcut: rate conversion (decode-convert, PCM convert) is not
        // implemented; add a resampler if a title connects for it.
        logging::warn(format_args!(
            "stage=apu_connect_unsupported process={} action=not_implemented",
            input.process
        ));
        return E_NOTIMPL;
    }
    if input.frames_per_output != 0 {
        return E_INVALIDARG;
    }
    let Ok(layout) = Layout::from_size_align(input.memory as usize, 16) else {
        return E_INVALIDARG;
    };
    // SAFETY: non-zero size.
    let memory = unsafe { std::alloc::alloc_zeroed(layout) };
    if memory.is_null() {
        return E_OUTOFMEMORY;
    }
    let event = if input.options & RESULT_EVENT != 0 {
        // SAFETY: plain auto-reset event, no name.
        unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) }
    } else {
        std::ptr::null_mut()
    };
    let streams = input.streams as usize;
    logging::info(format_args!(
        "stage=apu_connect process={} streams={} commands_per_stream={} memory={} frames_per_output={} options={:#x} event={:#x}",
        input.process,
        input.streams,
        input.commands_per_stream,
        input.memory,
        input.frames_per_output,
        input.options,
        event as usize
    ));
    let connection = Box::new(Connection {
        memory,
        layout,
        per_stream: input.commands_per_stream,
        asynchronous: asynchronous(),
        shared: Arc::new(Shared {
            event: event as usize,
            options: input.options,
            streams: (0..streams).map(|_| Mutex::new(None)).collect(),
            spare: Mutex::new(Vec::with_capacity(streams * 2)),
            in_flight: AtomicU32::new(0),
            owed: AtomicU32::new(0),
        }),
        state: Mutex::new(State {
            queued: vec![0; streams],
            results: VecDeque::with_capacity(streams * input.commands_per_stream as usize),
            commands: 0,
            dequeued: 0,
        }),
    });
    // SAFETY: checked non-null.
    unsafe {
        output.write(ConnectOutput {
            memory: memory.cast(),
            result_event: event,
        });
        handle.write(Box::into_raw(connection));
    }
    S_OK
}

/// Waits until all queued decoder jobs have finished (ported from VODKA's
/// `dsp::wait_until_none`).
fn wait_until_none(count: &AtomicU32, what: &str) {
    let since = Instant::now();
    let mut said = false;
    while count.load(Ordering::Acquire) != 0 {
        if !said && since.elapsed() > Duration::from_secs(5) {
            said = true;
            logging::warn(format_args!(
                "stage=apu_wait_slow what=\"{what}\" left={} after_s=5",
                count.load(Ordering::Relaxed)
            ));
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

pub extern "system" fn XApuDisconnect(handle: *mut Connection) -> HRESULT {
    if handle.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: made by `XApuConnect`; disconnected once.
    let connection = unsafe { Box::from_raw(handle) };
    wait_until_none(&connection.shared.in_flight, "audio decoder: disconnect");
    if connection.shared.event != 0 {
        // SAFETY: our event.
        unsafe { CloseHandle(connection.shared.event as HANDLE) };
    }
    // SAFETY: allocated in `XApuConnect` with this layout.
    unsafe { std::alloc::dealloc(connection.memory, connection.layout) };
    logging::info(format_args!("stage=apu_disconnect"));
    S_OK
}

pub extern "system" fn XApuEnqueueCommand(
    handle: *mut Connection,
    command: *const CommandId,
    total: *mut u32,
) -> HRESULT {
    if handle.is_null() || command.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: a connection from `XApuConnect`; every command starts with an id.
    let (connection, id) = unsafe { (&*handle, command.read_unaligned()) };
    let stream = id.stream as usize;
    if stream >= connection.shared.streams.len() {
        return INVALID_STREAM;
    }
    let parsed = match id.kind {
        ACTIVATE => {
            // SAFETY: an activate command is this struct.
            let channels = unsafe { command.cast::<Activate>().read_unaligned() }.channels;
            Command::Activate { channels }
        }
        DEACTIVATE => Command::Deactivate,
        RESET => Command::Reset,
        NOTIFY => Command::Notify,
        PROCESS => {
            // SAFETY: a process command is this struct.
            let cmd = unsafe { command.cast::<Process>().read_unaligned() };
            Command::Process(cmd)
        }
        _ => return INVALID_COMMAND,
    };
    {
        static ENQUEUED: AtomicU64 = AtomicU64::new(0);
        let count = ENQUEUED.fetch_add(1, Ordering::Relaxed) + 1;
        if count <= 12 || count.is_multiple_of(512) {
            logging::info(format_args!(
                "stage=apu_enqueue count={count} kind={} stream={} sequence={} options={}",
                { id.kind },
                { id.stream },
                { id.sequence },
                { id.options }
            ));
        }
    }
    enqueue(connection, id, parsed, |commands, job| {
        if !total.is_null() {
            // SAFETY: optional out parameter.
            unsafe { total.write(commands) };
        }
        if connection.asynchronous {
            if let Err(job) = workers().send(stream, job) {
                run(job);
            }
        } else {
            run(job);
        }
    })
}

fn enqueue(
    connection: &Connection,
    id: CommandId,
    command: Command,
    dispatch: impl FnOnce(u32, Job),
) -> HRESULT {
    let stream = id.stream as usize;
    let signal = id.options & SIGNAL != 0;
    let slot = Arc::new(Slot {
        signal,
        done: AtomicBool::new(false),
        result: UnsafeCell::new(ApuResult {
            id,
            state: 0,
            state_data: 0,
            usec: 0,
            error: S_OK,
            frames: 0,
            output_length: 0,
            output: std::ptr::null_mut(),
            pitch: 1.0,
            input_length: 0,
            input: std::ptr::null(),
        }),
    });
    let mut state = lock(connection);
    if state.queued[stream] >= connection.per_stream {
        return QUEUE_FULL;
    }
    state.queued[stream] += 1;
    state.commands = state.commands.wrapping_add(1);
    state.results.push_back(Arc::clone(&slot));
    connection.shared.in_flight.fetch_add(1, Ordering::AcqRel);
    let job = Job {
        shared: Arc::clone(&connection.shared),
        stream,
        signal,
        wake_owed: connection.asynchronous,
        command,
        slot,
    };
    // Keep result reservation and dispatch in the same critical section.
    // Otherwise another producer can send a packet before its stream's
    // activation. The FIFO is unbounded and run never locks state.
    dispatch(state.commands, job);
    drop(state);
    S_OK
}

/// Decodes one packet into the command's output buffer, keeping the frames
/// from `first_frame` on, at most `frame_count` of them.
fn process(
    decoder: &mut Decoder,
    options: u32,
    command: &Process,
    pcm: &mut Vec<f32>,
    result: &mut ApuResult,
) {
    let channels = decoder.channels();
    let (input, input_length) = (command.input, command.input_length);
    let (output, output_length) = (command.output, command.output_length);
    result.input = input;
    result.input_length = input_length;
    result.output = output;
    if input.is_null() || output.is_null() || input_length == 0 {
        result.error = E_INVALIDARG;
        return;
    }
    // SAFETY: the title's packet in its connection memory.
    let packet = unsafe { std::slice::from_raw_parts(input, input_length as usize) };
    let needed = MAX_FRAMES * channels;
    if pcm.len() < needed {
        pcm.resize(needed, 0.0);
    }
    let decoded = match decoder.decode(packet, MAX_FRAMES, &mut pcm[..needed]) {
        Ok(n) => n,
        Err(e) => {
            odd(
                "Opus stream: packet did not decode",
                command.id.stream as usize,
                format_args!("bytes={input_length} {e}"),
            );
            result.error = BAD_PACKET;
            return;
        }
    };
    let first = (command.first_frame as usize).min(decoded);
    let frames = (decoded - first)
        .min(command.frame_count as usize)
        .min(output_length as usize / (4 * channels));
    let kept = &pcm[first * channels..(first + frames) * channels];
    // SAFETY: `frames` is capped by the output byte length, and the guest
    // buffer can be unaligned.
    let write = |at: usize, value: f32| unsafe {
        output
            .add(at * 4)
            .cast::<[u8; 4]>()
            .write_unaligned(value.to_le_bytes());
    };
    if options & DEINTERLEAVED_OUTPUT != 0 && channels == 2 {
        for (i, frame) in kept.as_chunks::<2>().0.iter().enumerate() {
            write(i, frame[0]);
            write(frames + i, frame[1]);
        }
    } else {
        // SAFETY: PCM and guest output are disjoint, with room for the kept samples.
        unsafe {
            std::ptr::copy_nonoverlapping(kept.as_ptr().cast::<u8>(), output, kept.len() * 4)
        };
    }
    result.frames = frames as u32;
    result.output_length = (frames * channels * 4) as u32;
    if frames == 0 {
        odd(
            "Opus stream: packet gave no frames",
            command.id.stream as usize,
            format_args!(
                "decoded={decoded} first_frame={} frame_count={} output_bytes={output_length}",
                { command.first_frame },
                { command.frame_count }
            ),
        );
    }
}

/// Bounded debug telemetry for audio decoder conditions that would otherwise
/// only be visible through a result's error or length.
fn odd(what: &'static str, stream: usize, detail: std::fmt::Arguments<'_>) {
    static SAID: Mutex<Vec<(&'static str, u32)>> = Mutex::new(Vec::new());
    let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
    let count = match said.iter_mut().find(|(w, _)| *w == what) {
        Some((_, n)) => n,
        None => {
            said.push((what, 0));
            &mut said.last_mut().expect("pushed").1
        }
    };
    *count += 1;
    if *count <= 20 || count.is_power_of_two() {
        logging::debug(format_args!(
            "stage=apu_odd stream={stream} count={} what=\"{what}\" {detail}",
            *count
        ));
    }
}

pub extern "system" fn XApuDequeueResult(handle: *mut Connection, out: *mut ApuResult) -> HRESULT {
    if handle.is_null() || out.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: a connection from `XApuConnect`.
    let connection = unsafe { &*handle };
    let mut state = lock(connection);
    if !state.results.front().is_some_and(|s| s.is_done()) {
        return PENDING_RESULTS;
    }
    let slot = state.results.pop_front().expect("checked front");
    if slot.signal {
        connection.shared.owed.fetch_sub(1, Ordering::AcqRel);
    }
    // SAFETY: is_done acquired this slot's publication under the queue lock.
    let result = unsafe { slot.result.get().read() };
    {
        static DEQUEUED: AtomicU64 = AtomicU64::new(0);
        let count = DEQUEUED.fetch_add(1, Ordering::Relaxed) + 1;
        if count <= 12 || count.is_multiple_of(256) {
            logging::info(format_args!(
                "stage=apu_dequeue count={count} kind={} stream={} sequence={} error=0x{:08x} frames={} output_length={}",
                { result.id.kind },
                { result.id.stream },
                { result.id.sequence },
                result.error as u32,
                { result.frames },
                { result.output_length }
            ));
        }
    }
    let stream = result.id.stream as usize;
    state.queued[stream] -= 1;
    state.dequeued = state.dequeued.wrapping_add(1);
    // SAFETY: the title passes room for one result.
    unsafe { out.write_unaligned(result) };
    S_OK
}

pub extern "system" fn XApuGetResultCount(handle: *mut Connection, total: *mut u32) -> u32 {
    if handle.is_null() {
        return 0;
    }
    static CALLS: AtomicU64 = AtomicU64::new(0);
    let call = CALLS.fetch_add(1, Ordering::Relaxed) + 1;
    // SAFETY: a connection from `XApuConnect`.
    let state = lock(unsafe { &*handle });
    if !total.is_null() {
        // SAFETY: optional out parameter.
        unsafe { total.write(state.dequeued) };
    }
    let ready = state.results.iter().take_while(|s| s.is_done()).count() as u32;
    if call <= 4 || call.is_multiple_of(4096) {
        logging::info(format_args!(
            "stage=apu_result_count calls={call} ready={ready} dequeued={} in_flight_results={}",
            state.dequeued,
            state.results.len()
        ));
    }
    ready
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
        name: "apu",
        dlls: &["xapu.dll"],
        exports: vec![
            export!(XApuConnect),
            export!(XApuDisconnect),
            export!(XApuEnqueueCommand),
            export!(XApuDequeueResult),
            export!(XApuGetResultCount),
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn connect_input(
        process: u32,
        streams: u32,
        commands_per_stream: u32,
        memory: u32,
        frames_per_output: u32,
        options: u32,
    ) -> ConnectInput {
        ConnectInput {
            process,
            streams,
            commands_per_stream,
            memory,
            frames_per_output,
            options,
        }
    }

    fn connect(input: &ConnectInput) -> (*mut Connection, ConnectOutput) {
        let mut output = std::mem::MaybeUninit::<ConnectOutput>::uninit();
        let mut handle = std::ptr::null_mut();
        assert_eq!(XApuConnect(input, output.as_mut_ptr(), &mut handle), S_OK);
        assert!(!handle.is_null());
        // SAFETY: XApuConnect initialized the output on S_OK.
        (handle, unsafe { output.assume_init() })
    }

    fn dequeue(handle: *mut Connection) -> ApuResult {
        let mut out = std::mem::MaybeUninit::<ApuResult>::uninit();
        assert_eq!(XApuDequeueResult(handle, out.as_mut_ptr()), S_OK);
        // SAFETY: a successful dequeue initialized the result.
        unsafe { out.assume_init() }
    }

    #[test]
    fn out_of_order_worker_completion_only_publishes_the_ready_prefix() {
        let input = connect_input(DECODE_OPUS, 2, 1, 16, 0, 0);
        let (handle, _output) = connect(&input);
        // SAFETY: the connection stays live until both workers finish.
        let connection = unsafe { &*handle };
        let mut jobs = Vec::new();
        for stream in 0..2 {
            let id = CommandId {
                kind: NOTIFY,
                stream,
                sequence: 1,
                options: SIGNAL,
                context: 0,
            };
            assert_eq!(
                enqueue(connection, id, Command::Notify, |_, job| jobs.push(job)),
                S_OK
            );
        }
        let second = jobs.pop().unwrap();
        std::thread::spawn(move || run(second)).join().unwrap();
        let mut out = std::mem::MaybeUninit::uninit();
        assert_eq!(XApuGetResultCount(handle, std::ptr::null_mut()), 0);
        assert_eq!(
            XApuDequeueResult(handle, out.as_mut_ptr()),
            PENDING_RESULTS
        );
        let first = jobs.pop().unwrap();
        let worker = std::thread::spawn(move || run(first));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while XApuGetResultCount(handle, std::ptr::null_mut()) != 2 {
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        }
        for expected in 0..2 {
            let result = dequeue(handle);
            let stream = result.id.stream;
            assert_eq!(stream, expected);
        }
        assert_eq!(connection.shared.owed.load(Ordering::Acquire), 0);
        assert_eq!(XApuDisconnect(handle), S_OK);
        worker.join().unwrap();
    }

    #[test]
    fn worker_pool_routes_by_stream_and_returns_unsent_job() {
        let (first_tx, first_rx) = std::sync::mpsc::channel();
        let (second_tx, second_rx) = std::sync::mpsc::channel();
        let workers = Workers {
            queues: vec![first_tx, second_tx],
        };
        workers.send(3, 1).unwrap();
        workers.send(2, 2).unwrap();
        workers.send(3, 3).unwrap();
        assert_eq!(first_rx.try_recv().unwrap(), 2);
        assert_eq!(second_rx.try_recv().unwrap(), 1);
        assert_eq!(second_rx.try_recv().unwrap(), 3);
        drop(first_rx);
        assert_eq!(workers.send(2, 4), Err(4));
        drop(second_rx);
    }

    #[test]
    fn result_reservation_stays_exclusive_through_dispatch() {
        let input = connect_input(DECODE_OPUS, 1, 2, 16, 0, 0);
        let (handle, _output) = connect(&input);
        // SAFETY: the connection stays live through the last dequeue.
        let connection = unsafe { &*handle };
        let mut jobs = VecDeque::new();
        for sequence in 1..=3 {
            let id = CommandId {
                kind: NOTIFY,
                stream: 0,
                sequence,
                options: 0,
                context: 0,
            };
            let status = enqueue(connection, id, Command::Notify, |total, job| {
                // A second submitter cannot reserve its slot and overtake us,
                // even if we are descheduled immediately before the FIFO send.
                assert!(matches!(
                    connection.state.try_lock(),
                    Err(std::sync::TryLockError::WouldBlock)
                ));
                assert_eq!(total, sequence);
                jobs.push_back(job);
            });
            assert_eq!(status, if sequence <= 2 { S_OK } else { QUEUE_FULL });
        }
        assert_eq!(jobs.len(), 2);
        assert_eq!(XApuGetResultCount(handle, std::ptr::null_mut()), 0);
        for (index, job) in jobs.into_iter().enumerate() {
            run(job);
            let result = dequeue(handle);
            let sequence = result.id.sequence;
            assert_eq!(sequence, index as u32 + 1);
        }
        assert_eq!(connection.shared.in_flight.load(Ordering::Acquire), 0);
        assert_eq!(XApuDisconnect(handle), S_OK);
    }

    #[test]
    fn connect_validates_inputs_and_rejects_unsupported_kinds() {
        let mut handle = std::ptr::null_mut();
        let mut output = std::mem::MaybeUninit::<ConnectOutput>::uninit();
        assert_eq!(
            XApuConnect(std::ptr::null(), output.as_mut_ptr(), &mut handle),
            E_INVALIDARG
        );
        let input = connect_input(DECODE_OPUS, 1, 1, 16, 0, 0);
        assert_eq!(
            XApuConnect(&input, std::ptr::null_mut(), &mut handle),
            E_INVALIDARG
        );
        assert_eq!(
            XApuConnect(&input, output.as_mut_ptr(), std::ptr::null_mut()),
            E_INVALIDARG
        );
        for (streams, commands, memory, process, frames, expected) in [
            (0, 1, 16, DECODE_OPUS, 0, E_INVALIDARG),
            (501, 1, 16, DECODE_OPUS, 0, E_INVALIDARG),
            (1, 0, 16, DECODE_OPUS, 0, E_INVALIDARG),
            (1, 17, 16, DECODE_OPUS, 0, E_INVALIDARG),
            (1, 1, 0, DECODE_OPUS, 0, E_INVALIDARG),
            (1, 1, 16, 2, 0, E_NOTIMPL),
            (1, 1, 16, DECODE_OPUS, 1, E_INVALIDARG),
        ] {
            let input = connect_input(process, streams, commands, memory, frames, 0);
            assert_eq!(
                XApuConnect(&input, output.as_mut_ptr(), &mut handle),
                expected,
                "streams={streams} commands={commands} memory={memory} process={process} frames={frames}"
            );
            assert!(handle.is_null());
        }
    }

    #[test]
    fn command_validation_reports_protocol_errors() {
        let input = connect_input(DECODE_OPUS, 2, 1, 64, 0, 0);
        let (handle, _output) = connect(&input);
        let mut result = std::mem::MaybeUninit::<ApuResult>::uninit();
        let notify = |stream, kind, options| CommandId {
            kind,
            stream,
            sequence: 0,
            options,
            context: 0,
        };
        assert_eq!(
            XApuEnqueueCommand(handle, std::ptr::null(), std::ptr::null_mut()),
            E_INVALIDARG
        );
        let bad_stream = notify(2, NOTIFY, 0);
        assert_eq!(
            XApuEnqueueCommand(handle, &raw const bad_stream, std::ptr::null_mut()),
            INVALID_STREAM
        );
        let bad_kind = notify(0, 99, 0);
        assert_eq!(
            XApuEnqueueCommand(handle, &raw const bad_kind, std::ptr::null_mut()),
            INVALID_COMMAND
        );
        let process_while_inactive = Process {
            id: notify(0, PROCESS, 0),
            pitch_ramp: 0.0,
            target_pitch: 0.0,
            first_frame: 0,
            frame_count: 0,
            input_length: 0,
            input: std::ptr::null(),
            output_length: 0,
            output: std::ptr::null_mut(),
        };
        assert_eq!(
            XApuEnqueueCommand(
                handle,
                (&raw const process_while_inactive).cast(),
                std::ptr::null_mut()
            ),
            S_OK
        );
        assert_eq!(XApuDequeueResult(handle, result.as_mut_ptr()), S_OK);
        // SAFETY: a successful dequeue initialized the result.
        let decoded = unsafe { result.assume_init() };
        let error = decoded.error;
        assert_eq!(error, INVALID_STREAM);

        let activate = Activate {
            id: notify(0, ACTIVATE, 0),
            channels: 1,
            init_length: 0,
            init: std::ptr::null(),
            start_pitch: 0.0,
            processing_length: 0,
            processing: std::ptr::null_mut(),
        };
        assert_eq!(
            XApuEnqueueCommand(
                handle,
                (&raw const activate).cast(),
                std::ptr::null_mut()
            ),
            S_OK
        );
        let first = dequeue(handle);
        let first_error = first.error;
        assert_eq!(first_error, S_OK);
        assert_eq!(
            XApuEnqueueCommand(
                handle,
                (&raw const activate).cast(),
                std::ptr::null_mut()
            ),
            S_OK
        );
        let second = dequeue(handle);
        let second_error = second.error;
        assert_eq!(second_error, ALREADY_ACTIVE);
        let inactive = Activate {
            id: notify(1, ACTIVATE, 0),
            channels: 3,
            init_length: 0,
            init: std::ptr::null(),
            start_pitch: 0.0,
            processing_length: 0,
            processing: std::ptr::null_mut(),
        };
        assert_eq!(
            XApuEnqueueCommand(
                handle,
                (&raw const inactive).cast(),
                std::ptr::null_mut()
            ),
            S_OK
        );
        let third = dequeue(handle);
        let third_error = third.error;
        assert_eq!(third_error, E_INVALIDARG);
        assert_eq!(XApuDisconnect(handle), S_OK);
    }

    #[test]
    fn decode_round_trip_decodes_opus_silence_frames() {
        let input = connect_input(DECODE_OPUS, 1, 2, 64, 0, 0);
        let (handle, _output) = connect(&input);
        let activate = Activate {
            id: CommandId {
                kind: ACTIVATE,
                stream: 0,
                sequence: 1,
                options: 0,
                context: 0,
            },
            channels: 1,
            init_length: 0,
            init: std::ptr::null(),
            start_pitch: 0.0,
            processing_length: 0,
            processing: std::ptr::null_mut(),
        };
        let mut total = 0u32;
        assert_eq!(
            XApuEnqueueCommand(handle, (&raw const activate).cast(), &mut total),
            S_OK
        );
        assert_eq!(total, 1);
        let activated = dequeue(handle);
        let activated_error = activated.error;
        assert_eq!(activated_error, S_OK);

        // A 20 ms Opus frame at 48 kHz: 960 mono samples of silence.
        let packet: [u8; 3] = [0xF8, 0xFF, 0xFE];
        let mut pcm = vec![1.0f32; 960];
        let process = Process {
            id: CommandId {
                kind: PROCESS,
                stream: 0,
                sequence: 2,
                options: 0,
                context: 0,
            },
            pitch_ramp: 0.0,
            target_pitch: 0.0,
            first_frame: 0,
            frame_count: 960,
            input_length: packet.len() as u32,
            input: packet.as_ptr(),
            output_length: (pcm.len() * 4) as u32,
            output: pcm.as_mut_ptr().cast::<u8>(),
        };
        assert_eq!(
            XApuEnqueueCommand(handle, (&raw const process).cast(), &mut total),
            S_OK
        );
        assert_eq!(total, 2);
        let result = dequeue(handle);
        let error = result.error;
        let frames = result.frames;
        let output_length = result.output_length;
        let input_length = result.input_length;
        assert_eq!(error, S_OK);
        assert_eq!(frames, 960);
        assert_eq!(output_length, 960 * 4);
        assert_eq!(input_length, packet.len() as u32);
        assert!(
            pcm.iter().all(|sample| sample.is_finite() && sample.abs() < 1e-3),
            "silence packet produced unexpected samples: {:?}",
            &pcm[..8]
        );
        assert_eq!(XApuDisconnect(handle), S_OK);
    }
}
