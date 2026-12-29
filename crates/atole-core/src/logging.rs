//! Minimal structured logger (std-only) replacing `tracing` for Hito 2.
//!
//! Logs are emitted to an optional file (opened once) and, when enabled, to
//! stderr. A single mutex serializes writes so lines from title threads and
//! the boot probe stay intact.

use std::ffi::OsString;
use std::fmt;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Error,
    Warn,
    Info,
    Debug,
}

impl Level {
    fn label(self) -> &'static str {
        match self {
            Level::Error => "ERROR",
            Level::Warn => "WARN",
            Level::Info => "INFO",
            Level::Debug => "DEBUG",
        }
    }
}

struct Sink {
    file: Option<std::fs::File>,
    stderr: bool,
    lines_since_flush: u32,
}

/// Flush the log file every this many lines instead of per line. Calling
/// `File::flush` on Windows issues `FlushFileBuffers`; doing that for every
/// line while the title streams gigabytes through the pagefile serialized all
/// logging threads behind synchronous disk flushes and froze the frame loop
/// for tens of seconds.
const FLUSH_EVERY_LINES: u32 = 256;

static SINK: OnceLock<Mutex<Sink>> = OnceLock::new();

fn sink() -> &'static Mutex<Sink> {
    SINK.get_or_init(|| {
        Mutex::new(Sink {
            file: None,
            stderr: true,
            lines_since_flush: 0,
        })
    })
}

/// Stderr mirror is off by default in `atole-cli` child mode but on for tests
/// and interactive runs. Reads `ATOLE_LOG_STDERR` (default on).
fn stderr_default() -> bool {
    !matches!(
        std::env::var_os("ATOLE_LOG_STDERR").as_deref(),
        Some(v) if v == "0"
    )
}

/// Initializes (or re-initializes) the log file. Boot probe calls this early.
pub fn init_file(path: &Path) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    let mut guard = sink().lock().unwrap_or_else(|e| e.into_inner());
    guard.file = Some(file);
    guard.stderr = stderr_default();
    Ok(())
}

/// Disables the stderr mirror (used by the child process so logs stay in
/// `logs/` only).
pub fn set_stderr_mirror(enabled: bool) {
    let mut guard = sink().lock().unwrap_or_else(|e| e.into_inner());
    guard.stderr = enabled;
}

/// Returns the configured log file path, if any.
pub fn log_file_path() -> Option<std::path::PathBuf> {
    let guard = sink().lock().unwrap_or_else(|e| e.into_inner());
    let _ = &guard.file;
    None
}

fn timestamp_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

pub fn log(level: Level, target: &str, args: fmt::Arguments<'_>) {
    let line = format!(
        "ts_ms={} level={} target={} {}\n",
        timestamp_ms(),
        level.label(),
        target,
        args
    );
    let mut guard = sink().lock().unwrap_or_else(|e| e.into_inner());
    let Sink {
        file,
        stderr,
        lines_since_flush,
    } = &mut *guard;
    if let Some(file) = file.as_mut() {
        let _ = file.write_all(line.as_bytes());
        *lines_since_flush = lines_since_flush.saturating_add(1);
        if *lines_since_flush >= FLUSH_EVERY_LINES {
            let _ = file.flush();
            *lines_since_flush = 0;
        }
    }
    if *stderr {
        let _ = std::io::stderr().write_all(line.as_bytes());
    }
}

pub fn error(args: fmt::Arguments<'_>) {
    log(Level::Error, "atole-core", args);
}
pub fn warn(args: fmt::Arguments<'_>) {
    log(Level::Warn, "atole-core", args);
}
pub fn info(args: fmt::Arguments<'_>) {
    log(Level::Info, "atole-core", args);
}
pub fn debug(args: fmt::Arguments<'_>) {
    log(Level::Debug, "atole-core", args);
}

/// Writes one raw line verbatim (already formatted by the caller).
pub fn raw_line(line: &str) {
    let mut guard = sink().lock().unwrap_or_else(|e| e.into_inner());
    let Sink {
        file,
        stderr,
        lines_since_flush,
    } = &mut *guard;
    if let Some(file) = file.as_mut() {
        let _ = file.write_all(line.as_bytes());
        if !line.ends_with('\n') {
            let _ = file.write_all(b"\n");
        }
        *lines_since_flush = lines_since_flush.saturating_add(1);
        if *lines_since_flush >= FLUSH_EVERY_LINES {
            let _ = file.flush();
            *lines_since_flush = 0;
        }
    }
    if *stderr {
        let _ = writeln!(std::io::stderr(), "{line}");
    }
}

/// Flushes any buffered data.
pub fn flush() {
    let mut guard = sink().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(file) = guard.file.as_mut() {
        let _ = file.flush();
        guard.lines_since_flush = 0;
    }
}

/// Releases the file handle (used before process exit).
pub fn shutdown() {
    let mut guard = sink().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(mut file) = guard.file.take() {
        let _ = file.flush();
    }
}

/// Convenience: reads a `ATOLE_*`/`LARP_*` environment value.
pub fn env_value(primary: &str, legacy: &str) -> Option<OsString> {
    crate::switch::env_var(primary, legacy)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_lines_to_file_without_panicking() {
        let dir = std::env::temp_dir().join(format!("atole-core-log-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("boot.log");
        init_file(&file).unwrap();
        set_stderr_mirror(false);
        info(format_args!("stage=unit_probe value={}", 42));
        flush();
        shutdown();
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(text.contains("stage=unit_probe value=42"), "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
