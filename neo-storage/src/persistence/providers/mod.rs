/// Hybrid tiered `MDBX` + cold [`static_file`] persistent storage provider and store.
#[cfg(feature = "mdbx")]
pub mod mdbx;
/// Point-in-time snapshot implementation for [`MemoryStore`].
pub mod memory_snapshot;
/// In-memory `Store` implementation backed by a `BTreeMap`.
pub mod memory_store;
/// Provider that creates [`MemoryStore`] instances.
pub mod memory_store_provider;
/// In-memory overlay and delta-recording stores for isolated range replay.
pub mod overlay_store;
/// Pure Rust segmented append-only flat file cold payload store.
#[cfg(feature = "static-file")]
pub mod static_file;

#[cfg(feature = "mdbx")]
pub use mdbx::{MdbxConfig, MdbxStoreProvider, MdbxSyncProfile, TieringPolicy};
pub use memory_snapshot::MemorySnapshot;
pub use memory_store::MemoryStore;
pub use memory_store_provider::MemoryStoreProvider;
pub use overlay_store::{DeltaRecordingStore, RangeOverlayStore};

/// Memory and disk snapshots can reach the same node-local caches. Allocate
/// their identities in one namespace and disable reuse if it is exhausted.
fn next_store_token() -> usize {
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT_ID: AtomicUsize = AtomicUsize::new(1);
    NEXT_ID
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
        .unwrap_or(0)
}
