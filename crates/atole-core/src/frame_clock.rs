//! Flat frame pacing (`FrameClock`) and lightweight frame-time telemetry
//! ported from `refs/vodka/crates/larp-gpu/src/frame.rs` (v0.9.2, GPL-3.0).
//!
//! Uses a per-thread Windows high-resolution waitable timer with a short spin
//! margin (`600 us` with timer / `1500 us` fallback) so frame caps (e.g.
//! `--fps-cap 30` -> `33,333 us`) stay flat without drift or catch-up bursts.

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Final spin margin when reusing a Windows high-resolution timer.
const TIMER_MARGIN: Duration = Duration::from_micros(600);
/// Fallback spin margin for `std::thread::sleep`.
const SPIN_MARGIN: Duration = Duration::from_micros(1500);
/// Fixed-size sample ring for frame-time percentiles (32 KiB, zero heap churn).
const SAMPLE_RING_CAP: usize = 8_192;

static CURRENT_FRAME: AtomicU64 = AtomicU64::new(0);
static CONFIGURED_FPS_CAP: AtomicU32 = AtomicU32::new(u32::MAX);
static TITLE_INTERVAL_US: AtomicU32 = AtomicU32::new(16_667);

/// Parses `ATOLE_FPS_CAP` / `LARP_FPS_CAP` (`0` = uncapped).
pub fn parse_fps_cap(raw: Option<&str>) -> u32 {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return 0;
    };
    if s.eq_ignore_ascii_case("off") || s.eq_ignore_ascii_case("none") || s == "0" {
        return 0;
    }
    s.parse::<u32>().unwrap_or(0).clamp(0, 240)
}

/// Active FPS cap configured via CLI/env (`0` = uncapped).
pub fn fps_cap() -> u32 {
    let cached = CONFIGURED_FPS_CAP.load(Ordering::Relaxed);
    if cached != u32::MAX {
        return cached;
    }
    let raw = std::env::var("ATOLE_FPS_CAP")
        .ok()
        .or_else(|| std::env::var("LARP_FPS_CAP").ok());
    let cap = parse_fps_cap(raw.as_deref());
    CONFIGURED_FPS_CAP.store(cap, Ordering::Relaxed);
    cap
}

/// Overrides the FPS cap at runtime (used by `--fps-cap` / `--preset`).
pub fn set_fps_cap(cap: u32) {
    let clamped = cap.clamp(0, 240);
    CONFIGURED_FPS_CAP.store(clamped, Ordering::Relaxed);
}

/// Records the title-requested frame interval (console slot 78).
pub fn set_title_interval_us(us: u32) {
    if us > 0 {
        TITLE_INTERVAL_US.store(us.clamp(1_000, 100_000), Ordering::Relaxed);
    }
}

/// Effective target frame interval for polling / pacing.
pub fn target_interval() -> Option<Duration> {
    let cap = fps_cap();
    if cap > 0 {
        Some(Duration::from_micros((1_000_000u64 + u64::from(cap) / 2) / u64::from(cap)))
    } else {
        None
    }
}

/// Effective origin poll tick interval (defaults to title interval or 60 Hz).
pub fn origin_interval() -> Duration {
    target_interval()
        .unwrap_or_else(|| Duration::from_micros(u64::from(TITLE_INTERVAL_US.load(Ordering::Relaxed))))
}

/// Current frame counter incremented at each `Present` / frame wait tick.
pub fn current_frame() -> u64 {
    CURRENT_FRAME.load(Ordering::Relaxed)
}

/// Converts a coarse wait duration into a relative negative 100 ns NT due time
/// and bounded timeout in milliseconds.
#[cfg(any(windows, test))]
fn timer_request(coarse: Duration) -> Option<(i64, u32)> {
    let ticks = i64::try_from(coarse.as_nanos().div_ceil(100)).ok()?;
    let timeout = u32::try_from(coarse.as_millis()).ok()?.checked_add(50)?;
    (ticks != 0 && timeout != u32::MAX).then_some((-ticks, timeout))
}

