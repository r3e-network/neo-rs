//! TEE/privacy configuration section re-export.
//!
//! `PrivacySection` lives in `crate::config::sections` so TOML configs parse
//! identically (and fail closed if enabled) even when `neo-node` is built
//! without `--features tee`.

pub(crate) use crate::config::PrivacySection;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn privacy_section_debug_redacts_epoch_key() {
        let secret_hex = "deadbeefcafebabe".repeat(4); // 64 hex chars
        let section = PrivacySection {
            enabled: true,
            encryption_mode: "committee_key".to_string(),
            committee_epoch_key_hex: Some(secret_hex.clone()),
            committee_epoch_id: Some(7),
        };

        let rendered = format!("{section:?}");
        assert!(rendered.contains("[REDACTED]"), "unexpected: {rendered}");
        assert!(!rendered.contains(&secret_hex), "secret leaked: {rendered}");
        assert!(rendered.contains("committee_key"), "unexpected: {rendered}");
        assert!(rendered.contains('7'), "unexpected: {rendered}");

        let unset = format!("{:?}", PrivacySection::default());
        assert!(!unset.contains("[REDACTED]"), "unexpected: {unset}");
    }
}
