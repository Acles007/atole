//! Environment switch parsing ported from `refs/vodka` `larp-core::switch`.
//!
//! ATOLE owns its `ATOLE_*` names and keeps the legacy `LARP_*` names as a
//! compatibility fallback for local bring-up. Switches accept `1/on/true/yes`
//! and `0/off/false/no` (case-insensitive, surrounding whitespace ignored).

use std::ffi::OsStr;

use crate::logging;

/// Reads an environment value, trying `primary` first then `legacy`.
pub fn env_var(primary: &str, legacy: &str) -> Option<std::ffi::OsString> {
    std::env::var_os(primary)
        .filter(|v| !v.is_empty())
        .or_else(|| std::env::var_os(legacy).filter(|v| !v.is_empty()))
}

/// Classifies an environment switch value. Unset/off words are off, on words
/// are on, and any other value reads as on with a warning (matching upstream).
pub fn value_on(name: &str, value: Option<&OsStr>) -> bool {
    match classify(value) {
        SwitchValue::Unset | SwitchValue::Off => false,
        SwitchValue::On => true,
        SwitchValue::Unknown(raw) => {
            logging::warn(format_args!(
                "{name}: {raw:?} is not a switch word, read as on; use 1 or 0"
            ));
            true
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SwitchValue<'a> {
    Unset,
    Off,
    On,
    Unknown(&'a OsStr),
}

fn classify(value: Option<&OsStr>) -> SwitchValue<'_> {
    let Some(value) = value else {
        return SwitchValue::Unset;
    };
    match value.to_string_lossy().trim().to_ascii_lowercase().as_str() {
        "1" | "on" | "true" | "yes" => SwitchValue::On,
        "" | "0" | "off" | "false" | "no" => SwitchValue::Off,
        _ => SwitchValue::Unknown(value),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn on(value: Option<&str>) -> bool {
        value_on("ATOLE_TEST", value.map(OsStr::new))
    }

    #[test]
    fn switch_words_are_trimmed_and_case_insensitive() {
        assert!(!on(None));
        for v in ["0", "", "off", "OFF", "false", " No "] {
            assert!(!on(Some(v)), "{v:?} must be off");
        }
        for v in ["1", "on", "TRUE", " yes ", "2"] {
            assert!(on(Some(v)), "{v:?} must be on");
        }
    }
}
