//! Chain synchronization, archive import/export, snapshot bundles, and storage backups.

// Consistent storage backups (MDBX + StaticFiles checkpoints of every open store).
pub(crate) mod backup;
pub(crate) mod export_acc;
// NGD data-package fast sync (automatic bootstrap before P2P start).
pub(crate) mod fast_sync;
pub(crate) mod import_acc;
// Empty-block write-back planning is pure arithmetic, so it is compiled and
// tested for every feature set.
pub(crate) mod import_batching;
pub(crate) mod import_telemetry;
pub(crate) mod ncsp;
#[cfg(any(feature = "full", feature = "mdbx", test))]
pub(crate) mod snapshot_bundle;
pub(crate) mod state_sync_sidecar;
// NeoFS archive block sync; the network code needs the optional `neofs-sync`
// feature, the config section always exists.
#[cfg(feature = "neofs-sync")]
pub(crate) mod neofs_sync;
