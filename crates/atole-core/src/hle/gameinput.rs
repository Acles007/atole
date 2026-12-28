//! Minimal playable `gameinput.dll` HLE module ported from `refs/vodka`
//! `larp-hle::modules::gameinput` (v0.9.2, GPL-3.0).
//!
//! Provides two connected virtual devices (one merged gamepad and one
//! keyboard) backed by:
//! - XInput slots 0..3 loaded dynamically (`xinput1_4.dll` -> `xinput9_1_0.dll`)
//!   with zero static `xinput*.dll` imports and a background empty-slot probe.
//! - Basic Win32 keyboard & mouse fallback while this process owns the
//!   foreground window.
//! - Optional deterministic input script via `ATOLE_INPUT_SCRIPT` (fallback
//!   `LARP_INPUT_SCRIPT`) supporting either inline specs (`5s:A:200ms`) or
//!   file-based VODKA script lines (`5s press A 200`).
//!
//! Intentionally omits detours, SDL3, PlayStation/DualSense HID, haptics,
//! speaker routing, and the F10 overlay menu.
#![allow(non_snake_case)]
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::collections::VecDeque;
use std::ffi::c_void;
use std::ops::Deref;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Condvar, LazyLock, Mutex, MutexGuard, PoisonError};
use std::thread::ThreadId;
use std::time::{Duration, Instant};

use windows_sys::core::HRESULT;
use windows_sys::Win32::Foundation::{E_INVALIDARG, E_NOINTERFACE, E_NOTIMPL, S_OK};

use super::{HleExport, HleModule};
use crate::logging;

pub const DEVICE_DISCONNECTED: HRESULT = 0x838A_0001_u32 as i32;
pub const DEVICE_NOT_FOUND: HRESULT = 0x838A_0002_u32 as i32;
pub const READING_NOT_FOUND: HRESULT = 0x838A_0003_u32 as i32;
pub const REFERENCE_TOO_OLD: HRESULT = 0x838A_0004_u32 as i32;

/// Input kinds reported by our virtual devices.
pub const KEYBOARD_KIND: u32 = 0x10;
pub const GAMEPAD_KIND: u32 = 0x4_0000;
const STATUS_CONNECTED: u32 = 0x3;
const ASYNC_ENUMERATION: u32 = 1;

/// GameInput gamepad button bitmask.
pub const MENU: u32 = 0x1;
pub const VIEW: u32 = 0x2;
pub const A: u32 = 0x4;
pub const B: u32 = 0x8;
pub const X: u32 = 0x10;
pub const Y: u32 = 0x20;
pub const UP: u32 = 0x40;
pub const DOWN: u32 = 0x80;
pub const LEFT: u32 = 0x100;
pub const RIGHT: u32 = 0x200;
pub const LEFT_SHOULDER: u32 = 0x400;
pub const RIGHT_SHOULDER: u32 = 0x800;
pub const LEFT_STICK: u32 = 0x1000;
pub const RIGHT_STICK: u32 = 0x2000;

const PADS: usize = 4;
const PAD: usize = 0;
const KEYBOARD: usize = 1;
const DEVICES: usize = 2;

const HISTORY: usize = 32;
const POLL_INTERVAL: Duration = Duration::from_millis(8);
const EMPTY_SLOT_RECHECK: Duration = Duration::from_secs(1);
const MAX_ACTION_LOGS: u32 = 128;

const BUTTON_NAMES: [(&str, u32); 14] = [
    ("A", A),
    ("B", B),
    ("X", X),
    ("Y", Y),
    ("MENU", MENU),
    ("VIEW", VIEW),
    ("UP", UP),
    ("DOWN", DOWN),
    ("LEFT", LEFT),
    ("RIGHT", RIGHT),
    ("LB", LEFT_SHOULDER),
    ("RB", RIGHT_SHOULDER),
    ("LS", LEFT_STICK),
    ("RS", RIGHT_STICK),
];

const SCRIPT_BUTTON_ALIASES: [(&str, u32); 18] = [
    ("A", A),
    ("B", B),
    ("X", X),
    ("Y", Y),
    ("MENU", MENU),
    ("START", MENU),
    ("VIEW", VIEW),
    ("BACK", VIEW),
    ("UP", UP),
    ("DOWN", DOWN),
    ("LEFT", LEFT),
    ("RIGHT", RIGHT),
    ("LEFT_SHOULDER", LEFT_SHOULDER),
    ("LB", LEFT_SHOULDER),
    ("RIGHT_SHOULDER", RIGHT_SHOULDER),
    ("RB", RIGHT_SHOULDER),
    ("LEFT_STICK", LEFT_STICK),
    ("RIGHT_STICK", RIGHT_STICK),
];

/// Gamepad reading layout matching the console GameInput ABI.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PadState {
    pub buttons: u32,
    pub left_trigger: f32,
    pub right_trigger: f32,
    pub left_x: f32,
    pub left_y: f32,
    pub right_x: f32,
    pub right_y: f32,
}

const _: () = assert!(size_of::<PadState>() == 28);

impl PadState {
    pub fn pressed(&self) -> bool {
        self.buttons != 0
            || [
                self.left_trigger,
                self.right_trigger,
                self.left_x,
                self.left_y,
                self.right_x,
                self.right_y,
            ]
            .iter()
            .any(|v| v.abs() > 0.25)
    }

    fn merge(&mut self, other: PadState) {
        self.buttons |= other.buttons;
        self.left_trigger = self.left_trigger.max(other.left_trigger);
        self.right_trigger = self.right_trigger.max(other.right_trigger);
        if other.left_x.abs() > self.left_x.abs() {
            self.left_x = other.left_x;
        }
        if other.left_y.abs() > self.left_y.abs() {
            self.left_y = other.left_y;
        }
        if other.right_x.abs() > self.right_x.abs() {
            self.right_x = other.right_x;
        }
        if other.right_y.abs() > self.right_y.abs() {
            self.right_y = other.right_y;
        }
    }
}

/// `GameInputKeyState` layout.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct KeyState {
    pub scan_code: u32,
    pub code_point: u32,
    pub virtual_key: u8,
    pub is_dead_key: bool,
    pub _pad: [u8; 2],
}

const _: () = assert!(size_of::<KeyState>() == 12);

