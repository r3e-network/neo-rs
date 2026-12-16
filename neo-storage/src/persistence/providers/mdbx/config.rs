//! Configuration types for the hybrid `MDBX` + [`StaticFileStore`] backend.

use crate::persistence::{providers::static_file::StaticFileConfig, storage::StorageConfig};

/// Ledger native contract ID (`-4i32`), encoded in little-endian key prefix order.
const LEDGER_CONTRACT_ID_LE: [u8; 4] = (-4i32).to_le_bytes();
/// `LedgerContract::PREFIX_BLOCK` (`0x05`) followed by 32-byte block hash = 37 bytes total.
const LEDGER_PREFIX_BLOCK: u8 = 0x05;
/// `LedgerContract::PREFIX_TRANSACTION` (`0x0b`) followed by 32-byte tx hash = 37 bytes total.
const LEDGER_PREFIX_TRANSACTION: u8 = 0x0b;

/// Runtime durability profile for the `MDBX` + `StaticFileStore` engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MdbxSyncProfile {
    /// Strict synchronous durability (`MDBX` `SyncMode::Durable` + `sync_data()` on cold files).
    #[default]
    Durable,
    /// Process-crash safe without per-commit fsync (`SyncMode::SafeNoSync`).
    CatchUp,
    /// Maximum bulk-import throughput (`SyncMode::UtterlyNoSync`); call `try_flush_durable` to checkpoint.
    FastSync,
}

/// Controls which key/value pairs are stored inline in `MDBX` versus offloaded to [`StaticFileStore`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TieringPolicy {
    /// Routes immutable cold Ledger blocks/transactions (`>= cold_ledger_min_bytes`) and
    /// any large payload (`>= inline_threshold_bytes`) to [`StaticFileStore`], while keeping
    /// hot mutable state and small MPT nodes inline in the `MDBX` B+Tree.
    HybridDefault {
        /// Minimum payload size in bytes for general values to spill into `StaticFileStore`.
        inline_threshold_bytes: usize,
        /// Minimum payload size in bytes for immutable Ledger block/tx entries to spill into `StaticFileStore`.
        cold_ledger_min_bytes: usize,
    },
    /// Stores every entry inline in `MDBX` without writing to [`StaticFileStore`].
    InlineOnly,
}

impl Default for TieringPolicy {
    fn default() -> Self {
        Self::HybridDefault {
            inline_threshold_bytes: 512,
            cold_ledger_min_bytes: 512,
        }
    }
}

impl TieringPolicy {
    /// Returns `true` when `(key, value)` should be offloaded to the cold [`StaticFileStore`] tier.
    #[must_use]
    pub fn should_offload(&self, key: &[u8], value: &[u8]) -> bool {
        match *self {
            Self::InlineOnly => false,
            Self::HybridDefault {
                inline_threshold_bytes,
                cold_ledger_min_bytes,
            } => {
                value.len() >= inline_threshold_bytes
                    || (is_cold_ledger_key(key) && value.len() >= cold_ledger_min_bytes)
            }
        }
    }
}

/// Returns `true` for immutable historical Ledger block and transaction records (`[-4, 0x05/0x0b, 32B]`).
#[inline]
pub(crate) fn is_cold_ledger_key(key: &[u8]) -> bool {
    key.len() == 37
        && key[..4] == LEDGER_CONTRACT_ID_LE
        && (key[4] == LEDGER_PREFIX_BLOCK || key[4] == LEDGER_PREFIX_TRANSACTION)
}

/// Full configuration for opening a hybrid [`MdbxStore`](super::MdbxStore).
#[derive(Debug, Clone)]
pub struct MdbxConfig {
    /// Shared node storage settings (`path`, `read_only`, etc.).
    pub storage: StorageConfig,
    /// Initial commit durability profile.
    pub sync_profile: MdbxSyncProfile,
    /// Hot/cold tier routing policy.
    pub tiering: TieringPolicy,
    /// Maximum virtual memory map size in bytes for `MDBX`.
    pub max_map_size: usize,
    /// Map growth increment step in bytes.
    pub growth_step: isize,
    /// Maximum concurrent MVCC read transactions allowed.
    pub max_readers: u32,
    /// Optional explicit B+Tree page size in bytes (`None` picks OS page size).
    pub page_size: Option<usize>,
    /// Cold segment configuration for [`StaticFileStore`].
    pub static_file: StaticFileConfig,
}

impl Default for MdbxConfig {
    fn default() -> Self {
        Self::from_storage_config(StorageConfig::default())
    }
}

impl MdbxConfig {
    /// Builds an [`MdbxConfig`] from a shared [`StorageConfig`].
    #[must_use]
    pub fn from_storage_config(storage: StorageConfig) -> Self {
        Self {
            storage,
            sync_profile: MdbxSyncProfile::Durable,
            tiering: TieringPolicy::default(),
            max_map_size: 16 * 1024 * 1024 * 1024, // 16 GiB virtual ceiling
            growth_step: 64 * 1024 * 1024,         // 64 MiB growth step
            max_readers: 512,
            page_size: None,
            static_file: StaticFileConfig::default(),
        }
    }

    /// Sets the [`MdbxSyncProfile`].
    #[must_use]
    pub const fn with_sync_profile(mut self, sync_profile: MdbxSyncProfile) -> Self {
        self.sync_profile = sync_profile;
        self
    }

    /// Sets the [`TieringPolicy`].
    #[must_use]
    pub const fn with_tiering(mut self, tiering: TieringPolicy) -> Self {
        self.tiering = tiering;
        self
    }

    /// Sets the maximum `MDBX` virtual map size in bytes.
    #[must_use]
    pub const fn with_max_map_size(mut self, max_map_size: usize) -> Self {
        self.max_map_size = max_map_size;
        self
    }

    /// Sets the `MDBX` file growth step in bytes.
    #[must_use]
    pub const fn with_growth_step(mut self, growth_step: isize) -> Self {
        self.growth_step = growth_step;
        self
    }

    /// Sets [`StaticFileConfig`] for the cold segment tier.
    #[must_use]
    pub const fn with_static_file_config(mut self, static_file: StaticFileConfig) -> Self {
        self.static_file = static_file;
        self
    }
}