#[cfg(windows)]
mod waitable {
    use super::*;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::Foundation::{WAIT_FAILED, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Threading::{
        CreateWaitableTimerExW, SetWaitableTimer, WaitForSingleObject,
        CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, SYNCHRONIZATION_SYNCHRONIZE, TIMER_MODIFY_STATE,
    };

    thread_local! {
        static TIMER: Option<OwnedHandle> = open();
    }

    fn open() -> Option<OwnedHandle> {
        // SAFETY: unnamed auto-reset high-resolution waitable timer.
        let raw = unsafe {
            CreateWaitableTimerExW(
                std::ptr::null(),
                std::ptr::null(),
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_MODIFY_STATE | SYNCHRONIZATION_SYNCHRONIZE,
            )
        };
        if raw.is_null() {
            return None;
        }
        // SAFETY: uniquely owned handle closed on TLS teardown.
        Some(unsafe { OwnedHandle::from_raw_handle(raw) })
    }

    pub(super) fn sleep_until(wake: Instant) -> bool {
        let res = TIMER.try_with(|timer| {
            let Some(timer) = timer else {
                return WAIT_FAILED;
            };
            let coarse = wake.saturating_duration_since(Instant::now());
            if coarse.is_zero() {
                return WAIT_OBJECT_0;
            }
            let Some((due, timeout)) = timer_request(coarse) else {
                return WAIT_FAILED;
            };
            let handle = timer.as_raw_handle();
            // SAFETY: thread-private live handle; kernel reads `due` synchronously.
            unsafe {
                if SetWaitableTimer(handle, &due, 0, None, std::ptr::null(), 0) == 0 {
                    return WAIT_FAILED;
                }
                WaitForSingleObject(handle, timeout)
            }
        });
        matches!(res, Ok(WAIT_OBJECT_0))
    }
}

/// Sleeps until `deadline` using a per-thread high-resolution timer and a short
/// final spin loop for flat frame pacing.
pub fn sleep_until(deadline: Instant) {
    let now = Instant::now();
    if now >= deadline {
        return;
    }
    #[cfg(windows)]
    {
        let coarse_end = deadline.checked_sub(TIMER_MARGIN);
        let slept = coarse_end.is_some_and(|wake| wake > now && waitable::sleep_until(wake));
        if !slept {
            if let Some(rem) = deadline
                .checked_sub(SPIN_MARGIN)
                .and_then(|fb| fb.checked_duration_since(Instant::now()))
            {
                std::thread::sleep(rem);
            }
        }
    }
    #[cfg(not(windows))]
    {
        if let Some(fb) = deadline.checked_sub(SPIN_MARGIN) {
            if let Some(rem) = fb.checked_duration_since(now) {
                std::thread::sleep(rem);
            }
        }
    }
    while Instant::now() < deadline {
        std::hint::spin_loop();
    }
}

/// Flat frame pacer state (no catch-up credit after a late frame).
pub struct FrameClock {
    next_deadline: Option<Instant>,
    last_present: Option<Instant>,
}

impl Default for FrameClock {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameClock {
    pub const fn new() -> Self {
        Self {
            next_deadline: None,
            last_present: None,
        }
    }