/// Deterministic button/stick script step.
#[derive(Clone, Copy, Debug, PartialEq)]
enum When {
    Seconds(Duration),
    Frame(u64),
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum What {
    Press(u32, Duration),
    Down(u32),
    Up(u32),
    Stick(usize, f32, f32),
    Trigger(usize, f32),
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct ScriptStep {
    when: When,
    what: What,
}

#[derive(Debug, Default)]
struct ScriptRunner {
    started: Option<Instant>,
    pending: Vec<ScriptStep>,
    buttons: u32,
    releases: Vec<(Instant, u32)>,
    sticks: [Option<(f32, f32)>; 2],
    triggers: [Option<f32>; 2],
}

fn parse_button(word: &str) -> Result<u32, String> {
    SCRIPT_BUTTON_ALIASES
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(word))
        .map(|(_, bit)| *bit)
        .ok_or_else(|| format!("unknown button `{word}`"))
}

fn parse_duration_ms(word: &str) -> Result<Duration, String> {
    let trimmed = word.trim();
    let ms = if let Some(s) = trimmed.strip_suffix("ms") {
        s.parse::<u64>()
            .map_err(|_| format!("bad hold duration `{word}`"))?
    } else if let Some(s) = trimmed.strip_suffix('s') {
        let secs = s
            .parse::<f64>()
            .map_err(|_| format!("bad hold duration `{word}`"))?;
        if !secs.is_finite() || secs <= 0.0 {
            return Err(format!("bad hold duration `{word}`"));
        }
        (secs * 1000.0).round() as u64
    } else {
        trimmed
            .parse::<u64>()
            .map_err(|_| format!("bad hold duration `{word}`"))?
    };
    if ms == 0 {
        return Err(format!("hold duration must be > 0: `{word}`"));
    }
    Ok(Duration::from_millis(ms.min(60_000)))
}

fn parse_when(word: &str) -> Result<When, String> {
    if let Some(frame) = word.strip_prefix('f') {
        frame
            .parse::<u64>()
            .map(When::Frame)
            .map_err(|_| format!("bad frame `{word}`"))
    } else if let Some(secs) = word.strip_suffix('s') {
        secs.parse::<f64>()
            .ok()
            .filter(|s| s.is_finite() && *s >= 0.0)
            .and_then(|s| Duration::try_from_secs_f64(s).ok())
            .map(When::Seconds)
            .ok_or_else(|| format!("bad time `{word}`"))
    } else {
        Err(format!("expected `<secs>s` or `f<frame>`, got `{word}`"))
    }
}

fn parse_level(word: &str, low: f32) -> Result<f32, String> {
    word.parse::<f32>()
        .ok()
        .filter(|v| v.is_finite() && (low..=1.0).contains(v))
        .ok_or_else(|| format!("`{word}` is not in {low}..=1.0"))
}

/// Parses either compact inline specs (`5s:A:200ms,8s:Y:150ms`) or VODKA
/// line-based script text (`5s press A 200`).
pub fn parse_script(text: &str) -> Result<Vec<(String, usize)>, String> {
    parse_script_steps(text).map(|steps| {
        steps
            .into_iter()
            .map(|s| (format!("{:?}", s.what), 1))
            .collect()
    })
}

fn parse_script_steps(text: &str) -> Result<Vec<ScriptStep>, String> {
    let mut steps = Vec::new();
    for (idx, raw_line) in text.lines().enumerate() {
        let line = raw_line.split('#').next().unwrap_or_default().trim();
        if line.is_empty() {
            continue;
        }
        // Support inline compact format: "5s:A:200ms;8s:A:200ms"
        if line.contains(':') && !line.contains(' ') {
            for part in line.split([',', ';']) {
                let part = part.trim();
                if part.is_empty() {
                    continue;
                }
                let fields: Vec<&str> = part.split(':').collect();
                let step = match fields.as_slice() {
                    [when_s, btn_s] => ScriptStep {
                        when: parse_when(when_s)?,
                        what: What::Press(parse_button(btn_s)?, Duration::from_millis(150)),
                    },
                    [when_s, btn_s, hold_s] => ScriptStep {
                        when: parse_when(when_s)?,
                        what: What::Press(parse_button(btn_s)?, parse_duration_ms(hold_s)?),
                    },
                    _ => {
                        return Err(format!(
                            "line {}: invalid inline script step `{part}`",
                            idx + 1
                        ));
                    }
                };
                steps.push(step);
            }
            continue;
        }

        let words: Vec<&str> = line.split_whitespace().collect();
        let Some((first, rest)) = words.split_first() else {
            continue;
        };
        let when = parse_when(first).map_err(|e| format!("line {}: {e}", idx + 1))?;
        let what = match rest {
            ["press", b] => What::Press(
                parse_button(b).map_err(|e| format!("line {}: {e}", idx + 1))?,
                Duration::from_millis(150),
            ),
            ["press", b, ms] => What::Press(
                parse_button(b).map_err(|e| format!("line {}: {e}", idx + 1))?,
                parse_duration_ms(ms).map_err(|e| format!("line {}: {e}", idx + 1))?,
            ),
            ["down", b] => What::Down(
                parse_button(b).map_err(|e| format!("line {}: {e}", idx + 1))?,
            ),
            ["up", b] => What::Up(
                parse_button(b).map_err(|e| format!("line {}: {e}", idx + 1))?,
            ),
            ["stick", side, x, y] => {
                let s = match *side {
                    "l" | "L" => 0,
                    "r" | "R" => 1,
                    _ => return Err(format!("line {}: stick side must be l/r", idx + 1)),
                };
                What::Stick(
                    s,
                    parse_level(x, -1.0).map_err(|e| format!("line {}: {e}", idx + 1))?,
                    parse_level(y, -1.0).map_err(|e| format!("line {}: {e}", idx + 1))?,
                )
            }
            ["trigger", side, v] => {
                let s = match *side {
                    "l" | "L" => 0,
                    "r" | "R" => 1,
                    _ => return Err(format!("line {}: trigger side must be l/r", idx + 1)),
                };
                What::Trigger(
                    s,
                    parse_level(v, 0.0).map_err(|e| format!("line {}: {e}", idx + 1))?,
                )
            }
            _ => return Err(format!("line {}: unrecognized script command", idx + 1)),
        };
        steps.push(ScriptStep { when, what });
    }
    Ok(steps)
}

impl ScriptRunner {
    fn from_env() -> Self {
        let raw = std::env::var("ATOLE_INPUT_SCRIPT")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                std::env::var("LARP_INPUT_SCRIPT")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
            });
        let Some(spec) = raw else {
            return Self::default();
        };
        let text = if std::path::Path::new(&spec).is_file() {
            match std::fs::read_to_string(&spec) {
                Ok(content) => content,
                Err(err) => {
                    logging::warn(format_args!("stage=gameinput_script_error err={err}"));
                    return Self::default();
                }
            }
        } else {
            spec
        };
        match parse_script_steps(&text) {
            Ok(steps) => {
                logging::info(format_args!(
                    "stage=gameinput_script_loaded steps={}",
                    steps.len()
                ));
                Self {
                    started: Some(Instant::now()),
                    pending: steps,
                    ..Self::default()
                }
            }
            Err(err) => {
                logging::warn(format_args!("stage=gameinput_script_invalid err={err}"));
                Self::default()
            }
        }
    }

    fn is_active(&self) -> bool {
        self.started.is_some()
    }

    fn advance(&mut self, now: Instant, current_frame: u64) -> Option<PadState> {
        let started = self.started?;
        let buttons = &mut self.buttons;
        self.releases.retain(|&(at, bit)| {
            if at <= now {
                *buttons &= !bit;
                false
            } else {
                true
            }
        });
        let elapsed = now.saturating_duration_since(started);
        let mut remaining = Vec::with_capacity(self.pending.len());
        for step in std::mem::take(&mut self.pending) {
            let due = match step.when {
                When::Seconds(at) => elapsed >= at,
                When::Frame(at) => current_frame >= at,
            };
            if !due {
                remaining.push(step);
                continue;
            }
            match step.what {
                What::Press(bit, hold) => {
                    self.buttons |= bit;
                    self.releases.push((now + hold, bit));
                    log_action(bit, "script", current_frame, elapsed);
                }
                What::Down(bit) => {
                    self.buttons |= bit;
                    log_action(bit, "script_down", current_frame, elapsed);
                }
                What::Up(bit) => {
                    self.buttons &= !bit;
                }
                What::Stick(s, x, y) => {
                    self.sticks[s] = (x != 0.0 || y != 0.0).then_some((x, y));
                }
                What::Trigger(s, v) => {
                    self.triggers[s] = (v != 0.0).then_some(v);
                }
            }
        }
        self.pending = remaining;
        let (lx, ly) = self.sticks[0].unwrap_or((0.0, 0.0));
        let (rx, ry) = self.sticks[1].unwrap_or((0.0, 0.0));
        Some(PadState {
            buttons: self.buttons,
            left_trigger: self.triggers[0].unwrap_or(0.0),
            right_trigger: self.triggers[1].unwrap_or(0.0),
            left_x: lx,
            left_y: ly,
            right_x: rx,
            right_y: ry,
        })
    }
}

