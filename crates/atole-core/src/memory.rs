//! 32 GB UMA memory safety, WriteWatch + read-only fault tracking.
//!
//! Hardware envelope: Ryzen 7 7730U / Radeon Vega 8 (GCN 5, no hardware DXR)
//! with 32 GiB unified memory. The runtime must stay below a conservative
//! commit ceiling, never let the title's pagefile commitment approach system
//! exhaustion, and still be able to detect writes into host-mapped title
//! memory:
//!
//! - [`MemoryWatchdog`] enforces the UMA budget with three tiers
//!   (Ok / TrimCaches / AbortClean) and tracks hard commit-headroom bounds.
//! - [`pagefile_info`] queries physical/commit totals through Win32 so the
//!   launcher can verify the recommended >= 24 GiB pagefile.
//! - [`WriteWatchRegion`] wraps `VirtualAlloc(MEM_WRITE_WATCH)` plus
//!   `GetWriteWatch`/`ResetWriteWatch` for regular virtual allocations.
//! - [`ReadOnlyWatch`] covers physical-page views that cannot be
//!   write-watched: pages are mapped read-only and a vectored exception
//!   handler notes the first write to each 64 KiB page, restores write access
//!   and lets the faulting instruction retry.
//!
//! Everything here is synthetic and free of title-specific paths or data.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::mem::size_of;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use atole_amd_fallback::{evaluate_memory_pressure, WatchdogStatus};
use windows_sys::Win32::Foundation::{GetLastError, EXCEPTION_ACCESS_VIOLATION};
use windows_sys::Win32::System::Diagnostics::Debug::{
    RemoveVectoredExceptionHandler, EXCEPTION_CONTINUE_EXECUTION, EXCEPTION_CONTINUE_SEARCH,
    EXCEPTION_RECORD,
};
use windows_sys::Win32::System::Memory::{
    GetWriteWatch, ResetWriteWatch, VirtualAlloc, VirtualFree, VirtualProtect, VirtualQuery,
    MEMORY_BASIC_INFORMATION, MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_EXECUTE_READWRITE,
    PAGE_EXECUTE_WRITECOPY, PAGE_PROTECTION_FLAGS, PAGE_READONLY, PAGE_READWRITE, PAGE_WRITECOPY,
};
use windows_sys::Win32::System::ProcessStatus::{
    K32GetPerformanceInfo, K32GetProcessMemoryInfo, PERFORMANCE_INFORMATION,
    PROCESS_MEMORY_COUNTERS,
};
use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

use crate::logging;

// `windows-sys` gates `AddVectoredExceptionHandler` and `EXCEPTION_POINTERS`
// behind its `Win32_System_Kernel` feature, which this crate does not enable.
// Declare the minimal ABI-compatible surface locally instead of adding a
// dependency feature.
#[repr(C)]
struct VectoredExceptionPointers {
    exception_record: *mut EXCEPTION_RECORD,
    context_record: *mut core::ffi::c_void,
}

type VectoredExceptionHandler =
    Option<unsafe extern "system" fn(*mut VectoredExceptionPointers) -> i32>;

#[link(name = "kernel32")]
// SAFETY: the signature matches the documented kernel32 export
// `AddVectoredExceptionHandler(ULONG, PVECTORED_EXCEPTION_HANDLER) -> PVOID`.
unsafe extern "system" {
    #[link_name = "AddVectoredExceptionHandler"]
    fn add_vectored_exception_handler(
        first: u32,
        handler: VectoredExceptionHandler,
    ) -> *mut core::ffi::c_void;
}

/// Default conservative UMA allocation ceiling: 28 GiB of the 32 GiB machine.
pub const DEFAULT_UMA_LIMIT_MIB: u64 = 28_672;
/// Sanity cap on total outstanding reserve-only virtual reservations (256 GiB).
/// Virtual reservations do not consume commit charge or physical UMA, so they
/// are tracked against this cap rather than the UMA commit watchdog limit.
pub const VIRTUAL_RESERVE_CAP_MIB: u64 = 256 * 1024;
/// Percentage of the limit at which the watchdog asks for cache trimming.
pub const UMA_WARNING_PERCENT: u64 = 85;
/// Pagefile the title is expected to have available for 32 GB UMA laptops.
pub const RECOMMENDED_PAGEFILE_MIB: u64 = 24 * 1024;
/// Kernel write-watch / small-page granularity.
pub const PAGE_4K: usize = 4096;
/// Physical-page view tracking granularity (the kernel folds 4 KiB pages).
pub const PAGE_64K: usize = 64 << 10;
/// `MEM_WRITE_WATCH` allocation flag (`VirtualAlloc`).
pub const MEM_WRITE_WATCH: u32 = 0x20_0000;
/// `GetWriteWatch` flag: reset the dirty state after reporting.
pub const WRITE_WATCH_FLAG_RESET: u32 = 1;

const MIB: u64 = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MemoryError {
    Unsupported(String),
    Win32 { call: &'static str, code: u32 },
}

impl fmt::Display for MemoryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported(msg) => write!(f, "{msg}"),
            Self::Win32 { call, code } => write!(f, "{call} failed (win32 error {code})"),
        }
    }
}

impl std::error::Error for MemoryError {}

fn last_error() -> u32 {
    // SAFETY: GetLastError has no preconditions and only reads thread-local state.
    unsafe { GetLastError() }
}

// ---------------------------------------------------------------------------
// Memory watchdog
// ---------------------------------------------------------------------------

/// Action the watchdog recommends for an allocation request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryDecision {
    /// Allocation fits below the warning threshold and commit headroom.
    Ok,
    /// Allocation is in the warning band: trim caches before proceeding.
    TrimCaches,
    /// Allocation must be refused so the pagefile/Windows stays healthy.
    AbortClean,
}

/// Counters accumulated by a [`MemoryWatchdog`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MemoryStats {
    pub high_water_mb: u64,
    pub trim_requests: u64,
    pub abort_count: u64,
    pub allocations_seen: u64,
    /// Currently tracked virtual reservation MiB (e.g. UMA reserve-only
    /// placeholders such as `D3D12ConfigureVirtualMemoryX` regions).
    pub reserved_mb: u64,
}

/// Tiered UMA memory watchdog.
#[derive(Debug, Clone)]
pub struct MemoryWatchdog {
    limit_mb: u64,
    high_water_mb: u64,
    trim_requests: u64,
    abort_count: u64,
    allocations_seen: u64,
    reserved_mb: u64,
}

impl MemoryWatchdog {
    /// Creates a watchdog for `limit_mb` MiB. Zero selects [`DEFAULT_UMA_LIMIT_MIB`];
    /// any nonzero limit is clamped to at least 1 MiB.
    pub fn new(limit_mb: u64) -> Self {
        let limit_mb = if limit_mb == 0 {
            DEFAULT_UMA_LIMIT_MIB
        } else {
            limit_mb.max(1)
        };
        Self {
            limit_mb,
            high_water_mb: 0,
            trim_requests: 0,
            abort_count: 0,
            allocations_seen: 0,
            reserved_mb: 0,
        }
    }

    pub fn limit_mb(&self) -> u64 {
        self.limit_mb
    }

    /// Updates the UMA ceiling in MiB (zero selects [`DEFAULT_UMA_LIMIT_MIB`];
    /// any nonzero value is clamped to at least 1 MiB).
    pub fn set_limit_mb(&mut self, limit_mb: u64) {
        self.limit_mb = if limit_mb == 0 {
            DEFAULT_UMA_LIMIT_MIB
        } else {
            limit_mb.max(1)
        };
    }

    pub fn evaluate(&self, used_mb: u64) -> WatchdogStatus {
        evaluate_memory_pressure(used_mb, self.limit_mb)
    }

    /// Evaluates a prospective allocation of `requested_mb` against the current
    /// `used_mb` and the process's remaining `commit_headroom_mb`.
    ///
    /// A request that does not fit in commit headroom is always aborted, even
    /// if the UMA limit itself would still allow it: the pagefile and Windows
    /// must never be threatened by a title allocation.
    pub fn check_allocation(
        &mut self,
        used_mb: u64,
        requested_mb: u64,
        commit_headroom_mb: u64,
    ) -> MemoryDecision {
        self.allocations_seen = self.allocations_seen.saturating_add(1);
        let projected = used_mb.saturating_add(requested_mb);
        self.high_water_mb = self.high_water_mb.max(used_mb).max(projected);

        if requested_mb > commit_headroom_mb {
            self.abort_count = self.abort_count.saturating_add(1);
            return MemoryDecision::AbortClean;
        }

        match self.evaluate(projected) {
            WatchdogStatus::Normal => MemoryDecision::Ok,
            WatchdogStatus::WarningTrimCaches => {
                self.trim_requests = self.trim_requests.saturating_add(1);
                MemoryDecision::TrimCaches
            }
            WatchdogStatus::CriticalAbortAlloc => {
                self.abort_count = self.abort_count.saturating_add(1);
                MemoryDecision::AbortClean
            }
        }
    }

    /// Evaluates a virtual reservation of `requested_mb` against the
    /// [`VIRTUAL_RESERVE_CAP_MIB`] sanity cap only.
    ///
    /// Reserve-only placeholders (for example 24 GiB virtual mappings created
    /// by `D3D12ConfigureVirtualMemoryX` or `XMemVirtualAlloc` with
    /// `MEM_RESERVE` before pages are committed) do not consume commit charge
    /// or physical UMA, so they are intentionally not gated by the UMA limit.
    /// Accepted reservations accumulate in `reserved_mb`; reservations that
    /// would exceed the cap do not grow it and count as an abort.
    pub fn check_reservation(&mut self, requested_mb: u64) -> MemoryDecision {
        let projected = self.reserved_mb.saturating_add(requested_mb);
        if projected <= VIRTUAL_RESERVE_CAP_MIB {
            self.reserved_mb = projected;
            MemoryDecision::Ok
        } else {
            self.abort_count = self.abort_count.saturating_add(1);
            MemoryDecision::AbortClean
        }
    }

    /// Releases virtual reservation MiB previously tracked by
    /// [`Self::check_reservation`], saturating at zero.
    pub fn release_reservation(&mut self, reserved_mb: u64) {
        self.reserved_mb = self.reserved_mb.saturating_sub(reserved_mb);
    }

    pub fn reserved_mb(&self) -> u64 {
        self.reserved_mb
    }

    pub fn stats(&self) -> MemoryStats {
        MemoryStats {
            high_water_mb: self.high_water_mb,
            trim_requests: self.trim_requests,
            abort_count: self.abort_count,
            allocations_seen: self.allocations_seen,
            reserved_mb: self.reserved_mb,
        }
    }

    pub fn high_water_mb(&self) -> u64 {
        self.high_water_mb
    }

    pub fn trim_requests(&self) -> u64 {
        self.trim_requests
    }

    pub fn abort_count(&self) -> u64 {
        self.abort_count
    }

    pub fn allocations_seen(&self) -> u64 {
        self.allocations_seen
    }
}

static GLOBAL_WATCHDOG: OnceLock<Mutex<MemoryWatchdog>> = OnceLock::new();
static FALLBACK_USED_MB: AtomicU64 = AtomicU64::new(0);
static WATCHDOG_LOG_EPOCH: OnceLock<Instant> = OnceLock::new();
static TRIM_LOG_LAST_MS: AtomicU64 = AtomicU64::new(0);
static TRIM_LOG_SUPPRESSED: AtomicU64 = AtomicU64::new(0);
const TRIM_LOG_INTERVAL_MS: u64 = 5_000;
const OS_SNAPSHOT_TTL: Duration = Duration::from_millis(100);
const OS_SNAPSHOT_REFRESH_BYTES: u64 = 32 * 1024 * 1024;
static GLOBAL_WATCHDOG_LIMIT_MB: AtomicU64 = AtomicU64::new(DEFAULT_UMA_LIMIT_MIB);

