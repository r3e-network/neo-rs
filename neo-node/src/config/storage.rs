//! Resolve the requested storage engine without opening a database. Used by
//! the live provider selector and by the offline checkpoint inspector.

use anyhow::{Result, bail};

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum StorageBackend {
    Memory,
    #[cfg(feature = "mdbx")]
    Mdbx,
}

/// A storage path by itself does not enable persistence. Keep planning and
/// status checks independent of opening the provider.
pub(crate) fn uses_memory(backend: Option<&str>) -> bool {
    backend.is_none_or(|name| name.is_empty() || name.eq_ignore_ascii_case("memory"))
}

impl StorageBackend {
    pub(crate) fn resolve(backend: Option<&str>) -> Result<Self> {
        if uses_memory(backend) {
            return Ok(Self::Memory);
        }
        let name = backend.unwrap_or_default();
        match name.to_ascii_lowercase().as_str() {
            #[cfg(feature = "mdbx")]
            "mdbx" | "hybrid" | "tiered-mdbx" => Ok(Self::Mdbx),
            #[cfg(not(feature = "mdbx"))]
            "mdbx" | "hybrid" | "tiered-mdbx" => bail!(
                "storage backend '{name}' is unavailable: this binary was built without the \
                 'mdbx' (or 'full') feature. Rebuild with `--features mdbx` or `--features full` or \
                 select another supported backend; refusing to silently fall back to memory"
            ),
            "rocksdb" => bail!(
                "storage backend 'rocksdb' has been retired in favor of the hybrid \
                 MDBX + StaticFileStore backend (`mdbx`). Select 'mdbx' or 'memory'; \
                 refusing to silently fall back to an ephemeral memory store"
            ),
            "leveldb" => bail!(
                "storage backend 'leveldb' is not supported: neo-storage ships no LevelDB \
                 StoreProvider implementation. Supported backends: memory, mdbx/hybrid (mdbx or full)"
            ),
            other => bail!(
                "unknown storage backend: '{other}'. Supported backends: memory, \
                 mdbx/hybrid (mdbx or full)"
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_without_opening_storage() {
        for backend in [None, Some(""), Some("MEMORY")] {
            assert_eq!(
                StorageBackend::resolve(backend).unwrap(),
                StorageBackend::Memory
            );
        }
        for backend in ["mdbx", "Hybrid", "tiered-mdbx"] {
            let result = StorageBackend::resolve(Some(backend));
            #[cfg(feature = "mdbx")]
            assert_eq!(result.unwrap(), StorageBackend::Mdbx);
            #[cfg(not(feature = "mdbx"))]
            assert!(result.unwrap_err().to_string().contains("unavailable"));
        }
        for backend in ["leveldb", "ROCKSDB", " memory ", "unknown"] {
            assert!(StorageBackend::resolve(Some(backend)).is_err());
        }
    }
}
