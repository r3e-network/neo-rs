// Copyright (C) 2015-2025 The Neo Project.
// Licensed under the MIT License.

//! Process configuration read from the environment.
//!
//! Every switch in the workspace is spelled one way here. A flag is on when its
//! value is `1`, `true`, `yes` or `on` (case-insensitive, surrounding whitespace
//! ignored) and off for any other value; a number is a decimal integer; an
//! absent or non-UTF-8 value falls back to the default. Free-form values (paths,
//! URLs, account lists, named profiles) belong to the module that defines them.

/// Reads `name` as a flag on every call; see the module docs.
pub fn flag(name: &str, default: bool) -> bool {
    raw(name).map_or(default, |value| is_on(&value))
}

/// Whether `name` is set, whatever its value.
pub fn is_set(name: &str) -> bool {
    std::env::var_os(name).is_some()
}

/// Reads `name` as a decimal integer; `None` when it is absent or unparsable.
pub fn parse<T: std::str::FromStr>(name: &str) -> Option<T> {
    raw(name).and_then(|value| value.trim().parse().ok())
}

/// Reads `name` as a trimmed value; `None` when it is absent, non-UTF-8 or blank.
pub fn value(name: &str) -> Option<String> {
    raw(name).and_then(|value| {
        let value = value.trim();
        (!value.is_empty()).then(|| value.to_owned())
    })
}

/// Reads a flag once per process.
///
/// Most switches are read on a hot path and only ever set before the process
/// starts, so the flag is resolved on first use and cached for the rest of the
/// process. A flag that must follow later environment changes reads
/// [`flag`] directly.
#[macro_export]
macro_rules! process_flag {
    ($name:expr, $default:expr) => {{
        static ENABLED: ::std::sync::OnceLock<bool> = ::std::sync::OnceLock::new();
        *ENABLED.get_or_init(|| $crate::env::flag($name, $default))
    }};
}

/// Whether `name` is set, read once per process; see [`process_flag!`].
#[macro_export]
macro_rules! process_switch {
    ($name:expr) => {{
        static SET: ::std::sync::OnceLock<bool> = ::std::sync::OnceLock::new();
        *SET.get_or_init(|| $crate::env::is_set($name))
    }};
}

fn raw(name: &str) -> Option<String> {
    std::env::var_os(name).and_then(|value| value.into_string().ok())
}

fn is_on(value: &str) -> bool {
    let value = value.trim();
    ["1", "true", "yes", "on"]
        .iter()
        .any(|on| value.eq_ignore_ascii_case(on))
}

#[cfg(test)]
mod tests {
    use super::is_on;

    #[test]
    fn a_flag_is_on_for_every_truthy_spelling() {
        for value in ["1", "true", "TRUE", " yes ", "On"] {
            assert!(is_on(value));
        }
    }

    #[test]
    fn a_flag_is_off_for_anything_else() {
        for value in ["", "0", "false", "off", "enabled", " true-ish "] {
            assert!(!is_on(value));
        }
    }
}