fn button_label(bits: u32) -> String {
    let mut names = Vec::new();
    for (name, bit) in BUTTON_NAMES {
        if bits & bit != 0 {
            names.push(name);
        }
    }
    if names.is_empty() {
        format!("0x{bits:x}")
    } else {
        names.join("+")
    }
}

fn log_action(bits: u32, source: &str, frame: u64, elapsed: Duration) {
    static COUNT: AtomicU32 = AtomicU32::new(0);
    if COUNT.fetch_add(1, Ordering::Relaxed) < MAX_ACTION_LOGS {
        logging::info(format_args!(
            "stage=gameinput_action button={} source={source} frame={frame} t_ms={}",
            button_label(bits),
            elapsed.as_millis()
        ));
    }
}

// ---------------------------------------------------------------------------
// Dynamic XInput loader + Win32 keyboard/mouse fallback (zero static imports)
// ---------------------------------------------------------------------------

#[cfg(windows)]
mod host_input {
    use super::*;
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::POINT;
    use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryExW};
    use windows_sys::Win32::System::Threading::GetCurrentProcessId;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetWindowThreadProcessId,
    };

    const LOAD_LIBRARY_SEARCH_SYSTEM32: u32 = 0x0000_0800;

    #[link(name = "user32")]
    extern "system" {
        fn GetAsyncKeyState(vkey: i32) -> i16;
        fn MapVirtualKeyW(code: u32, map_type: u32) -> u32;
        fn GetCursorPos(pt: *mut POINT) -> i32;
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct XInputGamepad {
        buttons: u16,
        left_trigger: u8,
        right_trigger: u8,
        thumb_lx: i16,
        thumb_ly: i16,
        thumb_rx: i16,
        thumb_ry: i16,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct XInputState {
        packet_number: u32,
        gamepad: XInputGamepad,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct XInputVibration {
        left_motor_speed: u16,
        right_motor_speed: u16,
    }

    type FnXInputGetState = unsafe extern "system" fn(u32, *mut XInputState) -> u32;
    type FnXInputSetState = unsafe extern "system" fn(u32, *const XInputVibration) -> u32;

    struct XInputApi {
        get_state: FnXInputGetState,
        set_state: Option<FnXInputSetState>,
    }

    fn load_xinput() -> Option<XInputApi> {
        for dll in ["xinput1_4.dll", "xinput9_1_0.dll", "xinput1_3.dll"] {
            let wide: Vec<u16> = OsStr::new(dll)
                .encode_wide()
                .chain(std::iter::once(0))
                .collect();
            // SAFETY: null-terminated ASCII DLL name searched in System32.
            let module = unsafe {
                LoadLibraryExW(
                    wide.as_ptr(),
                    std::ptr::null_mut(),
                    LOAD_LIBRARY_SEARCH_SYSTEM32,
                )
            };
            if module.is_null() {
                continue;
            }
            // SAFETY: loaded XInput module exports `XInputGetState` / `XInputSetState`.
            let get_ptr = unsafe { GetProcAddress(module, c"XInputGetState".as_ptr().cast()) };
            if let Some(get_fn) = get_ptr {
                let set_ptr = unsafe { GetProcAddress(module, c"XInputSetState".as_ptr().cast()) };
                // SAFETY: exact XInput ABI signatures.
                let get_state: FnXInputGetState = unsafe { std::mem::transmute(get_fn) };
                let set_state: Option<FnXInputSetState> =
                    set_ptr.map(|p| unsafe { std::mem::transmute(p) });
                logging::info(format_args!("stage=gameinput_xinput_loaded dll={dll}"));
                return Some(XInputApi {
                    get_state,
                    set_state,
                });
            }
        }
        None
    }

    fn xinput_api() -> Option<&'static XInputApi> {
        static API: LazyLock<Option<XInputApi>> = LazyLock::new(load_xinput);
        API.as_ref()
    }

    static CONNECTED: [AtomicBool; PADS] = [const { AtomicBool::new(false) }; PADS];

    pub(super) fn start_empty_slot_scanner() {
        let Some(_) = xinput_api() else {
            return;
        };
        let _ = std::thread::Builder::new()
            .name("atole-xinput-scan".into())
            .spawn(|| loop {
                if let Some(api) = xinput_api() {
                    for (slot, flag) in CONNECTED.iter().enumerate() {
                        if flag.load(Ordering::Relaxed) {
                            continue;
                        }
                        let mut st = XInputState::default();
                        // SAFETY: `st` is valid writable storage for XInputGetState.
                        let ok = unsafe { (api.get_state)(slot as u32, &mut st) } == 0;
                        if ok {
                            flag.store(true, Ordering::Relaxed);
                            logging::info(format_args!(
                                "stage=gameinput_xinput_connected slot={slot}"
                            ));
                        }
                    }
                }
                std::thread::sleep(EMPTY_SLOT_RECHECK);
            });
    }

    fn norm_stick(raw: i16, deadzone: i16) -> f32 {
        let v = raw as i32;
        if v.abs() <= deadzone as i32 {
            return 0.0;
        }
        let max = if v < 0 { 32768.0 } else { 32767.0 };
        ((v.abs() - deadzone as i32) as f32 / (max - deadzone as f32))
            .clamp(0.0, 1.0)
            .copysign(v as f32)
    }

    const XINPUT_MAP: [(u16, u32); 14] = [
        (0x0001, UP),
        (0x0002, DOWN),
        (0x0004, LEFT),
        (0x0008, RIGHT),
        (0x0010, MENU),
        (0x0020, VIEW),
        (0x0040, LEFT_STICK),
        (0x0080, RIGHT_STICK),
        (0x0100, LEFT_SHOULDER),
        (0x0200, RIGHT_SHOULDER),
        (0x1000, A),
        (0x2000, B),
        (0x4000, X),
        (0x8000, Y),
    ];

    pub(super) fn poll_xinput() -> Option<PadState> {
        let api = xinput_api()?;
        let mut merged = PadState::default();
        let mut any = false;
        for (slot, flag) in CONNECTED.iter().enumerate() {
            if !flag.load(Ordering::Relaxed) {
                continue;
            }
            let mut st = XInputState::default();
            // SAFETY: `st` is valid writable storage.
            if unsafe { (api.get_state)(slot as u32, &mut st) } != 0 {
                flag.store(false, Ordering::Relaxed);
                continue;
            }
            any = true;
            let gp = st.gamepad;
            let mut buttons = 0u32;
            for (mask, bit) in XINPUT_MAP {
                if gp.buttons & mask != 0 {
                    buttons |= bit;
                }
            }
            let pad = PadState {
                buttons,
                left_trigger: (gp.left_trigger as f32 / 255.0).clamp(0.0, 1.0),
                right_trigger: (gp.right_trigger as f32 / 255.0).clamp(0.0, 1.0),
                left_x: norm_stick(gp.thumb_lx, 7849),
                left_y: norm_stick(gp.thumb_ly, 7849),
                right_x: norm_stick(gp.thumb_rx, 8689),
                right_y: norm_stick(gp.thumb_ry, 8689),
            };
            merged.merge(pad);
        }
        any.then_some(merged)
    }

    pub(super) fn set_rumble(low: u16, high: u16) {
        let Some(api) = xinput_api() else {
            return;
        };
        let Some(set_fn) = api.set_state else {
            return;
        };
        let vib = XInputVibration {
            left_motor_speed: low,
            right_motor_speed: high,
        };
        for (slot, flag) in CONNECTED.iter().enumerate() {
            if flag.load(Ordering::Relaxed) {
                // SAFETY: `vib` is valid readable storage.
                let _ = unsafe { set_fn(slot as u32, &vib) };
                break;
            }
        }
    }

    fn process_has_focus() -> bool {
        // SAFETY: plain Win32 window queries.
        unsafe {
            let fg = GetForegroundWindow();
            if fg.is_null() {
                return false;
            }
            let mut pid = 0u32;
            GetWindowThreadProcessId(fg, &mut pid);
            pid == GetCurrentProcessId()
        }
    }

    fn key_down(vk: i32) -> bool {
        // SAFETY: pure Win32 key state query.
        unsafe { (GetAsyncKeyState(vk) as u16) & 0x8000 != 0 }
    }

    /// Keyboard + basic relative mouse fallback mapped onto a virtual gamepad.
    ///
    /// Mapping:
    /// - `Enter` / `Space` -> A
    /// - `Esc` / `Backspace` -> B
    /// - `Tab` / `E` -> Y
    /// - `R` -> X
    /// - `W/A/S/D` -> Left Stick, Arrows -> D-Pad
    /// - `Shift` -> LB, `Ctrl` -> RB, `M` -> Menu, `P` -> View
    /// - Left/Right mouse button -> RT/LT, relative mouse motion -> Right Stick
    pub(super) struct KbdMouseState {
        last_cursor: Option<(i32, i32)>,
    }

    impl KbdMouseState {
        pub(super) fn new() -> Self {
            Self { last_cursor: None }
        }

        pub(super) fn poll(&mut self) -> (PadState, Vec<KeyState>) {
            if !process_has_focus() {
                self.last_cursor = None;
                return (PadState::default(), Vec::new());
            }
            let mut pad = PadState::default();
            for (vk, bit) in KBD_PAD_BINDINGS {
                if key_down(vk) {
                    pad.buttons |= bit;
                }
            }
            if key_down(b'W' as i32) {
                pad.left_y += 1.0;
            }
            if key_down(b'S' as i32) {
                pad.left_y -= 1.0;
            }
            if key_down(b'D' as i32) {
                pad.left_x += 1.0;
            }
            if key_down(b'A' as i32) {
                pad.left_x -= 1.0;
            }
            // Mouse buttons -> triggers
            if key_down(0x01) {
                pad.right_trigger = 1.0;
            }
            if key_down(0x02) {
                pad.left_trigger = 1.0;
            }
            // Relative mouse motion -> right stick
            let mut pt = POINT::default();
            // SAFETY: valid writable POINT.
            if unsafe { GetCursorPos(&mut pt) } != 0 {
                if let Some((lx, ly)) = self.last_cursor {
                    let dx = (pt.x - lx) as f32;
                    let dy = (pt.y - ly) as f32;
                    if dx.abs() > 0.5 || dy.abs() > 0.5 {
                        pad.right_x = (dx / 24.0).clamp(-1.0, 1.0);
                        pad.right_y = (-dy / 24.0).clamp(-1.0, 1.0);
                    }
                }
                self.last_cursor = Some((pt.x, pt.y));
            }

            let mut keys = Vec::new();
            for vk in 0x08u8..=0xDF {
                if key_down(vk as i32) {
                    // SAFETY: pure virtual-key to scan-code conversion.
                    let scan = unsafe { MapVirtualKeyW(u32::from(vk), 0) };
                    keys.push(KeyState {
                        scan_code: scan,
                        code_point: 0,
                        virtual_key: vk,
                        is_dead_key: false,
                        _pad: [0; 2],
                    });
                    if keys.len() >= 16 {
                        break;
                    }
                }
            }
            (pad, keys)
        }
    }
}

/// Default keyboard-to-gamepad bindings (virtual key, button bit).
pub const KBD_PAD_BINDINGS: [(i32, u32); 16] = [
    (0x0D, A),              // Enter
    (0x20, A),              // Space
    (0x1B, B),              // Esc
    (0x08, B),              // Backspace
    (0x09, Y),              // Tab
    (b'E' as i32, Y),       // E
    (b'R' as i32, X),       // R
    (0x26, UP),             // Up arrow
    (0x28, DOWN),           // Down arrow
    (0x25, LEFT),           // Left arrow
    (0x27, RIGHT),          // Right arrow
    (0x10, LEFT_SHOULDER),  // Shift
    (0x11, RIGHT_SHOULDER), // Ctrl
    (b'M' as i32, MENU),    // M
    (b'P' as i32, VIEW),    // P
    (b'F' as i32, LEFT_STICK),
];

// ---------------------------------------------------------------------------
// COM objects (`IGameInput`, `IGameInputDevice`, `IGameInputReading`)
// ---------------------------------------------------------------------------

#[repr(C)]
struct Table<const N: usize>([*const (); N]);
// SAFETY: function addresses only.
unsafe impl<const N: usize> Sync for Table<N> {}

#[repr(C)]
pub struct Object {
    vtable: &'static Table<22>,
    hub: *const Hub,
}

#[repr(C)]
pub struct Device {
    vtable: &'static Table<21>,
    hub: *const Hub,
    index: usize,
    info: DeviceInfo,
}

#[repr(C)]
#[derive(Default)]
#[allow(dead_code)]
struct DeviceInfo {
    size: u32,
    vendor: u16,
    product: u16,
    revision: u16,
    interface: u8,
    collection: u8,
    usage: [u16; 2],
    versions: [u16; 8],
    id: [u8; 32],
    root_id: [u8; 32],
    family: i32,
    capabilities: u32,
    supported_input: u32,
    rumble_motors: u32,
    rest: [u64; 26],
}

const _: () = assert!(std::mem::offset_of!(DeviceInfo, id) == 0x20);

fn device_kind(index: usize) -> u32 {
    if index == KEYBOARD {
        KEYBOARD_KIND
    } else {
        GAMEPAD_KIND
    }
}

impl Device {
    fn new(index: usize) -> Self {
        let mut id = [0u8; 32];
        id[..5].copy_from_slice(b"atole");
        id[31] = index as u8 + 1;
        Self {
            vtable: &DEVICE_VTABLE,
            hub: std::ptr::null(),
            index,
            info: DeviceInfo {
                size: size_of::<DeviceInfo>() as u32,
                id,
                root_id: id,
                supported_input: device_kind(index),
                rumble_motors: if index == PAD { 0x3 } else { 0 },
                ..Default::default()
            },
        }
    }

    fn hub(&self) -> &'static Hub {
        // SAFETY: initialized by `Hub::start` before publication.
        unsafe { &*self.hub }
    }
}

