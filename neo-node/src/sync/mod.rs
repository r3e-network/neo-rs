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
pub(crate) mod progress;
#[cfg(any(feature = "full", feature = "mdbx", test))]
pub(crate) mod snapshot_bundle;
pub(crate) mod state_sync_sidecar;
// NeoFS archive block sync; the network code needs the optional `neofs-sync`
// feature, the config section always exists.
#[cfg(feature = "neofs-sync")]
pub(crate) mod neofs_sync;

/// Run the synchronous storage importer outside the async scheduler. A freshly
/// spawned Web/heartbeat task can still be on the calling worker's local queue.
/// Await the entire import (including rollback) before any live service starts.
pub(crate) async fn on_import_worker<T, F>(
    system: &std::sync::Arc<neo_system::NeoSystem>,
    path: &std::path::Path,
    work: F,
) -> anyhow::Result<T>
where
    T: Send + 'static,
    F: FnOnce(&std::sync::Arc<neo_system::NeoSystem>, &std::path::Path) -> anyhow::Result<T>
        + Send
        + 'static,
{
    use anyhow::Context;
    let system = system.clone();
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || work(&system, &path))
        .await
        .context("bootstrap import worker failed")?
}
