//! Storage configuration helpers and shared enums.

pub use crate::error::{StorageError, StorageResult};
pub use neo_primitives::codec::compression::CompressionAlgorithm;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Compaction strategy for database optimization (matches C# Neo)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CompactionStrategy {
    /// Level-based compaction.
    Level,
    /// Universal compaction.
    Universal,
    /// FIFO compaction.
    Fifo,
}

/// Batch operation for bulk database operations (matches C# Neo)
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BatchOperation {
    /// Insert or update a key-value pair.
    Put {
        /// The key to insert.
        key: Vec<u8>,
        /// The value to store.
        value: Vec<u8>,
    },
    /// Delete a key.
    Delete {
        /// The key to delete.
        key: Vec<u8>,
    },
}

/// Storage configuration (matches C# Neo storage configuration, RocksDB only)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StorageConfig {
    /// Path to the database directory.
    pub path: PathBuf,
    /// Compression algorithm to use.
    pub compression_algorithm: CompressionAlgorithm,
    /// Compaction strategy.
    pub compaction_strategy: CompactionStrategy,
    /// Maximum number of open files.
    pub max_open_files: Option<u32>,
    /// Block cache size in bytes.
    pub cache_size: Option<usize>,
    /// Row cache size in bytes.
    ///
    /// `None` keeps the historical behaviour of deriving the row cache from the
    /// block cache (a quarter of it, clamped to 64-512 MiB). `Some(0)` disables
    /// the row cache entirely, and `Some(bytes)` allocates exactly that many
    /// bytes for it. An explicit value never re-enters the derived clamp: an
    /// operator asking for a size gets that size.
    #[serde(default)]
    pub row_cache_size_bytes: Option<usize>,
    /// Write buffer size in bytes.
    pub write_buffer_size: Option<usize>,
    /// Enable statistics collection.
    pub enable_statistics: bool,
    /// Open database in read-only mode.
    pub read_only: bool,
    /// Optional MDBX maximum virtual map size in bytes.
    #[serde(default)]
    pub mdbx_max_map_size_bytes: Option<usize>,
    /// Optional MDBX map growth step in bytes.
    #[serde(default)]
    pub mdbx_growth_step_bytes: Option<isize>,
    /// Optional MDBX maximum concurrent read transactions.
    #[serde(default)]
    pub mdbx_max_readers: Option<u32>,
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            path: PathBuf::from("./data"),
            compression_algorithm: CompressionAlgorithm::Lz4,
            compaction_strategy: CompactionStrategy::Level,
            max_open_files: Some(1000),
            cache_size: Some(512 * 1024 * 1024), // 512MB block cache
            // Derived from the block cache until an operator sets a size.
            row_cache_size_bytes: None,
            write_buffer_size: Some(256 * 1024 * 1024), // 256MB write buffer (matches build_db_options)
            enable_statistics: false,
            read_only: false,
            mdbx_max_map_size_bytes: None,
            mdbx_growth_step_bytes: None,
            mdbx_max_readers: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{StorageItem, StorageKey};

    // ============================================================================
    // CompressionAlgorithm Tests
    // ============================================================================

    #[test]
    fn compression_algorithm_equality() {
        assert_eq!(CompressionAlgorithm::None, CompressionAlgorithm::None);
        assert_eq!(CompressionAlgorithm::Lz4, CompressionAlgorithm::Lz4);
        assert_eq!(CompressionAlgorithm::Zstd, CompressionAlgorithm::Zstd);
        assert_ne!(CompressionAlgorithm::None, CompressionAlgorithm::Lz4);
    }

    #[test]
    fn compression_algorithm_clone() {
        let algo = CompressionAlgorithm::Zstd;
        let cloned = algo;
        assert_eq!(algo, cloned);
    }

    // ============================================================================
    // CompactionStrategy Tests
    // ============================================================================

    #[test]
    fn compaction_strategy_equality() {
        assert_eq!(CompactionStrategy::Level, CompactionStrategy::Level);
        assert_eq!(CompactionStrategy::Universal, CompactionStrategy::Universal);
        assert_eq!(CompactionStrategy::Fifo, CompactionStrategy::Fifo);
        assert_ne!(CompactionStrategy::Level, CompactionStrategy::Fifo);
    }

    // ============================================================================
    // BatchOperation Tests
    // ============================================================================

    #[test]
    fn batch_operation_put_equality() {
        let op1 = BatchOperation::Put {
            key: vec![1, 2, 3],
            value: vec![4, 5, 6],
        };
        let op2 = BatchOperation::Put {
            key: vec![1, 2, 3],
            value: vec![4, 5, 6],
        };
        assert_eq!(op1, op2);
    }

    #[test]
    fn batch_operation_delete_equality() {
        let op1 = BatchOperation::Delete { key: vec![1, 2, 3] };
        let op2 = BatchOperation::Delete { key: vec![1, 2, 3] };
        assert_eq!(op1, op2);
    }

    #[test]
    fn batch_operation_different_types_not_equal() {
        let put = BatchOperation::Put {
            key: vec![1],
            value: vec![2],
        };
        let delete = BatchOperation::Delete { key: vec![1] };
        assert_ne!(put, delete);
    }

    // ============================================================================
    // StorageConfig Tests
    // ============================================================================

    #[test]
    fn storage_config_default_values() {
        let config = StorageConfig::default();
        assert_eq!(config.path, PathBuf::from("./data"));
        assert_eq!(config.compression_algorithm, CompressionAlgorithm::Lz4);
        assert_eq!(config.compaction_strategy, CompactionStrategy::Level);
        assert_eq!(config.max_open_files, Some(1000));
        assert!(!config.enable_statistics);
        assert!(!config.read_only);
    }

    #[test]
    fn storage_config_default_derives_row_cache() {
        let config = StorageConfig::default();
        assert_eq!(config.cache_size, Some(512 * 1024 * 1024));
        assert!(
            config.row_cache_size_bytes.is_none(),
            "an unset row cache must keep deriving from the block cache"
        );
    }

    #[test]
    fn storage_config_row_cache_survives_serde_roundtrip() {
        for configured in [None, Some(0), Some(256 * 1024 * 1024)] {
            let config = StorageConfig {
                row_cache_size_bytes: configured,
                ..Default::default()
            };
            let serialized = serde_json::to_value(&config).unwrap();
            assert_eq!(
                serialized["row_cache_size_bytes"],
                serde_json::json!(configured)
            );
            let restored: StorageConfig = serde_json::from_value(serialized).unwrap();
            assert_eq!(restored.row_cache_size_bytes, configured);
        }
    }

    #[test]
    fn storage_config_missing_row_cache_deserializes_to_derived_default() {
        // A serialized config written before the knob existed must still load
        // and keep the derived row cache rather than failing on a missing field.
        let mut serialized = serde_json::to_value(StorageConfig::default()).unwrap();
        serialized
            .as_object_mut()
            .unwrap()
            .remove("row_cache_size_bytes");
        let restored: StorageConfig = serde_json::from_value(serialized).unwrap();
        assert!(restored.row_cache_size_bytes.is_none());
    }

    #[test]
    fn storage_config_clone() {
        let config = StorageConfig::default();
        let cloned = config.clone();
        assert_eq!(config.path, cloned.path);
        assert_eq!(config.compression_algorithm, cloned.compression_algorithm);
    }

    #[test]
    fn storage_config_uses_canonical_compression_serde() {
        for (algorithm, name) in [
            (
                neo_primitives::codec::compression::CompressionAlgorithm::None,
                "None",
            ),
            (
                neo_primitives::codec::compression::CompressionAlgorithm::Lz4,
                "Lz4",
            ),
            (
                neo_primitives::codec::compression::CompressionAlgorithm::Zstd,
                "Zstd",
            ),
        ] {
            let config = StorageConfig {
                compression_algorithm: algorithm,
                ..Default::default()
            };
            let serialized = serde_json::to_value(&config).unwrap();
            assert_eq!(serialized["compression_algorithm"], name);
            let restored: StorageConfig = serde_json::from_value(serialized).unwrap();
            let canonical: neo_primitives::codec::compression::CompressionAlgorithm =
                restored.compression_algorithm;
            assert_eq!(canonical, algorithm);
        }
    }

    // ============================================================================
    // StorageKey Tests
    // ============================================================================

    #[test]
    fn storage_key_new_creates_key() {
        let key = StorageKey::new(42, vec![1, 2, 3]);
        assert_eq!(key.id, 42);
        assert_eq!(key.suffix(), &[1, 2, 3]);
    }

    #[test]
    fn storage_key_to_bytes_and_from_bytes_roundtrip() {
        let original = StorageKey::new(12345, vec![0xAB, 0xCD, 0xEF]);
        let bytes = original.to_array();
        let restored = StorageKey::from_bytes(&bytes);

        assert_eq!(original.id, restored.id);
        assert_eq!(original.suffix(), restored.suffix());
    }

    #[test]
    fn storage_key_from_bytes_exact_four_bytes() {
        let bytes = vec![1, 0, 0, 0]; // id = 1 in little-endian
        let key = StorageKey::from_bytes(&bytes);
        assert_eq!(key.id, 1);
        assert!(key.suffix().is_empty());
    }

    #[test]
    fn storage_key_equality() {
        let key1 = StorageKey::new(1, vec![1, 2, 3]);
        let key2 = StorageKey::new(1, vec![1, 2, 3]);
        let key3 = StorageKey::new(2, vec![1, 2, 3]);

        assert_eq!(key1, key2);
        assert_ne!(key1, key3);
    }

    #[test]
    fn storage_key_hash_consistency() {
        use std::collections::HashSet;

        let key1 = StorageKey::new(1, vec![1, 2, 3]);
        let key2 = StorageKey::new(1, vec![1, 2, 3]);

        let mut set = HashSet::new();
        set.insert(key1);
        assert!(set.contains(&key2));
    }

    // ============================================================================
    // StorageItem Tests
    // ============================================================================

    #[test]
    fn storage_item_new_creates_item() {
        let item = StorageItem::from_bytes(vec![1, 2, 3]);
        assert_eq!(item.to_value(), vec![1, 2, 3]);
    }

    #[test]
    fn storage_item_default_is_empty() {
        let item = StorageItem::new();
        assert!(item.to_value().is_empty());
    }

    // ============================================================================
    // StorageError Tests
    // ============================================================================

    #[test]
    fn storage_error_not_found_display() {
        let err = StorageError::KeyNotFound {
            key: "some_key".to_string(),
        };
        assert_eq!(format!("{err}"), "Key not found: some_key");
    }

    #[test]
    fn storage_error_read_only_display() {
        let err = StorageError::ReadOnly;
        assert_eq!(format!("{err}"), "Storage is read-only");
    }

    #[test]
    fn storage_error_other_display() {
        let err = StorageError::InvalidOperation {
            message: "custom error".to_string(),
        };
        assert_eq!(format!("{err}"), "Invalid operation: custom error");
    }
}