#[derive(Clone, PartialEq)]
enum Value {
    Pad(PadState),
    Keys(Vec<KeyState>),
}

#[repr(C)]
pub struct Reading {
    vtable: &'static Table<25>,
    refs: AtomicU32,
    device: *const Device,
    sequence: u64,
    timestamp: u64,
    value: Value,
}

impl Reading {
    fn kind(&self) -> u32 {
        match self.value {
            Value::Pad(_) => GAMEPAD_KIND,
            Value::Keys(_) => KEYBOARD_KIND,
        }
    }
}

struct Ref(NonNull<Reading>);

impl Ref {
    fn new(reading: Reading) -> Self {
        Self(NonNull::from(Box::leak(Box::new(reading))))
    }

    fn share(&self) -> *const Reading {
        reading_add_ref(self.0.as_ptr());
        self.0.as_ptr()
    }
}

impl Deref for Ref {
    type Target = Reading;
    fn deref(&self) -> &Reading {
        // SAFETY: `Ref` owns a live reference count.
        unsafe { self.0.as_ref() }
    }
}

impl Drop for Ref {
    fn drop(&mut self) {
        reading_release(self.0.as_ptr());
    }
}

type DeviceCallback = extern "system" fn(u64, *mut c_void, *const Device, u64, u32, u32);

