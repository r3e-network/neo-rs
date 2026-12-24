#![deny(unsafe_code)]
//! # Neo Storage
//!
//! Storage traits and types for the Neo blockchain.
//!
//! ## Crate Purpose
//!
//! This crate provides the **single source of truth** for all storage-related
//! functionality in the Neo ecosystem. It includes:
//!
//! - **Storage traits**: `ReadOnlyStore`, `WriteStore`, `Store`, `StoreSnapshot`
//! - **Storage types**: `StorageKey`, `StorageItem`, `SeekDirection`, `TrackState`
//! - **Cache**: `PersistenceDataCache`, `Trackable` for in-memory caching with tracking
//! - **Hash utilities**: C#-compatible xxhash3 implementation for storage keys
//! - **Key building**: Fluent API for constructing storage keys
//!
//! ## Core Components
//!
//! - [`persistence::ReadOnlyStore`]: Read-only storage operations (`try_get`, contains)
//! - [`persistence::WriteStore`]: Write operations (put, delete)
//! - [`persistence::Store`]: Combined read/write interface
//! - [`persistence::StoreSnapshot`]: Point-in-time snapshot with seek/find operations
//! - [`StorageKey`]: Storage key with contract ID and key suffix (C# parity)
//! - [`StorageItem`]: Storage value with constant flag support
//! - [`persistence::PersistenceDataCache`]: In-memory cache with change tracking
//! - [`SeekDirection`]: Forward/Backward iteration direction
//! - [`TrackState`]: Cache tracking states (None, Added, Changed, Deleted, `NotFound`)
//!
//! ## Example
//!
//! ```rust,ignore
//! use neo_storage::{ReadOnlyStore, StorageKey, StorageItem};
//! use neo_primitives::UInt160;
//!
//! fn read_value<S: ReadOnlyStore>(store: &S, key: &StorageKey) -> Option<StorageItem> {
//!     store.try_get(key)
//! }
//!
//! // Create storage key with UInt160
//! let hash = UInt160::zero();
//! let key = StorageKey::create_with_uint160(-1, 0x14, &hash);
//! ```

pub mod error;
pub mod hash_utils;
pub mod key_builder;
/// Persistence traits, caches, snapshots, and storage backends.
pub mod persistence;
pub mod state_reads;
pub mod types;

pub use error::{StorageError, StorageResult};
pub use hash_utils::{
    DEFAULT_XX_HASH3_SEED, default_xx_hash3_seed, hash_code_combine_i32, xx_hash3_32,
};
pub use key_builder::{KeyBuilder, KeyBuilderError};
pub use persistence::data_cache::{DataCacheError, DataCacheResult, Trackable, TrackableEntry};
pub use state_reads::{BlockStateReadsCollector, composite_storage_key};
pub use types::{SeekDirection, StorageItem, StorageKey, TrackState};

/// Implements `Default` for a struct by calling `Self::new()`.
#[macro_export]
macro_rules! impl_default_via_new {
    ($type:ty) => {
        impl Default for $type {
            fn default() -> Self {
                Self::new()
            }
        }
    };
}
