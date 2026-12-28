//! Operator-pinned `HEIGHT:ROOT` trust anchor for `NCSP v3` import.

use anyhow::{Context, Result, bail};
use neo_primitives::UInt256;

pub(in crate::sync::ncsp) fn parse_trusted_state_root(raw: &str) -> Result<(u32, UInt256)> {
    let raw = raw.trim();
    let Some((height, hash_hex)) = raw.split_once(':') else {
        bail!("trusted state root must be HEIGHT:ROOT");
    };
    let height = height.parse::<u32>().context("trusted state root height")?;
    let hash_hex = hash_hex.trim();
    // `getstateroot` and `UInt256` Display use reversed hex. Accept an optional `0x`.
    let hash = UInt256::parse(hash_hex.trim_start_matches("0x"))
        .or_else(|_| UInt256::parse(hash_hex))
        .map_err(|e| anyhow::anyhow!("trusted state root: {e}"))?;
    Ok((height, hash))
}

static TRUSTED_STATE_ROOT: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Records the operator-pinned state root used by `NCSP v3` import.
pub(crate) fn set_trusted_state_root(value: &str) {
    let trimmed = value.trim();
    if !trimmed.is_empty() {
        let _ = TRUSTED_STATE_ROOT.set(trimmed.to_string());
    }
}

pub(in crate::sync) fn trusted_state_root_from_env() -> Result<Option<(u32, UInt256)>> {
    if let Some(value) = TRUSTED_STATE_ROOT.get() {
        return Ok(Some(parse_trusted_state_root(value)?));
    }
    match std::env::var("NEO_TRUSTED_STATE_ROOT") {
        Ok(value) if !value.trim().is_empty() => Ok(Some(parse_trusted_state_root(&value)?)),
        _ => Ok(None),
    }
}