#[derive(Clone, Copy)]
struct Registration {
    token: u64,
    device: usize,
    kind: u32,
    status: u32,
    context: usize,
    callback: DeviceCallback,
}

impl Registration {
    fn matches(&self, devices: &[Device; DEVICES], index: usize) -> bool {
        device_kind(index) & self.kind != 0
            && (self.device == 0 || self.device == &devices[index] as *const Device as usize)
    }

    fn event(&self, device: usize, timestamp: u64, current: u32, previous: u32) -> Event {
        Event {
            registration: *self,
            device,
            timestamp,
            current,
            previous,
        }
    }
}

struct Event {
    registration: Registration,
    device: usize,
    timestamp: u64,
    current: u32,
    previous: u32,
}

#[derive(Default)]
struct Slot {
    connected: bool,
    sequence: u64,
    history: VecDeque<Ref>,
}

struct State {
    slots: [Slot; DEVICES],
    callbacks: Vec<Registration>,
    pending: Vec<Event>,
    running: Vec<(u64, ThreadId)>,
}

impl State {
    fn update(
        &mut self,
        devices: &[Device; DEVICES],
        index: usize,
        value: Value,
        ts: u64,
        events: &mut Vec<Event>,
    ) {
        let slot = &mut self.slots[index];
        let came = !slot.connected;
        slot.connected = true;
        if came {
            for reg in &self.callbacks {
                if reg.status & STATUS_CONNECTED != 0 && reg.matches(devices, index) {
                    events.push(reg.event(index, ts, STATUS_CONNECTED, 0));
                }
            }
        }
        let changed = slot.history.back().is_none_or(|prev| prev.value != value);
        if changed {
            slot.sequence = slot.sequence.wrapping_add(1);
            let reading = Ref::new(Reading {
                vtable: &READING_VTABLE,
                refs: AtomicU32::new(1),
                device: &devices[index],
                sequence: slot.sequence,
                timestamp: ts,
                value,
            });
            slot.history.push_back(reading);
            while slot.history.len() > HISTORY {
                slot.history.pop_front();
            }
        }
    }
}

pub struct Hub {
    object: Object,
    devices: [Device; DEVICES],
    state: Mutex<State>,
    returned: Condvar,
}

// SAFETY: back-pointers are set once before sharing; mutable state is locked.
unsafe impl Send for Hub {}
unsafe impl Sync for Hub {}

fn lock<T: ?Sized>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

static START: LazyLock<Instant> = LazyLock::new(Instant::now);

fn now_us() -> u64 {
    START.elapsed().as_micros() as u64
}

impl Hub {
    fn new() -> &'static Hub {
        let hub = Box::into_raw(Box::new(Hub {
            object: Object {
                vtable: &INPUT_VTABLE,
                hub: std::ptr::null(),
            },
            devices: std::array::from_fn(Device::new),
            state: Mutex::new(State {
                slots: Default::default(),
                callbacks: Vec::new(),
                pending: Vec::new(),
                running: Vec::new(),
            }),
            returned: Condvar::new(),
        }));
        // SAFETY: sole owner prior to leaking as &'static Hub.
        unsafe {
            (*hub).object.hub = hub;
            for dev in &mut (*hub).devices {
                dev.hub = hub;
            }
            &*hub
        }
    }

    fn start() -> &'static Hub {
        let hub = Self::new();
        // Seed initial connected neutral readings so early polls succeed.
        let ts = now_us();
        {
            let mut st = lock(&hub.state);
            let mut events = Vec::new();
            st.update(&hub.devices, PAD, Value::Pad(PadState::default()), ts, &mut events);
            st.update(&hub.devices, KEYBOARD, Value::Keys(Vec::new()), ts, &mut events);
        }
        #[cfg(windows)]
        host_input::start_empty_slot_scanner();

        let _ = std::thread::Builder::new()
            .name("atole-gameinput".into())
            .spawn(move || poll_loop(hub));
        hub
    }

    fn index(&self, device: *const Device) -> Option<usize> {
        (0..DEVICES).find(|&i| std::ptr::eq(device, &self.devices[i]))
    }

    fn deliver(&self, events: Vec<Event>) {
        if events.is_empty() {
            return;
        }
        let me = std::thread::current().id();
        for ev in events {
            let live = {
                let mut st = lock(&self.state);
                let ok = st.callbacks.iter().any(|r| r.token == ev.registration.token);
                if ok {
                    st.running.push((ev.registration.token, me));
                }
                ok
            };
            if !live {
                continue;
            }
            (ev.registration.callback)(
                ev.registration.token,
                ev.registration.context as *mut c_void,
                &self.devices[ev.device],
                ev.timestamp,
                ev.current,
                ev.previous,
            );
            let mut st = lock(&self.state);
            if let Some(pos) = st
                .running
                .iter()
                .position(|&(tok, tid)| tok == ev.registration.token && tid == me)
            {
                st.running.swap_remove(pos);
            }
            self.returned.notify_all();
        }
    }
}

