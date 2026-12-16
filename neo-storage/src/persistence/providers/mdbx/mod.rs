//! Hybrid tiered storage engine combining hot `MDBX` B+Tree state with cold [`StaticFileStore`](super::static_file::StaticFileStore) segments.

mod codec;
mod config;
mod provider;
mod snapshot;
mod store;
#[cfg(test)]
mod tests;

pub use config::{MdbxConfig, MdbxSyncProfile, TieringPolicy};
pub use provider::MdbxStoreProvider;
pub use snapshot::MdbxSnapshot;
pub use store::{MdbxStore, MdbxTierStats};