#[derive(Clone, Copy, Debug)]
struct WatchdogOsSnapshot {
    sampled_at: Instant,
    used_mb: u64,
    headroom_mb: u64,
    delta_bytes: u64,
}

static WATCHDOG_OS_CACHE: Mutex<Option<WatchdogOsSnapshot>> = Mutex::new(None);

fn try_cached_os_snapshot(
    cache: &mut Option<WatchdogOsSnapshot>,
    now: Instant,
    bytes: usize,
    requested_mb: u64,
    limit_mb: u64,
) -> Option<(u64, u64)> {
    let entry = cache.as_mut()?;
    if now.saturating_duration_since(entry.sampled_at) >= OS_SNAPSHOT_TTL {
        return None;
    }
    let next_delta = entry.delta_bytes.checked_add(bytes as u64)?;
    if next_delta >= OS_SNAPSHOT_REFRESH_BYTES {
        return None;
    }
    let delta_mb = next_delta.div_ceil(MIB);
    let est_used = entry.used_mb.saturating_add(delta_mb);
    let est_headroom = entry.headroom_mb.saturating_sub(delta_mb);
    if requested_mb > est_headroom
        || evaluate_memory_pressure(est_used.saturating_add(requested_mb), limit_mb)
            != WatchdogStatus::Normal
    {
        return None;
    }
    entry.delta_bytes = next_delta;
    Some((est_used, est_headroom))
}

#[cfg(test)]
fn sample_or_refresh_os_snapshot(
    cache: &mut Option<WatchdogOsSnapshot>,
    now: Instant,
    bytes: usize,
    requested_mb: u64,
    limit_mb: u64,
    refresh: impl FnOnce() -> Option<(u64, u64)>,
) -> Option<(u64, u64)> {
    if let Some(hit) = try_cached_os_snapshot(cache, now, bytes, requested_mb, limit_mb) {
        return Some(hit);
    }
    let (used_mb, headroom_mb) = refresh()?;
    *cache = Some(WatchdogOsSnapshot {
        sampled_at: now,
        used_mb,
        headroom_mb,
        delta_bytes: bytes as u64,
    });
    Some((used_mb, headroom_mb))
}

fn select_watchdog_used_mb(
    process_mb: Option<u64>,
    system_mb: Option<u64>,
    fallback: impl FnOnce() -> u64,
) -> u64 {
    process_mb.or(system_mb).unwrap_or_else(fallback)
}

fn should_emit_throttled_trim(
    now_ms: u64,
    last_ms: &AtomicU64,
    suppressed: &AtomicU64,
    interval_ms: u64,
) -> Option<u64> {
    let now_token = now_ms.saturating_add(1);
    loop {
        let prev = last_ms.load(Ordering::Relaxed);
        if prev != 0 && now_token.saturating_sub(prev) < interval_ms {
            suppressed.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        if last_ms
            .compare_exchange(prev, now_token, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
        {
            return Some(suppressed.swap(0, Ordering::AcqRel));
        }
    }
}

#[cfg(test)]
static TEST_WATCHDOG_OVERRIDE_ACTIVE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
#[cfg(test)]
static TEST_WATCHDOG_OVERRIDE_USED_MB: AtomicU64 = AtomicU64::new(0);
#[cfg(test)]
static TEST_WATCHDOG_OVERRIDE_HEADROOM_MB: AtomicU64 = AtomicU64::new(0);
#[cfg(test)]
static TEST_WATCHDOG_OVERRIDE_RESERVE_CAP_MB: AtomicU64 = AtomicU64::new(u64::MAX);

/// Test-only scope that replaces the OS commit accounting and reservation cap
/// used by the global watchdog. Callers must serialize with
/// `crate::hle::test_support::lock_globals()`.
#[cfg(test)]
pub(crate) struct TestWatchdogOverride {
    _private: (),
}

#[cfg(test)]
impl Drop for TestWatchdogOverride {
    fn drop(&mut self) {
        TEST_WATCHDOG_OVERRIDE_ACTIVE.store(false, Ordering::Release);
    }
}

/// Overrides the global watchdog limits for tests. `headroom_mb` is the
/// commit headroom for allocations, `used_mb` the simulated commit usage and
/// `reserve_cap_mb` the maximum single reservation request.
#[cfg(test)]
pub(crate) fn override_global_watchdog_for_test(
    used_mb: u64,
    headroom_mb: u64,
    reserve_cap_mb: u64,
) -> TestWatchdogOverride {
    TEST_WATCHDOG_OVERRIDE_USED_MB.store(used_mb, Ordering::Relaxed);
    TEST_WATCHDOG_OVERRIDE_HEADROOM_MB.store(headroom_mb, Ordering::Relaxed);
    TEST_WATCHDOG_OVERRIDE_RESERVE_CAP_MB.store(reserve_cap_mb, Ordering::Relaxed);
    TEST_WATCHDOG_OVERRIDE_ACTIVE.store(true, Ordering::Release);
    TestWatchdogOverride { _private: () }
}

/// Test-only shorthand that denies every positive allocation and reservation.
#[cfg(test)]
pub(crate) fn deny_global_watchdog_for_test() -> TestWatchdogOverride {
    override_global_watchdog_for_test(0, 0, 0)
}

fn process_commit_mb() -> Option<u64> {
    let mut counters = PROCESS_MEMORY_COUNTERS {
        cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        ..Default::default()
    };
    // SAFETY: GetCurrentProcess takes no pointers and returns our process
    // pseudo-handle; the query writes into the correctly sized structure owned
    // by this frame.
    let ok = unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, counters.cb) };
    (ok != 0).then_some(counters.PagefileUsage as u64 / (1024 * 1024))
}

/// Applies a watchdog decision to a resource request, logging the trim/abort
/// boundaries with the fields expected by the runtime diagnostics. Returns
/// `true` when the request may proceed.
pub(crate) fn apply_watchdog_decision(
    decision: MemoryDecision,
    bytes: usize,
    site: &'static str,
    kind: u32,
) -> bool {
    match decision {
        MemoryDecision::Ok => true,
        MemoryDecision::TrimCaches => {
            let now_ms = WATCHDOG_LOG_EPOCH
                .get_or_init(Instant::now)
                .elapsed()
                .as_millis() as u64;
            if let Some(suppressed) = should_emit_throttled_trim(
                now_ms,
                &TRIM_LOG_LAST_MS,
                &TRIM_LOG_SUPPRESSED,
                TRIM_LOG_INTERVAL_MS,
            ) {
                let pf = pagefile_info().ok();
                logging::warn(format_args!(
                    "stage=boundary name=memory_watchdog_trim boundary=memory_watchdog_trim bytes={bytes} site={site} kind={kind:#x} commit_used_mb={:?} headroom_mb={:?} limit_mb={:?} process_commit_mb={:?} suppressed={suppressed}",
                    pf.map(|p| p.commit_used_mb),
                    pf.map(|p| p.commit_headroom_mb),
                    pf.map(|p| p.commit_limit_mb),
                    process_commit_mb()
                ));
            }
            true
        }
        MemoryDecision::AbortClean => {
            let pf = pagefile_info().ok();
            logging::warn(format_args!(
                "stage=boundary name=memory_watchdog_abort boundary=memory_watchdog_abort bytes={bytes} site={site} kind={kind:#x} commit_used_mb={:?} headroom_mb={:?} limit_mb={:?} process_commit_mb={:?}",
                pf.map(|p| p.commit_used_mb),
                pf.map(|p| p.commit_headroom_mb),
                pf.map(|p| p.commit_limit_mb),
                process_commit_mb()
            ));
            false
        }
    }
}

/// Shared explicit commit admission against the global UMA watchdog.
pub(crate) fn admit_global_allocation(bytes: usize, site: &'static str) -> bool {
    admit_global_allocation_with_kind(bytes, site, 0)
}

pub(crate) fn admit_global_allocation_with_kind(
    bytes: usize,
    site: &'static str,
    kind: u32,
) -> bool {
    let decision = check_global_allocation(bytes, None);
    apply_watchdog_decision(decision, bytes, site, kind)
}

/// Shared explicit reservation admission against the global virtual reserve cap.
pub(crate) fn admit_global_reservation_with_kind(
    bytes: usize,
    site: &'static str,
    kind: u32,
) -> bool {
    let decision = check_global_reservation(bytes);
    apply_watchdog_decision(decision, bytes, site, kind)
}

/// Computes the UMA memory-watchdog ceiling from the OS-visible usable RAM
/// (`GlobalMemoryStatusEx` / `PhysicalTotal`) and the DXGI `LOCAL` video
/// memory budget.
///
/// On an APU with dedicated VRAM carved out (e.g. 8 GiB `LOCAL` on a 32 GiB
/// system, leaving ~23.9 GiB visible RAM), using usable RAM alone understates
/// total memory and causes false trims/aborts. Combining both pools and taking
/// 88% yields a safe ceiling aligned with the real hardware budget while
/// scaling down cleanly on smaller machines.
pub fn compute_uma_watchdog_limit_mib(
    usable_ram_mb: u64,
    dxgi_local_budget_mb: u64,
    pagefile_mb: u64,
) -> u64 {
    if usable_ram_mb == 0 {
        return DEFAULT_UMA_LIMIT_MIB;
    }
    let total_mb = usable_ram_mb.saturating_add(dxgi_local_budget_mb);
    let scaled = total_mb.saturating_mul(88) / 100;
    // UMA titles (plus the emulation caches) legitimately commit beyond the
    // combined usable-RAM + DXGI-LOCAL budget and rely on the required pagefile
    // for the overflow (see AGENTS.md: ~32 GB commits on the 32 GB UMA host).
    // Credit up to a quarter of the combined pool from half of the configured
    // pagefile, keeping the ceiling bounded and below the OS commit limit.
    let pagefile_credit = (pagefile_mb / 2).min(total_mb / 4);
    let limit = scaled.saturating_add(pagefile_credit);
    if total_mb >= 4_096 {
        limit.max(4_096)
    } else {
        limit.max(1)
    }
}

/// Configures the process-wide UMA watchdog using the OS-reported usable RAM
/// plus the DXGI `LOCAL` VRAM budget. Returns the applied limit in MiB.
pub fn configure_global_watchdog_for_uma(dxgi_local_budget_mb: u64) -> u64 {
    let info = pagefile_info().ok();
    let usable_ram_mb = info.map(|p| p.physical_total_mb).unwrap_or(0);
    let pagefile_mb = info.map(|p| p.pagefile_total_mb).unwrap_or(0);
    let limit_mb = compute_uma_watchdog_limit_mib(usable_ram_mb, dxgi_local_budget_mb, pagefile_mb);
    let mut watchdog = global_watchdog()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    watchdog.set_limit_mb(limit_mb);
    GLOBAL_WATCHDOG_LIMIT_MB.store(limit_mb, Ordering::Relaxed);
    drop(watchdog);
    logging::info(format_args!(
        "stage=memory_watchdog_configured usable_ram_mb={usable_ram_mb} dxgi_local_budget_mb={dxgi_local_budget_mb} limit_mb={limit_mb}"
    ));
    limit_mb
}

/// Process-wide UMA watchdog used by the host runtime.
pub fn global_watchdog() -> &'static Mutex<MemoryWatchdog> {
    GLOBAL_WATCHDOG.get_or_init(|| Mutex::new(MemoryWatchdog::new(DEFAULT_UMA_LIMIT_MIB)))
}

fn bytes_to_mib_ceil(bytes: usize) -> u64 {
    let bytes = bytes as u64;
    bytes.div_ceil(MIB)
}