fn poll_loop(hub: &'static Hub) {
    let mut script = ScriptRunner::from_env();
    #[cfg(windows)]
    let mut kbd = host_input::KbdMouseState::new();
    #[cfg(windows)]
    let script_exclusive = script.is_active()
        && std::env::var_os("ATOLE_INPUT_SCRIPT_EXCLUSIVE")
            .is_some_and(|v| v != "0" && !v.is_empty());
    #[cfg(windows)]
    let mut prev_pad_buttons = 0u32;
    #[cfg(windows)]
    let mut prev_kbd_buttons = 0u32;

    loop {
        let now = Instant::now();
        let frame = crate::frame_clock::current_frame();
        let mut merged_pad = PadState::default();
        #[cfg(not(windows))]
        let keys: Vec<KeyState> = Vec::new();
        #[cfg(windows)]
        let keys: Vec<KeyState> = if script_exclusive {
            Vec::new()
        } else {
            if let Some(xp) = host_input::poll_xinput() {
                let new_btns = xp.buttons & !prev_pad_buttons;
                if new_btns != 0 {
                    log_action(new_btns, "xinput", frame, START.elapsed());
                }
                prev_pad_buttons = xp.buttons;
                merged_pad.merge(xp);
            } else {
                prev_pad_buttons = 0;
            }
            let (km_pad, km_keys) = kbd.poll();
            let new_km = km_pad.buttons & !prev_kbd_buttons;
            if new_km != 0 {
                log_action(new_km, "kbd", frame, START.elapsed());
            }
            prev_kbd_buttons = km_pad.buttons;
            merged_pad.merge(km_pad);
            km_keys
        };

        if script.is_active() {
            if let Some(sp) = script.advance(now, frame) {
                merged_pad.merge(sp);
            }
        }

        let ts = now_us();
        let mut events = Vec::new();
        {
            let mut st = lock(&hub.state);
            events.append(&mut st.pending);
            st.update(&hub.devices, PAD, Value::Pad(merged_pad), ts, &mut events);
            st.update(&hub.devices, KEYBOARD, Value::Keys(keys), ts, &mut events);
        }
        hub.deliver(events);
        std::thread::sleep(POLL_INTERVAL);
    }
}

static HUB: LazyLock<&'static Hub> = LazyLock::new(Hub::start);
static NEXT_TOKEN: AtomicU64 = AtomicU64::new(1);

type This = *const Object;
type Out = *mut *const c_void;

fn fail(out: Out, hr: HRESULT) -> HRESULT {
    if !out.is_null() {
        // SAFETY: checked non-null.
        unsafe { out.write(std::ptr::null()) };
    }
    hr
}

fn hand(out: Out, reading: Option<&Ref>) -> HRESULT {
    match reading {
        _ if out.is_null() => E_INVALIDARG,
        Some(r) => {
            // SAFETY: checked non-null.
            unsafe { out.write(r.share().cast()) };
            S_OK
        }
        None => fail(out, READING_NOT_FOUND),
    }
}

fn write_token(out: *mut u64) -> HRESULT {
    if !out.is_null() {
        // SAFETY: checked non-null.
        unsafe { out.write(NEXT_TOKEN.fetch_add(1, Ordering::Relaxed)) };
    }
    S_OK
}

fn hub(this: This) -> &'static Hub {
    // SAFETY: `this` is a hub's `Object`; hubs live for the process.
    unsafe { &*(*this).hub }
}

extern "system" fn no_interface(_: *const c_void, _: *const c_void, out: Out) -> HRESULT {
    fail(out, E_NOINTERFACE)
}
extern "system" fn add_ref(_: *const c_void) -> u32 {
    1
}
extern "system" fn timestamp(_: This) -> u64 {
    now_us()
}

extern "system" fn current_reading(
    this: This,
    kind: u32,
    device: *const Device,
    out: Out,
) -> HRESULT {
    let hub = hub(this);
    let st = lock(&hub.state);
    let newest = |i: usize| st.slots[i].history.back().filter(|r| r.kind() & kind != 0);
    let found = if device.is_null() {
        (0..DEVICES)
            .filter(|&i| st.slots[i].connected)
            .filter_map(newest)
            .max_by_key(|r| r.timestamp)
    } else {
        match hub.index(device) {
            None => return fail(out, E_INVALIDARG),
            Some(i) if !st.slots[i].connected => return fail(out, DEVICE_DISCONNECTED),
            Some(i) => newest(i),
        }
    };
    hand(out, found)
}

fn relative_reading(
    this: This,
    reference: *const Reading,
    kind: u32,
    device: *const Device,
    out: Out,
    forward: bool,
) -> HRESULT {
    if reference.is_null() {
        return fail(out, E_INVALIDARG);
    }
    let hub = hub(this);
    // SAFETY: caller holds a live reference.
    let reference = unsafe { &*reference };
    let Some(index) = hub.index(reference.device) else {
        return fail(out, E_INVALIDARG);
    };
    if !device.is_null() && !std::ptr::eq(device, reference.device) {
        return fail(out, E_INVALIDARG);
    }
    let st = lock(&hub.state);
    let history = &st.slots[index].history;
    if history
        .front()
        .is_none_or(|oldest| reference.sequence < oldest.sequence)
    {
        return fail(out, REFERENCE_TOO_OLD);
    }
    let wanted = |r: &&Ref| r.kind() & kind != 0;
    let found = if forward {
        history
            .iter()
            .filter(|r| r.sequence > reference.sequence)
            .find(wanted)
    } else {
        history
            .iter()
            .rev()
            .filter(|r| r.sequence < reference.sequence)
            .find(wanted)
    };
    hand(out, found)
}

extern "system" fn next_reading(
    this: This,
    reference: *const Reading,
    kind: u32,
    device: *const Device,
    out: Out,
) -> HRESULT {
    relative_reading(this, reference, kind, device, out, true)
}

extern "system" fn previous_reading(
    this: This,
    reference: *const Reading,
    kind: u32,
    device: *const Device,
    out: Out,
) -> HRESULT {
    relative_reading(this, reference, kind, device, out, false)
}

