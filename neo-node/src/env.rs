//! Process configuration read from the environment (`neo-node` binary owner).
//!
//! Library crates receive explicit config structs or runtime-flag setters
//! instead of reading `std::env::var` directly.

/// Reads `name` as a flag on every call (`1`, `true`, `yes`, `on` case-insensitive).
pub(crate) fn flag(name: &str, default: bool) -> bool {
    raw(name).map_or(default, |value| is_on(&value))
}

/// Whether `name` is set, whatever its value.
pub(crate) fn is_set(name: &str) -> bool {
    std::env::var_os(name).is_some()
}

/// Reads `name` as a decimal integer; `None` when absent or unparsable.
pub(crate) fn parse<T: std::str::FromStr>(name: &str) -> Option<T> {
    raw(name).and_then(|value| value.trim().parse().ok())
}

/// Reads `name` as a trimmed non-empty value; `None` when absent, non-UTF-8 or blank.
pub(crate) fn value(name: &str) -> Option<String> {
    raw(name).and_then(|value| {
        let value = value.trim();
        (!value.is_empty()).then(|| value.to_owned())
    })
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
