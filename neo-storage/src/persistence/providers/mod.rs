/// Hybrid tiered `MDBX` + cold [`static_file`] persistent storage provider and store.
#[cfg(feature = "mdbx")]
pub mod mdbx;
/// Point-in-time snapshot implementation for [`MemoryStore`].
pub mod memory_snapshot;
/// In-memory `Store` implementation backed by a `BTreeMap`.
pub mod memory_store;
/// Provider that creates [`MemoryStore`] instances.
pub mod memory_store_provider;
/// RocksDB-backed persistent storage provider and store implementation.
#[cfg(feature = "rocksdb")]
pub mod rocksdb;
/// Pure Rust segmented append-only flat file cold payload store.
#[cfg(feature = "mdbx")]
pub mod static_file;

#[cfg(feature = "mdbx")]
pub use mdbx::{MdbxConfig, MdbxStoreProvider, MdbxSyncProfile, TieringPolicy};
pub use memory_snapshot::MemorySnapshot;
pub use memory_store::MemoryStore;
pub use memory_store_provider::MemoryStoreProvider;
#[cfg(feature = "rocksdb")]
pub use rocksdb::RocksDBStoreProvider;