extern "system" fn temporal_reading(
    this: This,
    time: u64,
    device: *const Device,
    out: Out,
) -> HRESULT {
    let hub = hub(this);
    let Some(index) = hub.index(device) else {
        return fail(out, E_INVALIDARG);
    };
    let st = lock(&hub.state);
    let found = st.slots[index]
        .history
        .iter()
        .rev()
        .find(|r| r.timestamp <= time);
    hand(out, found)
}

extern "system" fn register_reading(
    _: This,
    _: *const c_void,
    _: u32,
    _: f32,
    _: *mut c_void,
    _: *const c_void,
    out: *mut u64,
) -> HRESULT {
    write_token(out)
}

extern "system" fn register_device(
    this: This,
    device: *const Device,
    kind: u32,
    status: u32,
    enumeration: u32,
    context: *mut c_void,
    callback: Option<DeviceCallback>,
    out: *mut u64,
) -> HRESULT {
    let Some(callback) = callback else {
        return E_INVALIDARG;
    };
    let hub = hub(this);
    let reg = Registration {
        token: NEXT_TOKEN.fetch_add(1, Ordering::Relaxed),
        device: device as usize,
        kind,
        status,
        context: context as usize,
        callback,
    };
    let mut found = Vec::new();
    {
        let mut st = lock(&hub.state);
        if enumeration != 0 && status & STATUS_CONNECTED != 0 {
            let ts = now_us();
            found = (0..DEVICES)
                .filter(|&i| st.slots[i].connected && reg.matches(&hub.devices, i))
                .map(|i| reg.event(i, ts, STATUS_CONNECTED, 0))
                .collect();
        }
        st.callbacks.push(reg);
        if enumeration == ASYNC_ENUMERATION {
            st.pending.append(&mut found);
        }
    }
    if !out.is_null() {
        // SAFETY: checked non-null.
        unsafe { out.write(reg.token) };
    }
    hub.deliver(found);
    S_OK
}

extern "system" fn register_other(
    _: This,
    _: *const c_void,
    _: *mut c_void,
    _: *const c_void,
    out: *mut u64,
) -> HRESULT {
    write_token(out)
}

fn forget(this: This, token: u64) {
    let mut st = lock(&hub(this).state);
    st.callbacks.retain(|r| r.token != token);
    st.pending.retain(|e| e.registration.token != token);
}

extern "system" fn stop_callback(this: This, token: u64) {
    forget(this, token);
}

extern "system" fn unregister_callback(this: This, token: u64, timeout: u64) -> bool {
    forget(this, token);
    let hub = hub(this);
    let me = std::thread::current().id();
    let deadline = Instant::now().checked_add(Duration::from_micros(timeout));
    let mut st = lock(&hub.state);
    loop {
        let running = st.running.iter().filter(|r| r.0 == token);
        if running.clone().any(|r| r.1 == me) {
            return false;
        }
        if running.count() == 0 {
            return true;
        }
        st = match deadline {
            None => hub.returned.wait(st).unwrap_or_else(PoisonError::into_inner),
            Some(d) => {
                let Some(left) = d.checked_duration_since(Instant::now()) else {
                    return false;
                };
                hub.returned
                    .wait_timeout(st, left)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0
            }
        };
    }
}

extern "system" fn create_dispatcher(_: This, out: Out) -> HRESULT {
    fail(out, E_NOTIMPL)
}
extern "system" fn create_aggregate(_: This, _: u32, out: Out) -> HRESULT {
    fail(out, E_NOTIMPL)
}
extern "system" fn find_by_id(this: This, id: *const [u8; 32], out: Out) -> HRESULT {
    if id.is_null() || out.is_null() {
        return fail(out, E_INVALIDARG);
    }
    // SAFETY: checked non-null.
    let id = unsafe { &*id };
    match hub(this).devices.iter().find(|d| d.info.id == *id) {
        Some(dev) => {
            // SAFETY: checked non-null.
            unsafe { out.write((dev as *const Device).cast()) };
            S_OK
        }
        None => fail(out, DEVICE_NOT_FOUND),
    }
}
extern "system" fn find_device(_: This, _: *const c_void, out: Out) -> HRESULT {
    fail(out, DEVICE_NOT_FOUND)
}
extern "system" fn enable_oem_device(_: This, _: u16, _: u16, _: u8, _: u8) -> HRESULT {
    S_OK
}
extern "system" fn set_focus_policy(_: This, _: u32) {}

static INPUT_VTABLE: Table<22> = Table([
    no_interface as *const (),
    add_ref as *const (),
    add_ref as *const (),
    timestamp as *const (),
    current_reading as *const (),
    next_reading as *const (),
    previous_reading as *const (),
    temporal_reading as *const (),
    register_reading as *const (),
    register_device as *const (),
    register_other as *const (),
    register_other as *const (),
    stop_callback as *const (),
    unregister_callback as *const (),
    create_dispatcher as *const (),
    create_aggregate as *const (),
    find_by_id as *const (),
    find_device as *const (),
    find_device as *const (),
    find_device as *const (),
    enable_oem_device as *const (),
    set_focus_policy as *const (),
]);

extern "system" fn device_info(this: *const Device) -> *const DeviceInfo {
    // SAFETY: one of our static devices.
    unsafe { &(*this).info }
}

extern "system" fn device_status(this: *const Device) -> u32 {
    // SAFETY: one of our static devices.
    let dev = unsafe { &*this };
    if lock(&dev.hub().state).slots[dev.index].connected {
        STATUS_CONNECTED
    } else {
        0
    }
}

extern "system" fn set_rumble(this: *const Device, params: *const [f32; 4]) {
    // SAFETY: one of our static devices.
    let dev = unsafe { &*this };
    if dev.index != PAD {
        return;
    }
    let [low, high, _, _] = if params.is_null() {
        [0.0; 4]
    } else {
        // SAFETY: checked non-null.
        unsafe { *params }
    };
    #[cfg(windows)]
    {
        let scale = |v: f32| (v.clamp(0.0, 1.0) * f32::from(u16::MAX)) as u16;
        host_input::set_rumble(scale(low), scale(high));
    }
    #[cfg(not(windows))]
    let _ = (low, high);
}

extern "system" fn device_unsupported<const SLOT: usize>(_: *const c_void) -> HRESULT {
    E_NOTIMPL
}

static DEVICE_VTABLE: Table<21> = Table([
    no_interface as *const (),
    add_ref as *const (),
    add_ref as *const (),
    device_info as *const (),
    device_status as *const (),
    device_unsupported::<0x28> as *const (),
    device_unsupported::<0x30> as *const (),
    device_unsupported::<0x38> as *const (),
    device_unsupported::<0x40> as *const (),
    device_unsupported::<0x48> as *const (),
    set_rumble as *const (),
    device_unsupported::<0x58> as *const (),
    device_unsupported::<0x60> as *const (),
    device_unsupported::<0x68> as *const (),
    device_unsupported::<0x70> as *const (),
    device_unsupported::<0x78> as *const (),
    device_unsupported::<0x80> as *const (),
    device_unsupported::<0x88> as *const (),
    device_unsupported::<0x90> as *const (),
    device_unsupported::<0x98> as *const (),
    device_unsupported::<0xa0> as *const (),
]);

