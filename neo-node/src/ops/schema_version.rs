//! Explicit on-disk storage schema version contract (`neo_schema.json`).
//!
//! Guarantees zero-resync `1.x` evolution by recording `(schema_version, backend)`
//! inside the storage directory and failing closed if an older binary opens a
//! directory produced by a newer incompatible schema version.

use anyhow::{Context, Result, bail};
use neo_primitives::durable_fs::write_file_durable;
use serde::{Deserialize, Serialize};
use std::path::Path;

/// Current on-disk storage schema version (`1.x` contract).
pub(crate) const STORAGE_SCHEMA_VERSION: u32 = 1;

/// Metadata filename stored inside each persistent storage directory.
pub(crate) const SCHEMA_METADATA_FILE: &str = "neo_schema.json";

/// Upper bound on `neo_schema.json` reads to guard against malformed huge files.
const MAX_SCHEMA_METADATA_BYTES: u64 = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SchemaMetadata {
    pub(crate) schema_version: u32,
    pub(crate) backend: String,
    pub(crate) node_version: String,
}

/// Normalizes backend aliases (`hybrid`, `tiered-mdbx`) to their physical storage engine name.
fn canonical_backend(raw: &str) -> String {
    let lower = raw.trim().to_ascii_lowercase();
    match lower.as_str() {
        "mdbx" | "hybrid" | "tiered-mdbx" => "mdbx".to_string(),
        _ => lower,
    }
}

/// Validates existing `neo_schema.json` at `dir` (or writes version `1` when absent).
///
/// Fails closed if the on-disk schema version exceeds [`STORAGE_SCHEMA_VERSION`]
/// or if a non-empty marker specifies an incompatible storage backend.
pub(crate) fn check_or_write_schema_metadata(
    dir: &Path,
    backend: &str,
    read_only: bool,
) -> Result<()> {
    let normalized = canonical_backend(backend);
    let path = dir.join(SCHEMA_METADATA_FILE);
    if path.exists() {
        use std::io::Read as _;
        let file = std::fs::File::open(&path)
            .with_context(|| format!("failed to open schema metadata '{}'", path.display()))?;
        let mut raw = Vec::new();
        file.take(MAX_SCHEMA_METADATA_BYTES + 1)
            .read_to_end(&mut raw)
            .with_context(|| format!("failed to read schema metadata '{}'", path.display()))?;
        if raw.len() as u64 > MAX_SCHEMA_METADATA_BYTES {
            bail!(
                "schema metadata '{}' exceeds {MAX_SCHEMA_METADATA_BYTES} bytes",
                path.display()
            );
        }
        let meta: SchemaMetadata = serde_json::from_slice(&raw)
            .with_context(|| format!("corrupt schema metadata '{}'", path.display()))?;
        if meta.schema_version > STORAGE_SCHEMA_VERSION {
            bail!(
                "storage schema version {} at '{}' is newer than supported version {STORAGE_SCHEMA_VERSION}; upgrade neo-node (refusing to delete or downgrade store)",
                meta.schema_version,
                dir.display()
            );
        }
        if canonical_backend(&meta.backend) != normalized {
            bail!(
                "storage backend mismatch at '{}': recorded '{}', configured '{backend}'",
                dir.display(),
                meta.backend
            );
        }
        return Ok(());
    }
    if read_only {
        return Ok(());
    }
    let meta = SchemaMetadata {
        schema_version: STORAGE_SCHEMA_VERSION,
        backend: normalized,
        node_version: env!("CARGO_PKG_VERSION").to_string(),
    };
    let mut encoded = serde_json::to_vec_pretty(&meta)?;
    encoded.push(b'\n');
    write_file_durable(&path, &encoded)
        .with_context(|| format!("failed to write schema metadata '{}'", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_metadata_writes_validates_and_rejects_future_or_mismatched_store() {
        let dir = tempfile::tempdir().expect("tempdir");
        check_or_write_schema_metadata(dir.path(), "mdbx", false).expect("initial write");
        check_or_write_schema_metadata(dir.path(), "mdbx", false).expect("idempotent");
        check_or_write_schema_metadata(dir.path(), "hybrid", true).expect("hybrid alias");
        check_or_write_schema_metadata(dir.path(), "tiered-mdbx", true).expect("tiered-mdbx alias");
        assert!(check_or_write_schema_metadata(dir.path(), "rocksdb", true).is_err());

        let future = SchemaMetadata {
            schema_version: STORAGE_SCHEMA_VERSION + 1,
            backend: "mdbx".to_string(),
            node_version: "9.0.0".to_string(),
        };
        std::fs::write(
            dir.path().join(SCHEMA_METADATA_FILE),
            serde_json::to_vec(&future).unwrap(),
        )
        .expect("write future");
        assert!(check_or_write_schema_metadata(dir.path(), "mdbx", true).is_err());
    }
}
