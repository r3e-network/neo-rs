//! Chain synchronization, archive import/export, snapshot bundles, and storage backups.

// Consistent storage backups (MDBX + StaticFiles checkpoints of every open store).
pub(crate) mod backup;
pub(crate) mod export_acc;
// NGD data-package fast sync (automatic bootstrap before P2P start).
pub(crate) mod fast_sync;
#[cfg(feature = "full")]
pub(crate) mod import_acc;
// Empty-block write-back planning is pure arithmetic, so it is compiled and
// tested for every feature set; without `full` only its tests read it.
#[cfg_attr(not(feature = "full"), allow(dead_code))]
pub(crate) mod import_batching;
// Without the `full` feature only the stub importer's `ImportSummary` re-export
// reads these observation-only helpers.
#[cfg_attr(not(feature = "full"), allow(dead_code))]
pub(crate) mod import_telemetry;
#[cfg(any(feature = "full", feature = "mdbx", test))]
pub(crate) mod snapshot_bundle;
pub(crate) mod state_sync_sidecar;
// NeoFS archive block sync; the network code needs the optional `neofs-sync`
// feature, the config section always exists.
#[cfg(feature = "neofs-sync")]
pub(crate) mod neofs_sync;

#[cfg(not(feature = "full"))]
#[allow(missing_docs)]
pub(crate) mod import_acc {
    use anyhow::{Result, bail};
    use neo_system::NeoSystem;
    use std::{path::Path, sync::Arc};

    pub(crate) use crate::sync::import_telemetry::ImportSummary;

    pub(crate) fn import_acc_file(
        _system: &Arc<NeoSystem>,
        path: &Path,
        _storage_path: Option<&str>,
    ) -> Result<ImportSummary> {
        bail!(
            "ACC import requires neo-node full feature support: {}",
            path.display()
        )
    }

    pub(crate) fn import_acc_file_with_default_empty_batch(
        system: &Arc<NeoSystem>,
        path: &Path,
        storage_path: Option<&str>,
        _default_empty_batch_size: usize,
    ) -> Result<ImportSummary> {
        import_acc_file(system, path, storage_path)
    }
}
