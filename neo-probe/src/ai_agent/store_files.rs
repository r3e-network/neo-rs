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

/// Discovers all retained generations (`.1` newest first), including past any
/// numbering gap left by an interrupted rotation.
pub(crate) fn discover_generations(path: &Path) -> Vec<PathBuf> {
    let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
        return Vec::new();
    };
    let prefix = format!("{file_name}.");
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let Ok(entries) = std::fs::read_dir(parent) else {
        return Vec::new();
    };
    let mut found: Vec<(u32, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let Some(suffix) = name_str.strip_prefix(&prefix) else {
            continue;
        };
        let Ok(generation) = suffix.parse::<u32>() else {
            continue;
        };
        if generation >= 1 && generation.to_string() == suffix {
            found.push((generation, entry.path()));
        }
    }
    found.sort_by_key(|(generation, _)| *generation);
    found.into_iter().map(|(_, p)| p).collect()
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
    hash.len() == 64
        && hash != "00".repeat(32)
        && hash
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discover_generations_finds_entries_past_gap() {
        let dir = tempfile::tempdir().expect("tempdir");
        let base = dir.path().join("audit.jsonl");
        std::fs::write(&base, b"{}\n").expect("active");
        std::fs::write(generation_path(&base, 2), b"{}\n").expect("gen2");
        std::fs::write(generation_path(&base, 10), b"{}\n").expect("gen10");
        std::fs::write(dir.path().join("audit.jsonl.02"), b"{}\n").expect("non-canonical");
        std::fs::write(dir.path().join("audit.jsonl.bak"), b"{}\n").expect("non-numeric");
        let found = discover_generations(&base);
        assert_eq!(
            found,
            vec![generation_path(&base, 2), generation_path(&base, 10)]
        );
    }

    #[test]
    fn valid_hash_requires_lowercase_hex() {
        assert!(valid_hash(&"a".repeat(64)));
        assert!(!valid_hash(&"A".repeat(64)));
        assert!(!valid_hash(&"0".repeat(64)));
    }
}