    /// Waits to pace the current frame if an FPS cap is active, then records
    /// the frame-time delta into the global [`FrameStats`] ring.
    pub fn pace_and_record(&mut self, prep_us: u32, gpu_wait_us: u32) -> FrameStatsSnapshot {
        if let Some(interval) = target_interval() {
            let now = Instant::now();
            let target = match self.next_deadline {
                Some(prev) if prev + interval > now => {
                    // On schedule (or slight overshoot): advance cleanly on grid.
                    if prev > now {
                        sleep_until(prev);
                        prev + interval
                    } else {
                        // Slightly late: stay flat from now without catch-up burst.
                        now + interval
                    }
                }
                _ => now + interval,
            };
            self.next_deadline = Some(target);
        } else {
            self.next_deadline = None;
        }

        let now = Instant::now();
        let dt_us = self
            .last_present
            .map(|prev| {
                now.saturating_duration_since(prev)
                    .as_micros()
                    .min(u32::MAX as u128) as u32
            })
            .unwrap_or(0);
        self.last_present = Some(now);
        let frame = CURRENT_FRAME.fetch_add(1, Ordering::Relaxed) + 1;
        let mut stats = global_stats().lock().unwrap_or_else(|e| e.into_inner());
        if dt_us > 0 {
            stats.push(dt_us, prep_us, gpu_wait_us);
        }
        stats.snapshot(frame)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct FrameStatsSnapshot {
    pub frame: u64,
    pub samples: usize,
    pub avg_fps: f64,
    pub one_percent_low_fps: f64,
    pub median_ms: f64,
    pub p95_ms: f64,
    pub p99_ms: f64,
    pub avg_prep_ms: f64,
    pub avg_gpu_wait_ms: f64,
}

struct FrameStatsRing {
    frame_us: Box<[u32; SAMPLE_RING_CAP]>,
    prep_us: Box<[u32; SAMPLE_RING_CAP]>,
    gpu_wait_us: Box<[u32; SAMPLE_RING_CAP]>,
    cursor: usize,
    len: usize,
    total_frames: u64,
    total_us: u128,
}

impl FrameStatsRing {
    fn new() -> Self {
        Self {
            frame_us: vec![0u32; SAMPLE_RING_CAP]
                .into_boxed_slice()
                .try_into()
                .unwrap(),
            prep_us: vec![0u32; SAMPLE_RING_CAP]
                .into_boxed_slice()
                .try_into()
                .unwrap(),
            gpu_wait_us: vec![0u32; SAMPLE_RING_CAP]
                .into_boxed_slice()
                .try_into()
                .unwrap(),
            cursor: 0,
            len: 0,
            total_frames: 0,
            total_us: 0,
        }
    }

    fn push(&mut self, dt_us: u32, prep_us: u32, gpu_wait_us: u32) {
        self.frame_us[self.cursor] = dt_us;
        self.prep_us[self.cursor] = prep_us;
        self.gpu_wait_us[self.cursor] = gpu_wait_us;
        self.cursor = (self.cursor + 1) % SAMPLE_RING_CAP;
        if self.len < SAMPLE_RING_CAP {
            self.len += 1;
        }
        self.total_frames += 1;
        self.total_us += u128::from(dt_us);
    }

    fn snapshot(&self, frame: u64) -> FrameStatsSnapshot {
        if self.len == 0 {
            return FrameStatsSnapshot {
                frame,
                ..Default::default()
            };
        }
        let mut sorted: Vec<u32> = self.frame_us[..self.len].to_vec();
        sorted.sort_unstable();
        let idx = |pct: f64| -> usize {
            ((self.len - 1) as f64 * pct).round().clamp(0.0, (self.len - 1) as f64) as usize
        };
        let median_ms = sorted[idx(0.50)] as f64 / 1000.0;
        let p95_ms = sorted[idx(0.95)] as f64 / 1000.0;
        let p99_ms = sorted[idx(0.99)] as f64 / 1000.0;
        let tail_start = idx(0.99);
        let tail_slice = &sorted[tail_start..];
        let tail_mean_us = if tail_slice.is_empty() {
            sorted[self.len - 1] as f64
        } else {
            tail_slice.iter().map(|&v| v as f64).sum::<f64>() / tail_slice.len() as f64
        };
        let one_percent_low_fps = if tail_mean_us > 0.0 {
            1_000_000.0 / tail_mean_us
        } else {
            0.0
        };
        let avg_fps = if self.total_us > 0 {
            (self.total_frames as f64 * 1_000_000.0) / self.total_us as f64
        } else {
            0.0
        };
        let prep_sum: u64 = self.prep_us[..self.len].iter().map(|&v| u64::from(v)).sum();
        let avg_prep_ms = (prep_sum as f64 / self.len as f64) / 1000.0;
        let gpu_wait_sum: u64 = self.gpu_wait_us[..self.len]
            .iter()
            .map(|&v| u64::from(v))
            .sum();
        let avg_gpu_wait_ms = (gpu_wait_sum as f64 / self.len as f64) / 1000.0;
        FrameStatsSnapshot {
            frame,
            samples: self.len,
            avg_fps,
            one_percent_low_fps,
            median_ms,
            p95_ms,
            p99_ms,
            avg_prep_ms,
            avg_gpu_wait_ms,
        }
    }
}

fn global_stats() -> &'static Mutex<FrameStatsRing> {
    static STATS: OnceLock<Mutex<FrameStatsRing>> = OnceLock::new();
    STATS.get_or_init(|| Mutex::new(FrameStatsRing::new()))
}

fn global_clock() -> &'static Mutex<FrameClock> {
    static CLOCK: OnceLock<Mutex<FrameClock>> = OnceLock::new();
    CLOCK.get_or_init(|| Mutex::new(FrameClock::new()))
}

/// Paces the current `Present` call according to `ATOLE_FPS_CAP` and updates
/// the rolling frame-time statistics.
pub fn on_present(prep_us: u32, gpu_wait_us: u32) -> FrameStatsSnapshot {
    let mut clock = global_clock().lock().unwrap_or_else(|e| e.into_inner());
    clock.pace_and_record(prep_us, gpu_wait_us)
}

/// Reads the latest frame-time statistics without advancing the clock.
pub fn snapshot() -> FrameStatsSnapshot {
    let stats = global_stats().lock().unwrap_or_else(|e| e.into_inner());
    stats.snapshot(current_frame())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fps_cap_parser_handles_valid_and_off_values() {
        assert_eq!(parse_fps_cap(None), 0);
        assert_eq!(parse_fps_cap(Some("")), 0);
        assert_eq!(parse_fps_cap(Some("0")), 0);
        assert_eq!(parse_fps_cap(Some("off")), 0);
        assert_eq!(parse_fps_cap(Some("30")), 30);
        assert_eq!(parse_fps_cap(Some("60")), 60);
        assert_eq!(parse_fps_cap(Some("999")), 240);
    }

    #[test]
    fn timer_request_bounds_and_stats_percentiles() {
        let (due, timeout) = timer_request(Duration::from_millis(16)).unwrap();
        assert!(due < 0);
        assert!(timeout >= 66);

        let mut ring = FrameStatsRing::new();
        for i in 1..=100u32 {
            ring.push(i * 1000, 500, 250);
        }
        let s = ring.snapshot(100);
        assert_eq!(s.samples, 100);
        assert!(s.median_ms >= 50.0 && s.median_ms <= 51.0);
        assert!(s.p95_ms >= 95.0 && s.p95_ms <= 96.0);
        assert!(s.p99_ms >= 99.0);
        assert!((s.avg_prep_ms - 0.5).abs() < 0.01);
        assert!((s.avg_gpu_wait_ms - 0.25).abs() < 0.01);
        assert!(s.one_percent_low_fps > 0.0 && s.one_percent_low_fps < s.avg_fps);
    }

    #[test]
    fn flat_frame_clock_paces_30_fps_without_burst() {
        let mut clock = FrameClock::new();
        set_fps_cap(60);
        let t0 = Instant::now();
        for _ in 0..4 {
            clock.pace_and_record(100, 0);
        }
        let elapsed = t0.elapsed();
        set_fps_cap(0);
        // 3 intervals at 60 Hz ≈ 50 ms (allow generous CI slack).
        assert!(
            elapsed >= Duration::from_millis(35),
            "expected flat pacing delay, got {elapsed:?}"
        );
    }
}
