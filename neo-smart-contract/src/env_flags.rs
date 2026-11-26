use std::sync::OnceLock;

pub fn env_flag_enabled(name: &str, default: bool) -> bool {
    std::env::var(name)
        .ok()
        .map_or(default, |raw| parse_env_flag(&raw))
}

/// Whether native persistence profiling (`NEO_PERSIST_PROFILE`) is enabled.
///
/// Read once per process: the flag is checked for every persisted block and
/// is only ever set before the node starts.
pub fn persist_profile_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| env_flag_enabled("NEO_PERSIST_PROFILE", false))
}

fn parse_env_flag(value: &str) -> bool {
    let trimmed = value.trim();
    ["1", "true", "yes", "on"]
        .iter()
        .any(|truthy| trimmed.eq_ignore_ascii_case(truthy))
}

#[cfg(test)]
mod tests {
    use super::parse_env_flag;

    #[test]
    fn parse_env_flag_accepts_existing_truthy_values() {
        for value in ["1", "true", "TRUE", " yes ", "On"] {
            assert!(parse_env_flag(value));
        }
    }

    #[test]
    fn parse_env_flag_rejects_other_values() {
        for value in ["", "0", "false", "off", "enabled", " true-ish "] {
            assert!(!parse_env_flag(value));
        }
    }
}
