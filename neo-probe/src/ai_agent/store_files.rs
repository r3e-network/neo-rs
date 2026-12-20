//! File and hashing helpers shared by the audit, action and durable-action stores.

use neo_cryptography::{Crypto, Hex};
use neo_primitives::time_provider::unix_millis;
use serde::Serialize;
use std::path::{Path, PathBuf};

/// Error surface the rotated-store helpers report through.
///
/// The audit, action and durable-action stores each keep their own error enum,
/// so the helpers name only the failures they can produce rather than forcing
/// one error type on all three.
pub(crate) trait StoreFileError: Sized {
    /// The store's "file or device is unavailable" error.
    fn unavailable() -> Self;

    /// The store's "value could not be serialized" error.
    fn serialization() -> Self;

    /// The store's "rotation options are invalid" error.
    fn invalid_options() -> Self;

    /// The store's "schema version is not supported" error.
    fn unsupported_version(version: u16) -> Self;

    /// The store's "hash chain is broken at sequence" error.
    fn broken(sequence: u64) -> Self;
}

/// Path of a rotated generation, where generation 1 is the most recent archive.
pub(crate) fn generation_path(path: &Path, generation: u32) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(format!(".{generation}"));
    PathBuf::from(name)
}

/// Discovers retained generations (`.1` newest first) with a defensive scan cap.
pub(crate) fn discover_generations(path: &Path) -> Vec<PathBuf> {
    const MAX_GENERATION_SCAN: u32 = 10_000;
    let mut generations = Vec::new();
    for generation in 1..=MAX_GENERATION_SCAN {
        let candidate = generation_path(path, generation);
        if !candidate.exists() {
            break;
        }
        generations.push(candidate);
    }
    generations
}

/// Milliseconds since the Unix epoch, clamped to at least 1.
///
/// Journals use the value as a record timestamp and as a quarantine expiry base,
/// so a clock before the epoch (or a millisecond count that cannot be
/// represented) must still yield a usable, non-zero instant.
pub fn unix_time_ms() -> u64 {
    unix_millis().max(1)
}

/// Lowercase hex of the SHA-256 digest of `bytes`.
pub(crate) fn hex_sha256(bytes: &[u8]) -> String {
    Hex::encode(Crypto::sha256(bytes))
}

/// Hex SHA-256 of the JSON encoding of `value`.
pub(crate) fn hash_json_value<E: StoreFileError>(value: &impl Serialize) -> Result<String, E> {
    let encoded = serde_json::to_vec(value).map_err(|_| E::serialization())?;
    Ok(hex_sha256(&encoded))
}

/// Whether `hash` is 32 bytes rendered as hex and not the all-zero digest.
///
/// Every journal, evidence bundle and probe result carries hashes supplied by
/// peers or callers; the all-zero digest is reserved for "unset" and must never
/// be accepted as a real one.
pub fn valid_hash(hash: &str) -> bool {
    hash.len() == 64 && hash != "00".repeat(32) && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
}