fn reading<'a>(this: *const Reading) -> &'a Reading {
    // SAFETY: live reference held by caller.
    unsafe { &*this }
}

extern "system" fn reading_add_ref(this: *const Reading) -> u32 {
    reading(this).refs.fetch_add(1, Ordering::Relaxed) + 1
}

extern "system" fn reading_release(this: *const Reading) -> u32 {
    let left = reading(this).refs.fetch_sub(1, Ordering::AcqRel) - 1;
    if left == 0 {
        // SAFETY: last reference dropped; boxed in `Ref::new`.
        drop(unsafe { Box::from_raw(this.cast_mut()) });
    }
    left
}

extern "system" fn reading_kind(this: *const Reading) -> u32 {
    reading(this).kind()
}

extern "system" fn reading_sequence(this: *const Reading, kind: u32) -> u64 {
    let r = reading(this);
    if r.kind() & kind != 0 {
        r.sequence
    } else {
        0
    }
}

extern "system" fn reading_timestamp(this: *const Reading) -> u64 {
    reading(this).timestamp
}

extern "system" fn reading_device(this: *const Reading, out: *mut *const Device) {
    if !out.is_null() {
        // SAFETY: checked non-null.
        unsafe { out.write(reading(this).device) };
    }
}

extern "system" fn reading_key_count(this: *const Reading) -> u32 {
    match &reading(this).value {
        Value::Keys(keys) => keys.len() as u32,
        Value::Pad(_) => 0,
    }
}

extern "system" fn reading_key_state(
    this: *const Reading,
    count: u32,
    out: *mut KeyState,
) -> u32 {
    let Value::Keys(keys) = &reading(this).value else {
        return 0;
    };
    if out.is_null() {
        return 0;
    }
    let n = keys.len().min(count as usize);
    // SAFETY: caller provides room for `count` KeyState entries.
    unsafe { std::ptr::copy_nonoverlapping(keys.as_ptr(), out, n) };
    n as u32
}

extern "system" fn reading_gamepad_state(this: *const Reading, out: *mut PadState) -> bool {
    match &reading(this).value {
        Value::Pad(state) if !out.is_null() => {
            // SAFETY: checked non-null.
            unsafe { out.write(*state) };
            true
        }
        _ => false,
    }
}

extern "system" fn reading_nothing(_: *const c_void) -> usize {
    0
}

static READING_VTABLE: Table<25> = Table([
    no_interface as *const (),
    reading_add_ref as *const (),
    reading_release as *const (),
    reading_kind as *const (),
    reading_sequence as *const (),
    reading_timestamp as *const (),
    reading_device as *const (),
    reading_nothing as *const (),
    reading_nothing as *const (),
    reading_nothing as *const (),
    reading_nothing as *const (),
    reading_nothing as *const (),
    reading_nothing as *const (),
    reading_nothing as *const (),
    reading_key_count as *const (),
    reading_key_state as *const (),
    reading_nothing as *const (),
    reading_nothing as *const (),
    reading_nothing as *const (),
    reading_nothing as *const (),
    reading_nothing as *const (),
    reading_nothing as *const (),
    reading_gamepad_state as *const (),
    reading_nothing as *const (),
    reading_nothing as *const (),
]);

/// `gameinput.dll` export `#1` (`GameInputCreate`).
pub extern "system" fn GameInputCreate(out: *mut This) -> HRESULT {
    if out.is_null() {
        return E_INVALIDARG;
    }
    logging::info(format_args!("stage=gameinput_create"));
    // SAFETY: checked non-null; `HUB` lives for the entire process.
    unsafe { out.write(&HUB.object) };
    S_OK
}

pub(crate) fn module() -> HleModule {
    HleModule {
        name: "gameinput",
        dlls: &["gameinput.dll"],
        exports: vec![HleExport {
            name: "#1",
            address: GameInputCreate as *const () as usize,
        }],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_inline_and_line_scripts() {
        let inline = parse_script_steps("5s:A:200ms,8s:Y:150ms").unwrap();
        assert_eq!(inline.len(), 2);
        assert_eq!(
            inline[0],
            ScriptStep {
                when: When::Seconds(Duration::from_secs(5)),
                what: What::Press(A, Duration::from_millis(200)),
            }
        );
        assert_eq!(
            inline[1],
            ScriptStep {
                when: When::Seconds(Duration::from_secs(8)),
                what: What::Press(Y, Duration::from_millis(150)),
            }
        );

        let lines = parse_script_steps(
            "# comment\n3s press A 250\nf120 stick l 0.5 -0.5\n10s trigger r 1.0\n",
        )
        .unwrap();
        assert_eq!(lines.len(), 3);
        assert!(parse_script_steps("bad").is_err());
        assert!(parse_script_steps("5s:UNKNOWN:100ms").is_err());
    }

    #[test]
    fn script_runner_advances_and_releases_buttons() {
        let t0 = Instant::now();
        let mut runner = ScriptRunner {
            started: Some(t0),
            pending: parse_script_steps("1s:A:200ms").unwrap(),
            ..ScriptRunner::default()
        };
        let early = runner.advance(t0 + Duration::from_millis(500), 1).unwrap();
        assert_eq!(early.buttons, 0);
        let held = runner.advance(t0 + Duration::from_millis(1050), 2).unwrap();
        assert_eq!(held.buttons, A);
        let released = runner.advance(t0 + Duration::from_millis(1300), 3).unwrap();
        assert_eq!(released.buttons, 0);
    }

    #[test]
    fn hub_reading_history_and_pad_merge() {
        let hub = Hub::new();
        let mut events = Vec::new();
        {
            let mut st = lock(&hub.state);
            st.update(
                &hub.devices,
                PAD,
                Value::Pad(PadState {
                    buttons: A,
                    ..Default::default()
                }),
                1000,
                &mut events,
            );
        }
        let mut out: *const c_void = std::ptr::null();
        assert_eq!(
            current_reading(&hub.object, GAMEPAD_KIND, &hub.devices[PAD], &mut out),
            S_OK
        );
        let mut state = PadState::default();
        assert!(reading_gamepad_state(out.cast(), &mut state));
        assert_eq!(state.buttons, A);
        reading_release(out.cast());

        let mut merged = PadState {
            buttons: A,
            left_x: 0.2,
            ..Default::default()
        };
        merged.merge(PadState {
            buttons: Y,
            left_x: -0.9,
            right_trigger: 0.8,
            ..Default::default()
        });
        assert_eq!(merged.buttons, A | Y);
        assert_eq!(merged.left_x, -0.9);
        assert_eq!(merged.right_trigger, 0.8);
    }
}