/// Checks an allocation of `bytes` against the global watchdog.
///
/// When `commit_headroom_mb` is `None`, the current system commit headroom is
/// queried best-effort from [`pagefile_info`] so Windows/pagefile exhaustion
/// is still guarded by `requested_mb > commit_headroom_mb`. Against the
/// process UMA ceiling, process commit (`K32GetProcessMemoryInfo`) is
/// preferred over system-wide commit, falling back to system commit or a
/// monotonic accumulation of requested MiB if unavailable.
pub fn check_global_allocation(
    bytes: usize,
    commit_headroom_mb: Option<u64>,
) -> MemoryDecision {
    let requested_mb = bytes_to_mib_ceil(bytes);
    #[cfg(test)]
    let override_values = TEST_WATCHDOG_OVERRIDE_ACTIVE
        .load(Ordering::Acquire)
        .then(|| {
            (
                TEST_WATCHDOG_OVERRIDE_USED_MB.load(Ordering::Relaxed),
                TEST_WATCHDOG_OVERRIDE_HEADROOM_MB.load(Ordering::Relaxed),
            )
        });
    #[cfg(not(test))]
    let override_values: Option<(u64, u64)> = None;
    let (used_mb, headroom_mb) = match override_values {
        Some((used_mb, headroom)) => (used_mb, commit_headroom_mb.unwrap_or(headroom)),
        None => {
            let now = Instant::now();
            let limit_mb = GLOBAL_WATCHDOG_LIMIT_MB.load(Ordering::Relaxed);
            let cached = {
                let mut cache = WATCHDOG_OS_CACHE
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                try_cached_os_snapshot(&mut cache, now, bytes, requested_mb, limit_mb)
            };
            let sampled = match cached {
                Some(hit) => Some(hit),
                None => {
                    let fresh = pagefile_info().ok().map(|info| {
                        let used = select_watchdog_used_mb(
                            process_commit_mb(),
                            Some(info.commit_used_mb),
                            || 0,
                        );
                        (used, info.commit_headroom_mb)
                    });
                    if let Some((used_mb, headroom_mb)) = fresh {
                        let mut cache = WATCHDOG_OS_CACHE
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        *cache = Some(WatchdogOsSnapshot {
                            sampled_at: now,
                            used_mb,
                            headroom_mb,
                            delta_bytes: bytes as u64,
                        });
                    }
                    fresh
                }
            };
            let headroom = commit_headroom_mb
                .or_else(|| sampled.map(|(_, headroom)| headroom))
                .unwrap_or(u64::MAX);
            let used = match sampled {
                Some((used_mb, _)) => used_mb,
                None => FALLBACK_USED_MB.fetch_add(requested_mb, Ordering::Relaxed),
            };
            (used, headroom)
        }
    };
    let mut watchdog = global_watchdog()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    watchdog.check_allocation(used_mb, requested_mb, headroom_mb)
}

/// Checks a virtual reservation of `bytes` against the global UMA watchdog
/// limit only (no commit-headroom comparison).
pub fn check_global_reservation(bytes: usize) -> MemoryDecision {
    let requested_mb = bytes_to_mib_ceil(bytes);
    let mut watchdog = global_watchdog()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    #[cfg(test)]
    if TEST_WATCHDOG_OVERRIDE_ACTIVE.load(Ordering::Acquire) {
        let cap = TEST_WATCHDOG_OVERRIDE_RESERVE_CAP_MB.load(Ordering::Relaxed);
        if requested_mb > cap {
            watchdog.abort_count = watchdog.abort_count.saturating_add(1);
            return MemoryDecision::AbortClean;
        }
        return watchdog.check_reservation(requested_mb);
    }
    watchdog.check_reservation(requested_mb)
}

/// Releases a virtual reservation of `bytes` previously accepted by
/// [`check_global_reservation`] or [`MemoryWatchdog::check_reservation`].
pub fn release_global_reservation(bytes: usize) {
    let reserved_mb = bytes_to_mib_ceil(bytes);
    let mut watchdog = global_watchdog()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    watchdog.release_reservation(reserved_mb);
}

// ---------------------------------------------------------------------------
// Pagefile / commit accounting
// ---------------------------------------------------------------------------

/// Snapshot of system physical memory, commit and pagefile sizing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PagefileInfo {
    pub physical_total_mb: u64,
    pub commit_limit_mb: u64,
    pub commit_used_mb: u64,
    pub commit_headroom_mb: u64,
    pub pagefile_total_mb: u64,
    pub recommended_pagefile_mb: u64,
    pub meets_recommended: bool,
}

fn pages_to_bytes_ceil(pages: usize, page_size: u64) -> u64 {
    let bytes = (pages as u128).saturating_mul(page_size as u128);
    bytes.min(u64::MAX as u128) as u64
}

