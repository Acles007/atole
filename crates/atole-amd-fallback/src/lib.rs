//! AMD GCN / Vega 8 guardrails:
//! - Guarded shader registry (Adrenalin compiler crash prevention)
//! - Non-DXR lighting fallback descriptors (indirect-light stand-in)
//! - UMA memory watchdog threshold checks

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchdogStatus {
    Normal,
    WarningTrimCaches,
    CriticalAbortAlloc,
}

pub fn evaluate_memory_pressure(used_mb: u64, limit_mb: u64) -> WatchdogStatus {
    if limit_mb == 0 || used_mb >= limit_mb {
        WatchdogStatus::CriticalAbortAlloc
    } else if used_mb * 100 >= limit_mb * 85 {
        WatchdogStatus::WarningTrimCaches
    } else {
        WatchdogStatus::Normal
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_watchdog_tiers_work() {
        assert_eq!(evaluate_memory_pressure(16_000, 28_672), WatchdogStatus::Normal);
        assert_eq!(
            evaluate_memory_pressure(25_000, 28_672),
            WatchdogStatus::WarningTrimCaches
        );
        assert_eq!(
            evaluate_memory_pressure(29_000, 28_672),
            WatchdogStatus::CriticalAbortAlloc
        );
    }
}
