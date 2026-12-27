//! Opt-in API activity counters (`ATOLE_API_STATS=1`) that print a bounded
//! periodic summary at the frame-stats cadence. Used to tell which host
//! commands a loading or world frame issues when progress stalls.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;

use crate::logging;

macro_rules! counters {
    ($($name:ident),* $(,)?) => {
        $(pub(crate) static $name: AtomicU64 = AtomicU64::new(0);)*
        fn snapshot() -> Vec<(&'static str, u64)> {
            vec![$( (stringify!($name), $name.load(Ordering::Relaxed)), )*]
        }
    };
}

counters!(
    EXECUTE_LISTS,
    SIGNALS,
    COPY_MEMORY,
    COPY_TEXTURE_REGION,
    COPY_RESOURCE,
    DISPATCHES,
    SET_PIPELINE_STATE,
    CREATE_AT_ADDRESS,
    CREATE_COMMITTED,
    ALLOC_INFO,
    CREATE_SRV,
    CREATE_UAV,
    XMEM_MAP,
    XMEM_SCATTER,
    XMEM_FREE,
    COPY_PAGE_MAPPINGS,
);

fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var_os("ATOLE_API_STATS").is_some_and(|v| v != "0" && !v.is_empty())
    })
}

pub(crate) fn bump(counter: &AtomicU64) {
    if enabled() {
        counter.fetch_add(1, Ordering::Relaxed);
    }
}

/// Logs the cumulative counters with only the ones that changed since the
/// previous call. No cost when disabled.
pub(crate) fn log_summary(frame: u64) {
    if !enabled() {
        return;
    }
    static LAST: std::sync::OnceLock<std::sync::Mutex<Vec<(&'static str, u64)>>> =
        std::sync::OnceLock::new();
    let current = snapshot();
    let last = LAST.get_or_init(|| std::sync::Mutex::new(vec![("", 0); current.len()]));
    let mut last = last.lock().unwrap_or_else(|e| e.into_inner());
    let mut text = String::new();
    for (index, &(name, value)) in current.iter().enumerate() {
        let previous = last[index].1;
        if value != previous {
            use std::fmt::Write as _;
            let _ = write!(text, " {name}={value}");
            last[index].1 = value;
        }
    }
    if !text.is_empty() {
        logging::info(format_args!("stage=api_stats frame={frame}{text}"));
    }
}