/// Queries physical total, system commit limit/usage, and the approximate
/// pagefile total through Win32.
///
/// `GlobalMemoryStatusEx` supplies the byte totals and `K32GetPerformanceInfo`
/// can refine them from page counts when it reports a nonzero page size. All
/// values are in MiB and derived without trusting a zero page size.
pub fn pagefile_info() -> Result<PagefileInfo, MemoryError> {
    let mut mem = MEMORYSTATUSEX {
        dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    // SAFETY: `mem` is a valid, correctly sized MEMORYSTATUSEX owned by this frame.
    let ok = unsafe { GlobalMemoryStatusEx(&mut mem) };
    if ok == 0 {
        return Err(MemoryError::Win32 {
            call: "GlobalMemoryStatusEx",
            code: last_error(),
        });
    }

    let mut perf = PERFORMANCE_INFORMATION {
        cb: std::mem::size_of::<PERFORMANCE_INFORMATION>() as u32,
        ..Default::default()
    };
    // SAFETY: `perf` is a valid PERFORMANCE_INFORMATION with `cb` set to its size.
    let perf_ok = unsafe {
        K32GetPerformanceInfo(
            &mut perf,
            std::mem::size_of::<PERFORMANCE_INFORMATION>() as u32,
        )
    } != 0;
    let page_size = if perf_ok {
        perf.PageSize as u64
    } else {
        0
    };

    let (physical_total_mb, commit_limit_mb, commit_used_mb) = if perf_ok && page_size > 0 {
        let physical_bytes = pages_to_bytes_ceil(perf.PhysicalTotal, page_size);
        let limit_bytes = pages_to_bytes_ceil(perf.CommitLimit, page_size);
        let used_bytes = pages_to_bytes_ceil(perf.CommitTotal, page_size);
        let physical_mb = physical_bytes / MIB;
        let limit_mb = limit_bytes / MIB;
        let used_mb = used_bytes.div_ceil(MIB);
        if physical_mb > 0 && limit_mb > 0 {
            (physical_mb, limit_mb, used_mb)
        } else {
            let used = mem
                .ullTotalPageFile
                .saturating_sub(mem.ullAvailPageFile)
                .div_ceil(MIB);
            (mem.ullTotalPhys / MIB, mem.ullTotalPageFile / MIB, used)
        }
    } else {
        let used = mem
            .ullTotalPageFile
            .saturating_sub(mem.ullAvailPageFile)
            .div_ceil(MIB);
        (mem.ullTotalPhys / MIB, mem.ullTotalPageFile / MIB, used)
    };

    let commit_headroom_mb = commit_limit_mb.saturating_sub(commit_used_mb);
    let pagefile_total_mb = commit_limit_mb.saturating_sub(physical_total_mb);
    Ok(PagefileInfo {
        physical_total_mb,
        commit_limit_mb,
        commit_used_mb,
        commit_headroom_mb,
        pagefile_total_mb,
        recommended_pagefile_mb: RECOMMENDED_PAGEFILE_MIB,
        meets_recommended: pagefile_total_mb >= RECOMMENDED_PAGEFILE_MIB,
    })
}

// ---------------------------------------------------------------------------
// WriteWatch regions
// ---------------------------------------------------------------------------

/// A `VirtualAlloc` region created with `MEM_WRITE_WATCH` so the kernel tracks
/// which 4 KiB pages were written since allocation or the last reset.
#[derive(Debug)]
pub struct WriteWatchRegion {
    base: *mut u8,
    len: usize,
}

// SAFETY: the region owns a unique VirtualAlloc allocation; moving the handle
// between threads keeps the allocation address valid.
unsafe impl Send for WriteWatchRegion {}

// SAFETY: shared operations either query kernel write-watch state or reset it;
// callers synchronize higher-level access to the underlying memory.
unsafe impl Sync for WriteWatchRegion {}

impl WriteWatchRegion {
    /// Allocates at least `size` bytes (rounded up to 4 KiB) with write
    /// watching enabled. A zero size is rejected.
    pub fn allocate(size: usize) -> Result<Self, MemoryError> {
        if size == 0 {
            return Err(MemoryError::Unsupported(
                "cannot allocate an empty write-watch region".to_owned(),
            ));
        }
        let len = size
            .checked_add(PAGE_4K - 1)
            .map(|rounded| rounded & !(PAGE_4K - 1))
            .ok_or_else(|| {
                MemoryError::Unsupported("write-watch region size overflows".to_owned())
            })?;
        // SAFETY: VirtualAlloc with a null address asks the OS for a new
        // allocation; flags request committed, reserved, write-watched RW memory.
        let base = unsafe {
            VirtualAlloc(
                std::ptr::null(),
                len,
                MEM_COMMIT | MEM_RESERVE | MEM_WRITE_WATCH,
                PAGE_READWRITE,
            )
        };
        if base.is_null() {
            return Err(MemoryError::Win32 {
                call: "VirtualAlloc",
                code: last_error(),
            });
        }
        Ok(Self {
            base: base.cast(),
            len,
        })
    }

    pub fn base_address(&self) -> *mut u8 {
        self.base
    }

    pub fn base_usize(&self) -> usize {
        self.base as usize
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Returns the dirty page indices relative to the region base (4 KiB page
    /// units on Windows), sorted ascending. Does not reset the watch state.
    ///
    /// Windows returns success and silently truncates to the supplied entry
    /// capacity instead of reporting `ERROR_MORE_DATA`, so the buffer grows
    /// geometrically until fewer entries than capacity are returned, which
    /// guarantees every dirty page was captured.
    pub fn dirty_pages(&self) -> Result<Vec<u64>, MemoryError> {
        let max_entries = self.len.div_ceil(PAGE_4K).max(1);
        let mut capacity = 1usize;
        let mut addresses: Vec<*mut core::ffi::c_void> = Vec::new();
        let mut granularity: u32 = 0;
        loop {
            if addresses.len() != capacity {
                addresses.resize(capacity, std::ptr::null_mut());
            }
            let mut count = capacity;
            // SAFETY: `addresses` has room for `capacity` pointers, the region
            // is live and owned by this object, and all out-params are valid.
            let result = unsafe {
                GetWriteWatch(
                    0,
                    self.base.cast(),
                    self.len,
                    addresses.as_mut_ptr(),
                    &mut count,
                    &mut granularity,
                )
            };
            if result != 0 {
                return Err(MemoryError::Win32 {
                    call: "GetWriteWatch",
                    code: last_error(),
                });
            }
            let actual = count.min(capacity);
            if actual < capacity || capacity >= max_entries {
                let divisor = if granularity == 0 {
                    PAGE_4K
                } else {
                    granularity as usize
                };
                let base = self.base as usize;
                let mut pages = Vec::with_capacity(actual);
                for &address in &addresses[..actual] {
                    let address = address as usize;
                    if address >= base {
                        let offset = address - base;
                        if offset < self.len {
                            pages.push((offset / divisor) as u64);
                        }
                    }
                }
                pages.sort_unstable();
                pages.dedup();
                return Ok(pages);
            }
            capacity = capacity.saturating_mul(2).min(max_entries);
        }
    }

    /// Returns dirty page indices and resets the kernel dirty bits.
    pub fn take_dirty_pages(&self) -> Result<Vec<u64>, MemoryError> {
        let pages = self.dirty_pages()?;
        self.reset()?;
        Ok(pages)
    }

    /// Clears all dirty tracking for the region.
    pub fn reset(&self) -> Result<(), MemoryError> {
        // SAFETY: `self.base`/`self.len` describe a live write-watch allocation.
        let result = unsafe { ResetWriteWatch(self.base.cast(), self.len) };
        if result != 0 {
            return Err(MemoryError::Win32 {
                call: "ResetWriteWatch",
                code: last_error(),
            });
        }
        Ok(())
    }
}

impl Drop for WriteWatchRegion {
    fn drop(&mut self) {
        if !self.base.is_null() {
            // SAFETY: `self.base` came from VirtualAlloc with MEM_RESERVE and is
            // released exactly once here; size must be 0 for MEM_RELEASE.
            let _ = unsafe { VirtualFree(self.base.cast(), 0, MEM_RELEASE) };
            self.base = std::ptr::null_mut();
            self.len = 0;
        }
    }
}

/// Writes one byte into a `WriteWatchRegion` for tests and probes.
pub fn write_byte(region: &WriteWatchRegion, offset: usize, value: u8) {
    if offset >= region.len() {
        return;
    }
    // SAFETY: `offset` was bounds-checked against the live `region.len()`
    // allocation, and offset < len < isize::MAX.
    unsafe {
        region.base.add(offset).write_volatile(value);
    }
}

// ---------------------------------------------------------------------------
// Pure page-fault tracker (shared with the VEH fallback)
// ---------------------------------------------------------------------------

/// Deterministic dirty-page tracker for a fixed byte range. Pure Rust (no
/// Win32) so it can be unit-tested and reused by the VEH registry.
#[derive(Debug, Clone)]
pub struct PageFaultTracker {
    base: usize,
    len: usize,
    page_size: usize,
    dirty: BTreeSet<u64>,
}

impl PageFaultTracker {
    pub fn new(base: usize, len: usize, page_size: usize) -> Self {
        let page_size = if page_size == 0 { PAGE_64K } else { page_size };
        Self {
            base,
            len,
            page_size,
            dirty: BTreeSet::new(),
        }
    }

    pub fn base(&self) -> usize {
        self.base
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn page_size(&self) -> usize {
        self.page_size
    }

    fn page_count(&self) -> usize {
        self.len.div_ceil(self.page_size)
    }

    /// Records a fault address if it lies inside the tracked range and
    /// returns its page index relative to `base`.
    pub fn record_fault(&mut self, addr: usize) -> Option<u64> {
        if self.len == 0 || addr < self.base {
            return None;
        }
        let offset = addr - self.base;
        if offset >= self.len {
            return None;
        }
        let page = (offset / self.page_size) as u64;
        self.dirty.insert(page);
        Some(page)
    }

    /// Records an already-known dirty page index within the tracked range.
    pub fn record_write(&mut self, page: u64) {
        if (page as usize) < self.page_count() {
            self.dirty.insert(page);
        }
    }

    /// Returns the sorted dirty page indices without clearing them.
    pub fn dirty_pages(&self) -> Vec<u64> {
        self.dirty.iter().copied().collect()
    }

    /// Returns and clears the sorted dirty page indices.
    pub fn take_dirty(&mut self) -> Vec<u64> {
        std::mem::take(&mut self.dirty).into_iter().collect()
    }

    pub fn clear(&mut self) {
        self.dirty.clear();
    }
}

// ---------------------------------------------------------------------------
// Read-only page-fault fallback (vectored exception handler)
// ---------------------------------------------------------------------------

struct WatchEntry {
    tracker: PageFaultTracker,
}

/// A reserved range whose pages are committed on first CPU access by the VEH.
struct LazyRange {
    base: usize,
    len: usize,
    page_size: usize,
    /// Reservation bytes charged when the range was mapped; released when the
    /// range is unregistered (free or creation failure).
    charged_bytes: usize,
    /// Pages whose commit admission was denied; repeated faults fail closed
    /// without re-running the admission decision or logging.
    denied_pages: BTreeSet<u64>,
}

impl LazyRange {
    fn contains(&self, addr: usize) -> bool {
        addr >= self.base && addr - self.base < self.len
    }

    fn overlaps(&self, base: usize, len: usize) -> bool {
        self.base < base.saturating_add(len) && base < self.base.saturating_add(self.len)
    }

    fn page_index(&self, addr: usize) -> Option<u64> {
        let offset = addr.checked_sub(self.base)?;
        (offset < self.len).then_some((offset / self.page_size) as u64)
    }
}

struct Registry {
    entries: BTreeMap<u64, WatchEntry>,
    lazy: BTreeMap<usize, LazyRange>,
    veh_handle: usize,
}

impl Registry {
    fn new() -> Self {
        Self {
            entries: BTreeMap::new(),
            lazy: BTreeMap::new(),
            veh_handle: 0,
        }
    }
}

static REGISTRY: OnceLock<Mutex<Registry>> = OnceLock::new();
static NEXT_WATCH_ID: AtomicU64 = AtomicU64::new(1);

fn ensure_veh_locked(registry: &mut Registry) -> Result<(), MemoryError> {
    if registry.veh_handle == 0 {
        // SAFETY: installs our `extern "system"` handler as the first
        // vectored handler; the returned opaque handle is kept until the
        // registry becomes empty.
        let handle =
            unsafe { add_vectored_exception_handler(1, Some(vectored_exception_handler)) };
        if handle.is_null() {
            return Err(MemoryError::Win32 {
                call: "AddVectoredExceptionHandler",
                code: last_error(),
            });
        }
        registry.veh_handle = handle as usize;
    }
    Ok(())
}

fn remove_veh(handle: usize) {
    if handle != 0 {
        // SAFETY: `handle` is the non-null handle returned by
        // AddVectoredExceptionHandler and has not been removed yet.
        unsafe {
            RemoveVectoredExceptionHandler(handle as *const core::ffi::c_void);
        }
    }
}

/// Registers a reserved range in `base..base+len` whose pages the vectored
/// exception handler commits read-write on first access. `charged_bytes` is
/// the reservation budget charged for this range and is returned by
/// [`unregister_lazy_commit_ranges`] so the caller can release it.
pub(crate) fn register_lazy_commit_range(
    base: usize,
    len: usize,
    page_size: usize,
    charged_bytes: usize,
) -> Result<(), MemoryError> {
    if base == 0 {
        return Err(MemoryError::Unsupported(
            "lazy commit base is null".to_owned(),
        ));
    }
    if len == 0 {
        return Err(MemoryError::Unsupported(
            "lazy commit range is empty".to_owned(),
        ));
    }
    let page_size = if page_size == 0 { PAGE_64K } else { page_size };
    if page_size < PAGE_4K
        || !page_size.is_power_of_two()
        || !page_size.is_multiple_of(PAGE_4K)
    {
        return Err(MemoryError::Unsupported(format!(
            "invalid lazy commit page size {page_size}"
        )));
    }
    if !base.is_multiple_of(page_size) {
        return Err(MemoryError::Unsupported(
            "lazy commit base is not aligned to page_size".to_owned(),
        ));
    }
    let registry = REGISTRY.get_or_init(|| Mutex::new(Registry::new()));
    let mut guard = registry
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    ensure_veh_locked(&mut guard)?;
    if guard
        .lazy
        .values()
        .any(|range| range.overlaps(base, len))
    {
        return Err(MemoryError::Unsupported(
            "lazy commit range overlaps an existing lazy range".to_owned(),
        ));
    }
    guard.lazy.insert(
        base,
        LazyRange {
            base,
            len,
            page_size,
            charged_bytes,
            denied_pages: BTreeSet::new(),
        },
    );
    Ok(())
}

/// Removes every lazy range overlapping `base..base+len` and returns the
/// reservation charges that the caller must release. Also removes the VEH when
/// no watches or lazy ranges remain.
pub(crate) fn unregister_lazy_commit_ranges(base: usize, len: usize) -> Vec<usize> {
    let Some(registry) = REGISTRY.get() else {
        return Vec::new();
    };
    let mut veh_to_remove = 0usize;
    let removed = {
        let mut guard = registry
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let keys: Vec<usize> = guard
            .lazy
            .values()
            .filter(|range| range.overlaps(base, len))
            .map(|range| range.base)
            .collect();
        let mut charged = Vec::with_capacity(keys.len());
        for key in keys {
            if let Some(range) = guard.lazy.remove(&key) {
                if range.charged_bytes > 0 {
                    charged.push(range.charged_bytes);
                }
            }
        }
        if guard.entries.is_empty() && guard.lazy.is_empty() && guard.veh_handle != 0 {
            veh_to_remove = guard.veh_handle;
            guard.veh_handle = 0;
        }
        charged
    };
    remove_veh(veh_to_remove);
    removed
}

/// Returns whether `addr` lies inside a registered lazy range.
pub(crate) fn is_lazy_commit_range(addr: usize) -> bool {
    let Some(registry) = REGISTRY.get() else {
        return false;
    };
    let guard = registry
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.lazy.values().any(|range| range.contains(addr))
}

/// Commits every still-reserved page covering `addr..addr+len` inside
/// registered lazy ranges. Returns `false` when watchdog admission denies the
/// commit or `VirtualAlloc` fails. Used before a GPU resource is created over
/// lazily mapped title memory, because GPU page faults cannot be caught by the
/// CPU vectored exception handler.
pub(crate) fn ensure_lazy_commit_range(addr: usize, len: usize) -> bool {
    if addr == 0 || len == 0 {
        return true;
    }
    let Some(end) = addr.checked_add(len) else {
        return false;
    };
    let overlaps: Vec<(usize, usize, usize)> = {
        let Some(registry) = REGISTRY.get() else {
            return true;
        };
        let guard = registry
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard
            .lazy
            .values()
            .filter(|range| range.overlaps(addr, len))
            .map(|range| (range.base, range.len, range.page_size))
            .collect()
    };
    for (base, range_len, page_size) in overlaps {
        let Some(range_end) = base.checked_add(range_len) else {
            return false;
        };
        let start = addr.max(base);
        let end_in_range = end.min(range_end);
        if start >= end_in_range {
            continue;
        }
        let page_start = base + ((start - base) / page_size) * page_size;
        let end_offset = end_in_range - base;
        let page_end = (base + end_offset.div_ceil(page_size) * page_size).min(range_end);
        let mut cur = page_start;
        while cur < page_end {
            let mut info = MEMORY_BASIC_INFORMATION::default();
            // SAFETY: queries the current process address space at `cur` into an
            // owned, correctly sized structure; `cur` is only a lookup key.
            let queried = unsafe {
                VirtualQuery(
                    cur as *const core::ffi::c_void,
                    &mut info,
                    size_of::<MEMORY_BASIC_INFORMATION>(),
                )
            };
            // `RegionSize` is measured from `info.BaseAddress`, which can be
            // below `cur` inside a multi-page region; adding it to `cur` would
            // overshoot the real region end and could skip pages.
            let region_end = if queried != 0 && info.RegionSize > 0 {
                let base = info.BaseAddress as usize;
                match base.checked_add(info.RegionSize) {
                    Some(region_end) if region_end > cur => Some(region_end),
                    _ => return false,
                }
            } else {
                None
            };
            if queried != 0 && (info.State & MEM_COMMIT) != 0 {
                let Some(region_end) = region_end else {
                    return false;
                };
                cur = region_end.min(page_end);
                continue;
            }
            let span_end = region_end
                .map(|region_end| region_end.min(page_end))
                .unwrap_or_else(|| cur.saturating_add(page_size).min(page_end));
            let commit_len = span_end.saturating_sub(cur);
            if commit_len == 0 {
                return false;
            }
            if !admit_global_allocation_with_kind(commit_len, "lazy_commit_gpu", 0) {
                return false;
            }
            // SAFETY: `cur..cur+commit_len` lies inside a registered committed-on-
            // demand reservation owned by this process; committing it read-write
            // makes it accessible to the CPU and GPU.
            let committed = unsafe {
                VirtualAlloc(
                    cur as *const core::ffi::c_void,
                    commit_len,
                    MEM_COMMIT,
                    PAGE_READWRITE,
                )
            };
            if committed.is_null() {
                let mut after = MEMORY_BASIC_INFORMATION::default();
                // SAFETY: same query contract as above.
                let again = unsafe {
                    VirtualQuery(
                        cur as *const core::ffi::c_void,
                        &mut after,
                        size_of::<MEMORY_BASIC_INFORMATION>(),
                    )
                };
                if again == 0 || (after.State & MEM_COMMIT) == 0 {
                    return false;
                }
                // A concurrent handler may have committed only the subrange
                // containing `cur`; advance to that subregion's end and keep
                // verifying/committing the rest instead of trusting `span_end`.
                let after_base = after.BaseAddress as usize;
                let Some(after_end) = after_base.checked_add(after.RegionSize) else {
                    return false;
                };
                if after_end <= cur {
                    return false;
                }
                cur = after_end.min(page_end);
                continue;
            }
            cur = span_end;
        }
    }
    true
}

/// Ensures `addr..addr+len` is committed and writable by the CPU before a host
/// stub writes into title-provided memory (for example a DStorage destination).
/// Commits registered lazy pages and still-reserved pages with watchdog
/// admission, and upgrades read-only protections when necessary. Returns
/// `false` for free or non-committable ranges instead of faulting.
/// Whether every 4 KiB page of `[addr, addr + len)` is readable by this
/// process, answered without `VirtualQuery`'s page-table walk to the end of
/// the containing region (milliseconds in the title's multi-GiB blocks): the
/// working-set query reports residency per page in batches of 256, and pages
/// outside the working set are probed with a one-byte kernel read (a page
/// that is committed but trimmed is still readable). Lazy XMem pages are
/// committed on demand by the caller before retrying.
pub(crate) fn fast_range_readable(addr: usize, len: usize) -> bool {
    use windows_sys::Win32::System::ProcessStatus::{K32QueryWorkingSetEx, PSAPI_WORKING_SET_EX_INFORMATION};
    use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess};
    const KERNEL_PAGE: usize = 4096;
    if addr == 0 || len == 0 {
        return false;
    }
    let Some(end) = addr.checked_add(len) else {
        return false;
    };
    // SAFETY: GetCurrentProcess returns a pseudo-handle with no preconditions.
    let process = unsafe { GetCurrentProcess() };
    let first = addr / KERNEL_PAGE;
    let last = (end - 1) / KERNEL_PAGE;
    // SAFETY: plain POD array zeroed into a valid representation.
    let mut info: [PSAPI_WORKING_SET_EX_INFORMATION; 256] = unsafe { std::mem::zeroed() };
    let mut page = first;
    while page <= last {
        let n = (last - page + 1).min(info.len());
        for (i, entry) in info[..n].iter_mut().enumerate() {
            entry.VirtualAddress = ((page + i) * KERNEL_PAGE) as *mut _;
        }
        // SAFETY: `n` entries of the documented size for this process.
        let asked = unsafe {
            K32QueryWorkingSetEx(
                process,
                info.as_mut_ptr().cast(),
                (n * size_of::<PSAPI_WORKING_SET_EX_INFORMATION>()) as u32,
            )
        } != 0;
        for (i, entry) in info[..n].iter().enumerate() {
            // SAFETY: union read of the queried working-set flags (bit 0:
            // valid/resident).
            let valid = asked && (unsafe { entry.VirtualAttributes.Flags } & 1 != 0);
            if valid {
                continue;
            }
            let mut byte = 0u8;
            // SAFETY: one-byte probe into our owned `byte`.
            let read = unsafe {
                ReadProcessMemory(
                    process,
                    ((page + i) * KERNEL_PAGE) as *const core::ffi::c_void,
                    (&mut byte as *mut u8).cast(),
                    1,
                    std::ptr::null_mut(),
                )
            };
            if read == 0 {
                return false;
            }
        }
        page += n;
    }
    true
}

pub(crate) fn ensure_committed_writable(addr: usize, len: usize) -> bool {
    if addr == 0 || len == 0 {
        return false;
    }
    let Some(end) = addr.checked_add(len) else {
        return false;
    };
    if !ensure_lazy_commit_range(addr, len) {
        return false;
    }
    let page_mask = PAGE_4K - 1;
    let mut cur = addr & !page_mask;
    while cur < end {
        let mut info = MEMORY_BASIC_INFORMATION::default();
        // SAFETY: queries the current process address space at `cur` into an
        // owned, correctly sized structure; `cur` is only a lookup key.
        let queried = unsafe {
            VirtualQuery(
                cur as *const core::ffi::c_void,
                &mut info,
                size_of::<MEMORY_BASIC_INFORMATION>(),
            )
        };
        if queried == 0 {
            return false;
        }
        // `RegionSize` starts at `BaseAddress`, not at `cur`.
        let base = info.BaseAddress as usize;
        let Some(region_end) = base.checked_add(info.RegionSize) else {
            return false;
        };
        if info.RegionSize == 0 || region_end <= cur {
            return false;
        }
        if (info.State & MEM_COMMIT) == 0 {
            if (info.State & MEM_RESERVE) == 0 {
                return false;
            }
            let commit_end = end.min(region_end);
            let commit_len = commit_end.saturating_sub(cur);
            if commit_len == 0 {
                return false;
            }
            if !admit_global_allocation_with_kind(commit_len, "stub_destination_commit", 0) {
                return false;
            }
            // SAFETY: `cur..cur+commit_len` lies inside a live reservation owned
            // by the process; committing it read-write makes it CPU-writable.
            let committed = unsafe {
                VirtualAlloc(
                    cur as *const core::ffi::c_void,
                    commit_len,
                    MEM_COMMIT,
                    PAGE_READWRITE,
                )
            };
            if committed.is_null() {
                return false;
            }
        } else {
            let writable = matches!(
                info.Protect & 0xff,
                PAGE_READWRITE | PAGE_WRITECOPY | PAGE_EXECUTE_READWRITE | PAGE_EXECUTE_WRITECOPY
            );
            if !writable {
                let protect_end = end.min(region_end);
                let protect_len = protect_end.saturating_sub(cur);
                if protect_len == 0 {
                    return false;
                }
                let mut old: PAGE_PROTECTION_FLAGS = 0;
                // SAFETY: the range is committed; restoring read-write allows
                // the host stub to write into title-provided storage.
                let changed = unsafe {
                    VirtualProtect(
                        cur as *const core::ffi::c_void,
                        protect_len,
                        PAGE_READWRITE,
                        &mut old,
                    )
                };
                if changed == 0 {
                    return false;
                }
            }
        }
        cur = region_end.min(end);
    }
    true
}

/// Number of registered lazy ranges (tests and diagnostics).
#[cfg(test)]
pub(crate) fn lazy_commit_range_count() -> usize {
    let Some(registry) = REGISTRY.get() else {
        return 0;
    };
    let guard = registry
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.lazy.len()
}

/// A range of physical-page view memory guarded by `PAGE_READONLY` plus a
/// process-wide vectored exception handler that records the first write to
/// each page, restores `PAGE_READWRITE`, and retries the instruction.
///
/// The caller keeps the memory at `base..base+len` alive for the lifetime of
/// the watch; dropping the watch only restores protection and unregisters the
/// range, it does not free the memory.
pub struct ReadOnlyWatch {
    id: u64,
    base: usize,
    len: usize,
    page_size: usize,
}

impl ReadOnlyWatch {
    /// Registers `base..base+len` as a guarded range. `page_size` zero selects
    /// [`PAGE_64K`]; nonzero sizes must be a power-of-two multiple of 4 KiB and
    /// `base` must be aligned to `page_size`.
    pub fn new(base: *mut u8, len: usize, page_size: usize) -> Result<Self, MemoryError> {
        if base.is_null() {
            return Err(MemoryError::Unsupported(
                "read-only watch base pointer is null".to_owned(),
            ));
        }
        if len == 0 {
            return Err(MemoryError::Unsupported(
                "read-only watch range is empty".to_owned(),
            ));
        }
        let page_size = if page_size == 0 { PAGE_64K } else { page_size };
        if page_size < PAGE_4K
            || !page_size.is_power_of_two()
            || !page_size.is_multiple_of(PAGE_4K)
        {
            return Err(MemoryError::Unsupported(format!(
                "invalid read-only watch page size {page_size}"
            )));
        }
        let base_addr = base as usize;
        if !base_addr.is_multiple_of(page_size) {
            return Err(MemoryError::Unsupported(
                "read-only watch base is not aligned to page_size".to_owned(),
            ));
        }

        let registry = REGISTRY.get_or_init(|| Mutex::new(Registry::new()));
        let mut guard = registry
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        ensure_veh_locked(&mut guard)?;
        let id = NEXT_WATCH_ID.fetch_add(1, Ordering::Relaxed);
        guard.entries.insert(
            id,
            WatchEntry {
                tracker: PageFaultTracker::new(base_addr, len, page_size),
            },
        );
        Ok(Self {
            id,
            base: base_addr,
            len,
            page_size,
        })
    }

    pub fn base_address(&self) -> *mut u8 {
        self.base as *mut u8
    }

    pub fn base_usize(&self) -> usize {
        self.base
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn page_size(&self) -> usize {
        self.page_size
    }

    /// Protects the whole registered range `PAGE_READONLY` so the next write to
    /// each page faults into the vectored handler.
    pub fn protect_read_only(&self) -> Result<(), MemoryError> {
        let mut old: PAGE_PROTECTION_FLAGS = 0;
        // SAFETY: `self.base`/`self.len` refer to the caller-owned live range
        // registered in `new`; `old` is a valid out-parameter.
        let ok = unsafe {
            VirtualProtect(
                self.base as *const core::ffi::c_void,
                self.len,
                PAGE_READONLY,
                &mut old,
            )
        };
        if ok == 0 {
            return Err(MemoryError::Win32 {
                call: "VirtualProtect",
                code: last_error(),
            });
        }
        Ok(())
    }

    /// Returns the pages written since the last `take_dirty_pages`.
    pub fn dirty_pages(&self) -> Vec<u64> {
        let Some(registry) = REGISTRY.get() else {
            return Vec::new();
        };
        let guard = registry
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard
            .entries
            .get(&self.id)
            .map(|entry| entry.tracker.dirty_pages())
            .unwrap_or_default()
    }

    /// Returns and clears the pages written so far.
    pub fn take_dirty_pages(&mut self) -> Vec<u64> {
        let Some(registry) = REGISTRY.get() else {
            return Vec::new();
        };
        let mut guard = registry
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard
            .entries
            .get_mut(&self.id)
            .map(|entry| entry.tracker.take_dirty())
            .unwrap_or_default()
    }
}

impl Drop for ReadOnlyWatch {
    fn drop(&mut self) {
        let mut veh_to_remove = 0usize;
        if let Some(registry) = REGISTRY.get() {
            let mut guard = registry
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.entries.remove(&self.id);
            if guard.entries.is_empty() && guard.lazy.is_empty() && guard.veh_handle != 0 {
                veh_to_remove = guard.veh_handle;
                guard.veh_handle = 0;
            }
        }

        // Restore write access best-effort before unregistering the handler;
        // the caller is expected to keep the memory alive until after drop.
        let mut old: PAGE_PROTECTION_FLAGS = 0;
        // SAFETY: `self.base`/`self.len` describe the range registered by
        // `new`; protection flags on a mapped range are valid to change.
        let _ = unsafe {
            VirtualProtect(
                self.base as *const core::ffi::c_void,
                self.len,
                PAGE_READWRITE,
                &mut old,
            )
        };

        remove_veh(veh_to_remove);
    }
}

/// Vectored exception handler entry point. Must never unwind: panics are
/// caught and reported as `EXCEPTION_CONTINUE_SEARCH`.
// SAFETY: called by the OS with a valid EXCEPTION_POINTERS pointer; the body
// catches panics and only touches locked registry state and validates inputs.
unsafe extern "system" fn vectored_exception_handler(
    exception_info: *mut VectoredExceptionPointers,
) -> i32 {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        handle_exception(exception_info)
    })) {
        Ok(code) => code,
        Err(_) => EXCEPTION_CONTINUE_SEARCH,
    }
}

fn handle_exception(exception_info: *mut VectoredExceptionPointers) -> i32 {
    if exception_info.is_null() {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    // SAFETY: `exception_info` is non-null and only valid for the duration of
    // the handler call, which is where this function runs.
    let pointers = unsafe { &*exception_info };
    if pointers.exception_record.is_null() {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    // SAFETY: the OS guarantees ExceptionRecord points to a valid record for
    // the lifetime of this handler invocation.
    let record = unsafe { &*pointers.exception_record };
    if record.ExceptionCode != EXCEPTION_ACCESS_VIOLATION || record.NumberParameters < 2 {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    let access_type = record.ExceptionInformation[0];
    let fault_addr = record.ExceptionInformation[1];

    let Some(registry) = REGISTRY.get() else {
        return EXCEPTION_CONTINUE_SEARCH;
    };
    // Block until the registry is free instead of dropping the fault: another
    // thread holding the lock (registering/unregistering lazy ranges or another
    // watch) is only doing bookkeeping and releases it without touching the
    // faulting page. Returning CONTINUE_SEARCH here would turn a guarded page
    // fault into an unhandled access violation.
    let mut guard = registry
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());

    let mut found = None;
    for entry in guard.entries.values_mut() {
        if let Some(page) = entry.tracker.record_fault(fault_addr) {
            found = Some((
                entry.tracker.base(),
                entry.tracker.len(),
                entry.tracker.page_size(),
                page,
            ));
            break;
        }
    }
    let mut lazy_hit: Option<(usize, usize, usize, u64)> = None;
    let mut lazy_denied = false;
    if found.is_none() {
        for range in guard.lazy.values() {
            if !range.contains(fault_addr) {
                continue;
            }
            if let Some(page_index) = range.page_index(fault_addr) {
                if range.denied_pages.contains(&page_index) {
                    lazy_denied = true;
                } else if access_type == 0 || access_type == 1 {
                    lazy_hit = Some((range.base, range.len, range.page_size, page_index));
                }
            }
            break;
        }
    }
    drop(guard);

    if lazy_denied {
        // A previous commit admission aborted for this page; fail closed
        // without retrying admission or logging in a loop.
        return EXCEPTION_CONTINUE_SEARCH;
    }
    if let Some((base, len, page_size, page_index)) = lazy_hit {
        let Some(page_offset) = (page_index as usize).checked_mul(page_size) else {
            return EXCEPTION_CONTINUE_SEARCH;
        };
        if page_offset >= len {
            return EXCEPTION_CONTINUE_SEARCH;
        }
        let commit_len = page_size.min(len - page_offset);
        // Explicit commit admission outside the registry lock. On AbortClean the
        // helper logs the `memory_watchdog_abort` boundary with this site and we
        // fail closed with EXCEPTION_CONTINUE_SEARCH instead of committing.
        if !admit_global_allocation_with_kind(commit_len, "veh_lazy_commit", 0) {
            let mark_denied = |guard: &mut Registry| {
                if let Some(range) = guard.lazy.get_mut(&base) {
                    if let Some(index) = range.page_index(fault_addr) {
                        range.denied_pages.insert(index);
                    }
                }
            };
            let mut guard = registry
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            mark_denied(&mut guard);
            return EXCEPTION_CONTINUE_SEARCH;
        }
        let page_address = base.wrapping_add(page_offset);
        let commit_ptr = page_address as *const core::ffi::c_void;
        // SAFETY: the page lies inside a reserved lazy range registered for
        // this process; committing it read-write lets the faulting instruction
        // retry. The call runs without holding the registry mutex.
        let committed = unsafe {
            VirtualAlloc(commit_ptr, commit_len, MEM_COMMIT, PAGE_READWRITE)
        };
        if !committed.is_null() {
            return EXCEPTION_CONTINUE_EXECUTION;
        }
        // Concurrent handler on another thread may have committed the page
        // first; treat an already-committed page as success.
        let mut info = MEMORY_BASIC_INFORMATION::default();
        // SAFETY: queries the current process address space at the page
        // address into an owned, correctly sized structure.
        let queried = unsafe {
            VirtualQuery(
                commit_ptr,
                &mut info,
                size_of::<MEMORY_BASIC_INFORMATION>(),
            )
        };
        if queried != 0 && (info.State & MEM_COMMIT) != 0 {
            return EXCEPTION_CONTINUE_EXECUTION;
        }
        return EXCEPTION_CONTINUE_SEARCH;
    }

    let Some((base, len, page_size, page)) = found else {
        return EXCEPTION_CONTINUE_SEARCH;
    };
    let Some(page_offset) = (page as usize).checked_mul(page_size) else {
        return EXCEPTION_CONTINUE_SEARCH;
    };
    if page_offset >= len {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    let protect_len = page_size.min(len - page_offset);
    let page_address = base.wrapping_add(page_offset) as *const core::ffi::c_void;
    let mut old: PAGE_PROTECTION_FLAGS = 0;
    // SAFETY: the page lies inside the registered live range; restoring RW lets
    // the faulting instruction retry. `old` is a valid out-parameter.
    let changed = unsafe {
        VirtualProtect(page_address, protect_len, PAGE_READWRITE, &mut old)
    };
    if changed == 0 {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    EXCEPTION_CONTINUE_EXECUTION
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::System::Memory::MEMORY_BASIC_INFORMATION;

    #[test]
    fn watchdog_thresholds_and_statistics() {
        let mut watchdog = MemoryWatchdog::new(DEFAULT_UMA_LIMIT_MIB);
        assert_eq!(watchdog.limit_mb(), DEFAULT_UMA_LIMIT_MIB);
        assert_eq!(watchdog.evaluate(10_000), WatchdogStatus::Normal);
        assert_eq!(watchdog.evaluate(25_000), WatchdogStatus::WarningTrimCaches);
        assert_eq!(watchdog.evaluate(28_672), WatchdogStatus::CriticalAbortAlloc);

        let decision = watchdog.check_allocation(16_000, 100, 10_000);
        assert_eq!(decision, MemoryDecision::Ok);
        let stats = watchdog.stats();
        assert_eq!(stats.allocations_seen, 1);
        assert_eq!(stats.high_water_mb, 16_100);
        assert_eq!(stats.trim_requests, 0);
        assert_eq!(stats.abort_count, 0);

        let decision = watchdog.check_allocation(25_000, 0, 10_000);
        assert_eq!(decision, MemoryDecision::TrimCaches);
        assert_eq!(watchdog.trim_requests(), 1);

        let decision = watchdog.check_allocation(28_600, 100, 10_000);
        assert_eq!(decision, MemoryDecision::AbortClean);
        assert_eq!(watchdog.abort_count(), 1);
        assert_eq!(watchdog.stats().high_water_mb, 28_700);

        // Requested bytes exceed commit headroom: abort even far below 85%.
        let decision = watchdog.check_allocation(1_000, 100, 50);
        assert_eq!(decision, MemoryDecision::AbortClean);
        assert_eq!(watchdog.abort_count(), 2);
        assert_eq!(watchdog.trim_requests(), 1);
        assert_eq!(watchdog.allocations_seen(), 4);
        assert_eq!(watchdog.high_water_mb(), 28_700);

        // Zero limit selects the safe default; small nonzero limits stay safe.
        let zero = MemoryWatchdog::new(0);
        assert_eq!(zero.limit_mb(), DEFAULT_UMA_LIMIT_MIB);
        let tiny = MemoryWatchdog::new(1);
        assert_eq!(tiny.limit_mb(), 1);
        assert_eq!(tiny.evaluate(0), WatchdogStatus::Normal);
        assert_eq!(tiny.evaluate(1), WatchdogStatus::CriticalAbortAlloc);
        let mut tiny = tiny;
        assert_eq!(tiny.check_allocation(0, 0, 0), MemoryDecision::Ok);
        assert_eq!(tiny.check_allocation(0, 1, 1), MemoryDecision::AbortClean);
    }

    #[test]
    fn watchdog_reservations_are_capped_separately_from_commit() {
        let mut watchdog = MemoryWatchdog::new(DEFAULT_UMA_LIMIT_MIB);

        // Two 24 GiB reserve-only placeholders: both accepted below the
        // 256 GiB virtual reservation cap even though they exceed the UMA limit.
        assert_eq!(watchdog.check_reservation(24 * 1024), MemoryDecision::Ok);
        assert_eq!(watchdog.check_reservation(24 * 1024), MemoryDecision::Ok);
        assert_eq!(watchdog.reserved_mb(), 48 * 1024);
        assert_eq!(watchdog.stats().reserved_mb, 48 * 1024);
        assert_eq!(watchdog.trim_requests(), 0);
        assert_eq!(watchdog.abort_count(), 0);

        // Commit-headroom checks are independent of tracked reservations.
        assert_eq!(
            watchdog.check_allocation(16_000, 100, 10_000),
            MemoryDecision::Ok
        );
        assert_eq!(watchdog.reserved_mb(), 48 * 1024);
        assert_eq!(watchdog.allocations_seen(), 1);
        assert_eq!(watchdog.stats().high_water_mb, 16_100);

        // At the cap is accepted; one MiB above the cap aborts and does not grow.
        let remaining = VIRTUAL_RESERVE_CAP_MIB - watchdog.reserved_mb();
        assert_eq!(watchdog.check_reservation(remaining), MemoryDecision::Ok);
        assert_eq!(watchdog.reserved_mb(), VIRTUAL_RESERVE_CAP_MIB);
        assert_eq!(watchdog.check_reservation(1), MemoryDecision::AbortClean);
        assert_eq!(watchdog.reserved_mb(), VIRTUAL_RESERVE_CAP_MIB);
        assert_eq!(watchdog.abort_count(), 1);
        assert_eq!(watchdog.trim_requests(), 0);

        // Release saturates at zero.
        watchdog.release_reservation(1_000_000);
        assert_eq!(watchdog.reserved_mb(), 0);
        assert_eq!(watchdog.stats().reserved_mb, 0);

        // A single request beyond the cap also aborts without growing state.
        assert_eq!(
            watchdog.check_reservation(VIRTUAL_RESERVE_CAP_MIB + 1),
            MemoryDecision::AbortClean
        );
        assert_eq!(watchdog.reserved_mb(), 0);
        assert_eq!(watchdog.abort_count(), 2);
    }

    #[test]
    fn global_reservation_accepts_two_24gib_and_releases() {
        let _guard = crate::hle::test_support::lock_globals();
        let twenty_four_gib = 24usize * 1024 * 1024 * 1024;
        {
            let mut watchdog = global_watchdog()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            watchdog.release_reservation(u64::MAX);
            watchdog.trim_requests = 0;
            watchdog.abort_count = 0;
            watchdog.allocations_seen = 0;
            assert_eq!(watchdog.reserved_mb(), 0);
        }

        assert_eq!(
            check_global_reservation(twenty_four_gib),
            MemoryDecision::Ok
        );
        assert_eq!(
            check_global_reservation(twenty_four_gib),
            MemoryDecision::Ok
        );
        {
            let watchdog = global_watchdog()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            assert_eq!(watchdog.reserved_mb(), 48 * 1024);
            assert_eq!(watchdog.stats().reserved_mb, 48 * 1024);
            assert_eq!(watchdog.trim_requests(), 0);
            assert_eq!(watchdog.abort_count(), 0);
        }

        release_global_reservation(twenty_four_gib);
        {
            let watchdog = global_watchdog()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            assert_eq!(watchdog.reserved_mb(), 24 * 1024);
        }
        release_global_reservation(twenty_four_gib);
        {
            let watchdog = global_watchdog()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            assert_eq!(watchdog.reserved_mb(), 0);
        }
    }

    #[test]
    fn uma_watchdog_limit_accounts_for_dedicated_local_vram() {
        // 32 GiB APU with 8 GiB carved out (~23.9 GiB usable RAM + ~7.5 GiB LOCAL budget).
        assert_eq!(
            compute_uma_watchdog_limit_mib(24_473, 7_680, 0),
            28_294
        );
        // The 24 GiB pagefile credits half of the combined pool (bounded by 1/4
        // of usable RAM + LOCAL) so UMA titles can commit ~32 GiB plus cache.
        assert_eq!(
            compute_uma_watchdog_limit_mib(24_473, 7_680, 24_576),
            36_332
        );
        // 32 GiB RAM with 512 MiB UMA carve-out.
        assert_eq!(
            compute_uma_watchdog_limit_mib(32_256, 512, 16_384),
            37_027
        );
        // 16 GiB RAM with 4 GiB LOCAL budget.
        assert_eq!(
            compute_uma_watchdog_limit_mib(16_384, 4_096, 4_096),
            20_070
        );
        // Zero usable RAM falls back to DEFAULT_UMA_LIMIT_MIB.
        assert_eq!(
            compute_uma_watchdog_limit_mib(0, 8_192, 24_576),
            DEFAULT_UMA_LIMIT_MIB
        );
        // Small machine scales safely below 4 GiB when total < 4 GiB.
        assert_eq!(compute_uma_watchdog_limit_mib(2_048, 0, 0), 1_802);
        assert_eq!(compute_uma_watchdog_limit_mib(1, 0, 0), 1);
    }

    #[test]
    fn pagefile_info_reports_plausible_values() {
        let info = pagefile_info().expect("pagefile_info must work on Windows");
        assert!(info.physical_total_mb > 0, "physical total must be nonzero");
        assert!(info.commit_limit_mb > 0, "commit limit must be nonzero");
        assert_eq!(info.recommended_pagefile_mb, 24 * 1024);
        assert_eq!(info.recommended_pagefile_mb, RECOMMENDED_PAGEFILE_MIB);
        assert_eq!(
            info.commit_headroom_mb,
            info.commit_limit_mb.saturating_sub(info.commit_used_mb)
        );
        assert_eq!(
            info.pagefile_total_mb,
            info.commit_limit_mb.saturating_sub(info.physical_total_mb)
        );
        assert_eq!(
            info.meets_recommended,
            info.pagefile_total_mb >= RECOMMENDED_PAGEFILE_MIB
        );
    }

    #[test]
    fn write_watch_region_tracks_dirty_pages() {
        let region = WriteWatchRegion::allocate(256 * 1024).expect("allocate write-watch region");
        assert_eq!(region.len(), 256 * 1024);
        assert!(!region.base_address().is_null());
        assert_eq!(region.base_usize(), region.base_address() as usize);

        write_byte(&region, 0, 0xAA);
        write_byte(&region, 128 * 1024, 0xBB);
        let dirty = region.dirty_pages().expect("query dirty pages");
        assert!(dirty.len() >= 2, "expected at least two dirty pages: {dirty:?}");
        assert!(dirty.contains(&0), "page 0 missing: {dirty:?}");
        assert!(dirty.contains(&32), "page 32 missing: {dirty:?}");
        assert!(dirty.windows(2).all(|pair| pair[0] <= pair[1]));

        region.reset().expect("reset write watch");
        let dirty = region.dirty_pages().expect("query after reset");
        assert!(dirty.is_empty(), "expected clean after reset: {dirty:?}");

        write_byte(&region, 4096, 0xCC);
        let dirty = region.dirty_pages().expect("query after second write");
        assert!(dirty.contains(&1), "page 1 missing: {dirty:?}");

        let taken = region.take_dirty_pages().expect("take dirty pages with reset");
        assert!(taken.contains(&1));
        let dirty = region.dirty_pages().expect("query after take");
        assert!(dirty.is_empty(), "take_dirty_pages must reset: {dirty:?}");
    }

    #[test]
    fn write_watch_region_rejects_empty_allocation() {
        match WriteWatchRegion::allocate(0) {
            Err(MemoryError::Unsupported(_)) => {}
            other => panic!("expected Unsupported, got {other:?}"),
        }
    }

    fn query_protection(address: *mut u8) -> PAGE_PROTECTION_FLAGS {
        let mut info = MEMORY_BASIC_INFORMATION::default();
        // SAFETY: `address` points into a live allocation and `info` is a valid
        // out-buffer of the expected size.
        let written = unsafe {
            windows_sys::Win32::System::Memory::VirtualQuery(
                address.cast(),
                &mut info,
                std::mem::size_of::<MEMORY_BASIC_INFORMATION>(),
            )
        };
        assert_eq!(written, std::mem::size_of::<MEMORY_BASIC_INFORMATION>());
        info.Protect
    }

    #[test]
    fn read_only_watch_veh_records_and_rearms_page() {
        let len = 256 * 1024;
        // SAFETY: requesting a new committed/reserved RW allocation with a null
        // base address is valid; failure is checked below.
        let base = unsafe {
            VirtualAlloc(
                std::ptr::null(),
                len,
                MEM_COMMIT | MEM_RESERVE,
                PAGE_READWRITE,
            )
        };
        assert!(!base.is_null(), "VirtualAlloc failed: {}", last_error());
        let base = base.cast::<u8>();

        let mut watch = ReadOnlyWatch::new(base, len, PAGE_64K).expect("create read-only watch");
        assert_eq!(watch.page_size(), PAGE_64K);
        assert_eq!(watch.base_address(), base);
        assert_eq!(watch.len(), len);
        watch.protect_read_only().expect("protect read-only");
        assert_eq!(query_protection(base), PAGE_READONLY);

        // SAFETY: `base` is a live 256 KiB allocation; the VEH handler is
        // installed and flips page 0 back to RW after recording the fault.
        unsafe {
            base.add(100).write_volatile(0x42);
        }
        // SAFETY: the write above was re-armed to RW by the VEH handler.
        let observed = unsafe { base.add(100).read_volatile() };
        assert_eq!(observed, 0x42);

        let dirty = watch.dirty_pages();
        assert!(dirty.contains(&0), "page 0 not recorded dirty: {dirty:?}");
        assert_eq!(query_protection(base), PAGE_READWRITE);
        let second_page = base.wrapping_add(PAGE_64K);
        assert_eq!(
            query_protection(second_page),
            PAGE_READONLY,
            "untouched page must stay read-only"
        );

        // A second page faults independently.
        // SAFETY: `base + PAGE_64K` is inside the live allocation and guarded.
        unsafe {
            second_page.add(8).write_volatile(0x7F);
        }
        let dirty = watch.dirty_pages();
        assert!(dirty.contains(&1), "page 1 not recorded dirty: {dirty:?}");
        assert_eq!(
            query_protection(second_page),
            PAGE_READWRITE
        );

        let taken = watch.take_dirty_pages();
        assert_eq!(taken, vec![0, 1]);
        assert!(watch.dirty_pages().is_empty());

        drop(watch);
        // SAFETY: `base` came from VirtualAlloc with MEM_RESERVE and is freed
        // exactly once; size is 0 for MEM_RELEASE.
        let freed = unsafe { VirtualFree(base.cast(), 0, MEM_RELEASE) };
        assert_ne!(freed, 0, "VirtualFree failed: {}", last_error());
    }

    #[test]
    fn read_only_watch_rejects_invalid_ranges() {
        let mut aligned = [0u8; 128];
        let base = aligned.as_mut_ptr();
        assert!(matches!(
            ReadOnlyWatch::new(std::ptr::null_mut(), 64, 0),
            Err(MemoryError::Unsupported(_))
        ));
        assert!(matches!(
            ReadOnlyWatch::new(base, 0, 0),
            Err(MemoryError::Unsupported(_))
        ));
        assert!(matches!(
            ReadOnlyWatch::new(base, 64, 1234),
            Err(MemoryError::Unsupported(_))
        ));
    }

    #[test]
    fn page_fault_tracker_dirty_pages_and_reset() {
        let base = 0x1000_0000usize;
        let len = 256 * 1024;
        let mut tracker = PageFaultTracker::new(base, len, PAGE_64K);
        assert_eq!(tracker.base(), base);
        assert_eq!(tracker.len(), len);
        assert_eq!(tracker.page_size(), PAGE_64K);

        assert_eq!(tracker.record_fault(base), Some(0));
        assert_eq!(tracker.record_fault(base + 100), Some(0));
        assert_eq!(tracker.record_fault(base + 128 * 1024 + 5), Some(2));
        assert_eq!(tracker.record_fault(base - 1), None);
        assert_eq!(tracker.record_fault(base + len), None);
        assert_eq!(tracker.dirty_pages(), vec![0, 2]);

        let taken = tracker.take_dirty();
        assert_eq!(taken, vec![0, 2]);
        assert!(tracker.dirty_pages().is_empty());

        tracker.record_write(1);
        tracker.record_write(99);
        assert_eq!(tracker.take_dirty(), vec![1]);

        tracker.record_fault(base + PAGE_64K);
        tracker.clear();
        assert!(tracker.dirty_pages().is_empty());
    }

    #[test]
    fn page_fault_tracker_defaults_page_size() {
        let tracker = PageFaultTracker::new(0x2000_0000, 128 * 1024, 0);
        assert_eq!(tracker.page_size(), PAGE_64K);
        let mut tracker = tracker;
        assert_eq!(tracker.record_fault(0x2000_0000 + PAGE_64K), Some(1));
    }

    #[test]
    fn watchdog_test_override_denies_then_allows_again() {
        let _guard = crate::hle::test_support::lock_globals();
        {
            let _deny = deny_global_watchdog_for_test();
            assert_eq!(
                check_global_allocation(PAGE_4K, None),
                MemoryDecision::AbortClean
            );
            assert_eq!(
                check_global_reservation(PAGE_4K),
                MemoryDecision::AbortClean
            );
        }
        {
            let _allow = override_global_watchdog_for_test(0, 1024 * 1024, 1024 * 1024);
            assert_eq!(check_global_allocation(PAGE_4K, None), MemoryDecision::Ok);
            assert_eq!(check_global_reservation(PAGE_4K), MemoryDecision::Ok);
            release_global_reservation(PAGE_4K);
        }
    }

    #[test]
    fn watchdog_used_mb_prefers_process_commit_over_system_commit() {
        let mut fallback_called = false;
        assert_eq!(
            select_watchdog_used_mb(Some(15_585), Some(39_059), || {
                fallback_called = true;
                99
            }),
            15_585
        );
        assert!(!fallback_called);

        assert_eq!(
            select_watchdog_used_mb(None, Some(39_059), || {
                fallback_called = true;
                99
            }),
            39_059
        );
        assert!(!fallback_called);

        assert_eq!(
            select_watchdog_used_mb(None, None, || {
                fallback_called = true;
                99
            }),
            99
        );
        assert!(fallback_called);
    }

    #[test]
    fn trim_log_throttle_suppresses_bursts_and_reports_count() {
        let last_ms = AtomicU64::new(0);
        let suppressed = AtomicU64::new(0);

        assert_eq!(
            should_emit_throttled_trim(0, &last_ms, &suppressed, TRIM_LOG_INTERVAL_MS),
            Some(0)
        );
        assert_eq!(
            should_emit_throttled_trim(100, &last_ms, &suppressed, TRIM_LOG_INTERVAL_MS),
            None
        );
        assert_eq!(
            should_emit_throttled_trim(4_999, &last_ms, &suppressed, TRIM_LOG_INTERVAL_MS),
            None
        );
        assert_eq!(
            should_emit_throttled_trim(5_000, &last_ms, &suppressed, TRIM_LOG_INTERVAL_MS),
            Some(2)
        );
        assert_eq!(
            should_emit_throttled_trim(5_001, &last_ms, &suppressed, TRIM_LOG_INTERVAL_MS),
            None
        );
        assert_eq!(
            should_emit_throttled_trim(10_000, &last_ms, &suppressed, TRIM_LOG_INTERVAL_MS),
            Some(1)
        );
    }

    #[test]
    fn os_snapshot_cache_reuses_within_ttl_and_refreshes_on_byte_budget_or_ttl() {
        let mut cache = None;
        let t0 = Instant::now();
        let mut refreshes = 0u32;

        // First call populates the cache.
        let r1 = sample_or_refresh_os_snapshot(&mut cache, t0, PAGE_64K, 1, 28_672, || {
            refreshes += 1;
            Some((10_000, 15_000))
        });
        assert_eq!(r1, Some((10_000, 15_000)));
        assert_eq!(refreshes, 1);

        // Repeated 64 KiB request within TTL reuses cache without calling refresh.
        let r2 = sample_or_refresh_os_snapshot(
            &mut cache,
            t0 + Duration::from_millis(10),
            PAGE_64K,
            1,
            28_672,
            || {
                refreshes += 1;
                Some((10_001, 14_999))
            },
        );
        assert_eq!(r2, Some((10_001, 14_999)));
        assert_eq!(refreshes, 1);

        // Reaching the 32 MiB byte budget forces a refresh even within TTL.
        let r3 = sample_or_refresh_os_snapshot(
            &mut cache,
            t0 + Duration::from_millis(20),
            32 * 1024 * 1024,
            32,
            28_672,
            || {
                refreshes += 1;
                Some((10_050, 14_950))
            },
        );
        assert_eq!(r3, Some((10_050, 14_950)));
        assert_eq!(refreshes, 2);

        // Reaching the TTL forces a refresh even for a small allocation.
        let r4 = sample_or_refresh_os_snapshot(
            &mut cache,
            t0 + Duration::from_millis(120),
            PAGE_64K,
            1,
            28_672,
            || {
                refreshes += 1;
                Some((10_060, 14_940))
            },
        );
        assert_eq!(r4, Some((10_060, 14_940)));
        assert_eq!(refreshes, 3);
    }

    #[test]
    fn os_snapshot_cache_refreshes_immediately_near_warning_or_headroom_limit() {
        let t0 = Instant::now();

        // Near warning threshold (85% of 28,672 = 24,371 MiB): forces refresh.
        let mut cache_warn = Some(WatchdogOsSnapshot {
            sampled_at: t0,
            used_mb: 24_360,
            headroom_mb: 10_000,
            delta_bytes: 0,
        });
        let mut refreshes = 0u32;
        let res = sample_or_refresh_os_snapshot(
            &mut cache_warn,
            t0 + Duration::from_millis(1),
            16 * 1024 * 1024,
            16,
            28_672,
            || {
                refreshes += 1;
                Some((24_365, 9_995))
            },
        );
        assert_eq!(res, Some((24_365, 9_995)));
        assert_eq!(refreshes, 1);

        // Request exceeding cached headroom forces refresh immediately.
        let mut cache_headroom = Some(WatchdogOsSnapshot {
            sampled_at: t0,
            used_mb: 10_000,
            headroom_mb: 10,
            delta_bytes: 0,
        });
        let res2 = sample_or_refresh_os_snapshot(
            &mut cache_headroom,
            t0 + Duration::from_millis(1),
            16 * 1024 * 1024,
            16,
            28_672,
            || {
                refreshes += 1;
                Some((10_000, 500))
            },
        );
        assert_eq!(res2, Some((10_000, 500)));
        assert_eq!(refreshes, 2);
    }

    #[test]
    fn ensure_committed_writable_commits_reserved_pages() {
        let _guard = crate::hle::test_support::lock_globals();
        let _allow = override_global_watchdog_for_test(0, 64 * 1024, 64 * 1024);
        let len = PAGE_64K;
        // SAFETY: reserves a fresh page range owned by this test.
        let base = unsafe { VirtualAlloc(std::ptr::null(), len, MEM_RESERVE, PAGE_READWRITE) };
        assert!(!base.is_null());
        assert!(!ensure_committed_writable(0, 8));
        assert!(!ensure_committed_writable(base as usize, 0));
        // SAFETY: the reserved range is live and owned by this test.
        assert!(ensure_committed_writable(base as usize + 16, len - 32));
        let mut info = MEMORY_BASIC_INFORMATION::default();
        // SAFETY: queries the live committed page.
        let queried = unsafe {
            VirtualQuery(
                base as *const core::ffi::c_void,
                &mut info,
                size_of::<MEMORY_BASIC_INFORMATION>(),
            )
        };
        assert_eq!(queried, size_of::<MEMORY_BASIC_INFORMATION>());
        assert_eq!(info.State & MEM_COMMIT, MEM_COMMIT);
        assert_eq!(info.Protect, PAGE_READWRITE);
        // SAFETY: the helper committed the page read-write.
        unsafe { base.cast::<u8>().add(16).write_volatile(0x5b) };
        // SAFETY: same live committed byte.
        assert_eq!(unsafe { base.cast::<u8>().add(16).read_volatile() }, 0x5b);
        // SAFETY: frees the test-owned reservation.
        assert_eq!(unsafe { VirtualFree(base, 0, MEM_RELEASE) }, 1);
    }

    #[test]
    fn ensure_lazy_commit_range_commits_only_the_requested_pages() {
        let _guard = crate::hle::test_support::lock_globals();
        let _allow = override_global_watchdog_for_test(0, 64 * 1024, 64 * 1024);
        let len = 2 * PAGE_64K;
        // SAFETY: reserves a fresh two-page range owned by this test.
        let base = unsafe { VirtualAlloc(std::ptr::null(), len, MEM_RESERVE, PAGE_READWRITE) };
        assert!(!base.is_null());
        register_lazy_commit_range(base as usize, len, PAGE_64K, len).expect("lazy range");
        // SAFETY: `base` is a live reserved lazy range registered above.
        assert!(ensure_lazy_commit_range(base as usize + PAGE_64K, PAGE_64K));
        let mut info = MEMORY_BASIC_INFORMATION::default();
        // SAFETY: queries the live first page of the reserved range.
        let first = unsafe {
            VirtualQuery(
                base as *const core::ffi::c_void,
                &mut info,
                size_of::<MEMORY_BASIC_INFORMATION>(),
            )
        };
        assert_eq!(first, size_of::<MEMORY_BASIC_INFORMATION>());
        assert_eq!(info.State & MEM_COMMIT, 0);
        // SAFETY: queries the live second page of the reserved range.
        let second = unsafe {
            VirtualQuery(
                (base as usize + PAGE_64K) as *const core::ffi::c_void,
                &mut info,
                size_of::<MEMORY_BASIC_INFORMATION>(),
            )
        };
        assert_eq!(second, size_of::<MEMORY_BASIC_INFORMATION>());
        assert_eq!(info.State & MEM_COMMIT, MEM_COMMIT);
        assert_eq!(unregister_lazy_commit_ranges(base as usize, len), vec![len]);
        // SAFETY: releases the test-owned reservation after unregistering it.
        assert_eq!(unsafe { VirtualFree(base, 0, MEM_RELEASE) }, 1);
        assert!(!is_lazy_commit_range(base as usize));
    }

    #[test]
    fn ensure_lazy_commit_range_commits_tail_after_mid_region_start() {
        let _guard = crate::hle::test_support::lock_globals();
        let _allow = override_global_watchdog_for_test(0, 64 * 1024, 64 * 1024);
        let len = 4 * PAGE_64K;
        // SAFETY: reserves a fresh four-page range owned by this test.
        let base = unsafe {
            VirtualAlloc(std::ptr::null(), len, MEM_RESERVE, PAGE_READWRITE)
        };
        assert!(!base.is_null());
        register_lazy_commit_range(base as usize, len, PAGE_64K, len).expect("lazy range");
        // Commit the first two pages as one contiguous region, then request
        // pages 1..=3. Page 1 starts mid-region; pages 2 and 3 must still be
        // committed instead of being skipped by a `cur + RegionSize` overshoot.
        // SAFETY: `base` is the live registered lazy range above.
        assert!(ensure_lazy_commit_range(base as usize, 2 * PAGE_64K));
        // SAFETY: same live lazy range.
        assert!(ensure_lazy_commit_range(
            base as usize + PAGE_64K,
            3 * PAGE_64K
        ));
        for index in 0..4 {
            let mut info = MEMORY_BASIC_INFORMATION::default();
            // SAFETY: queries the live test-owned range.
            let queried = unsafe {
                VirtualQuery(
                    (base as usize + index * PAGE_64K) as *const core::ffi::c_void,
                    &mut info,
                    size_of::<MEMORY_BASIC_INFORMATION>(),
                )
            };
            assert_eq!(queried, size_of::<MEMORY_BASIC_INFORMATION>());
            assert_eq!(
                info.State & MEM_COMMIT,
                MEM_COMMIT,
                "page {index} must be committed"
            );
        }
        assert_eq!(unregister_lazy_commit_ranges(base as usize, len), vec![len]);
        // SAFETY: releases the test-owned reservation.
        assert_eq!(unsafe { VirtualFree(base, 0, MEM_RELEASE) }, 1);
    }

    #[test]
    fn ensure_committed_writable_commits_all_pages_from_mid_region() {
        let _guard = crate::hle::test_support::lock_globals();
        let _allow = override_global_watchdog_for_test(0, 64 * 1024, 64 * 1024);
        let len = 4 * PAGE_64K;
        // SAFETY: reserves a fresh four-page range owned by this test.
        let base = unsafe {
            VirtualAlloc(std::ptr::null(), len, MEM_RESERVE, PAGE_READWRITE)
        };
        assert!(!base.is_null());
        // SAFETY: `base` is a live test-owned reservation.
        assert!(ensure_committed_writable(base as usize, 2 * PAGE_64K));
        // Starting mid-region must not skip page 2 when committing pages 1..=3.
        // SAFETY: same live reservation.
        assert!(ensure_committed_writable(
            base as usize + PAGE_64K,
            3 * PAGE_64K
        ));
        for index in 0..4 {
            let mut info = MEMORY_BASIC_INFORMATION::default();
            // SAFETY: queries the live test-owned range.
            let queried = unsafe {
                VirtualQuery(
                    (base as usize + index * PAGE_64K) as *const core::ffi::c_void,
                    &mut info,
                    size_of::<MEMORY_BASIC_INFORMATION>(),
                )
            };
            assert_eq!(queried, size_of::<MEMORY_BASIC_INFORMATION>());
            assert_eq!(
                info.State & MEM_COMMIT,
                MEM_COMMIT,
                "page {index} must be committed"
            );
            assert_eq!(info.Protect, PAGE_READWRITE);
        }
        // SAFETY: releases the test-owned reservation.
        assert_eq!(unsafe { VirtualFree(base, 0, MEM_RELEASE) }, 1);
    }
}
