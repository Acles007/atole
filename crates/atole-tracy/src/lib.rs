// SPDX-License-Identifier: GPL-3.0-or-later
//! No-op instrumentation shim replacing `larp-tracy` without external crates.
//!
//! Every macro and function accepts the same call shapes as the profiler
//! wrapper and does nothing: zones are plain tokens until dropped.
#![forbid(unsafe_code)]

extern crate self as larp_tracy;

/// Whether this build is a profiler client (always false here).
pub const ON: bool = false;

/// Whether a profiler is connected (always false here).
#[inline(always)]
pub fn connected() -> bool {
    false
}

/// Whether fine-grained zones are enabled (always false here).
#[inline(always)]
pub fn fine() -> bool {
    false
}

/// A zone location placeholder.
pub struct Location;

/// Static location returned by [`location!`].
pub static LOCATION: Location = Location;

/// Marks the end of a frame (no-op).
#[inline(always)]
pub fn frame_mark() {}

/// Names the current thread in the profiler (no-op).
#[inline(always)]
pub fn thread_name(_name: &str) {}

/// Names a title-created thread if it has no name yet (no-op).
#[inline(always)]
pub fn title_thread_name(_name: &str) {}

/// Type-checks unused format arguments (no-op).
#[doc(hidden)]
#[inline(always)]
pub fn __unused(_: std::fmt::Arguments<'_>) {}

/// A no-op timed zone guard.
pub struct Zone;

impl Zone {
    /// A zone that records nothing.
    #[inline(always)]
    pub fn off() -> Zone {
        Zone
    }

    /// A zone at `location` (no-op).
    #[inline(always)]
    pub fn at(_location: &'static Location) -> Zone {
        Zone
    }

    /// A zone with a run-time name (no-op).
    #[inline(always)]
    pub fn named(_name: &str) -> Zone {
        Zone
    }

    /// A fine-grained zone at `location` (no-op).
    #[inline(always)]
    pub fn fine_at(_location: &'static Location) -> Zone {
        Zone
    }

    /// Whether this zone is recorded (always false).
    #[inline(always)]
    pub fn on(&self) -> bool {
        false
    }

    /// Adds text to the zone (no-op).
    #[inline(always)]
    pub fn text(&self, _text: std::fmt::Arguments<'_>) {}

    /// Adds a numeric value to the zone (no-op).
    #[inline(always)]
    pub fn value(&self, _value: u64) {}
}

/// A `&'static Location` for the zone named by the tokens.
#[macro_export]
macro_rules! location {
    ($($tokens:tt)*) => {
        &$crate::LOCATION
    };
}

/// A no-op timed zone starting when the guard is created and ending on drop.
#[macro_export]
macro_rules! zone {
    ($($tokens:tt)*) => {
        $crate::Zone
    };
}

/// Fine-grained variant of [`zone!`] (no-op).
#[macro_export]
macro_rules! zone_fine {
    ($($tokens:tt)*) => {
        $crate::Zone
    };
}

/// Marks the end of a named periodic frame (no-op).
#[macro_export]
macro_rules! frame_mark_named {
    ($($tokens:tt)*) => {};
}

/// Plots a value over time (no-op, arguments are not evaluated).
#[macro_export]
macro_rules! plot {
    ($($tokens:tt)*) => {};
}

/// Writes a line on the timeline (no-op, arguments are not evaluated).
#[macro_export]
macro_rules! message {
    ($($tokens:tt)*) => {};
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zones_and_macros_compile_as_noops() {
        let _zone = larp_tracy::zone!("shader: I/O");
        let _fine = larp_tracy::zone_fine!("list: draw");
        let _with_text = larp_tracy::zone!("dstorage: request", "{} B", 42usize);
        let _fine_text = larp_tracy::zone_fine!("guards: protect", "{}", "block");
        let location = larp_tracy::location!("shader: emit");
        let zone = Zone::at(location);
        zone.text(format_args!("value {}", 7));
        zone.value(7);
        assert!(!zone.on());
        assert!(!Zone::named("runtime").on());
        assert!(!Zone::fine_at(location).on());
        larp_tracy::frame_mark();
        larp_tracy::frame_mark_named!("frame");
        larp_tracy::plot!("fps", 60.0);
        larp_tracy::message!("hello {}", 1);
        larp_tracy::thread_name("worker");
        larp_tracy::title_thread_name("title");
        const { assert!(!ON) };
        assert!(!connected());
        assert!(!fine());
    }

    #[test]
    fn disabled_macro_arguments_are_not_evaluated() {
        let _zone = larp_tracy::zone!("zone", "{}", panic!("must not evaluate"));
        let _fine = larp_tracy::zone_fine!("zone", "{}", panic!("must not evaluate"));
        larp_tracy::plot!("plot", panic!("must not evaluate"));
        larp_tracy::message!("message {}", panic!("must not evaluate"));
    }
}
