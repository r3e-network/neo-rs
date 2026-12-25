//! Offline `.acc` block importer.
//!
//! The file format is:
//! - `u32` start index (little-endian)
//! - `u32` block count (little-endian)
//! - repeated `count` times:
//!   - `u32` block byte length
//!   - serialized `Block` payload bytes

use self::{
    env::import_stop_height_from_env, session::import_acc_file_until_with_default_empty_batch,
};
use anyhow::Result;
use neo_system::NeoSystem;
use std::{path::Path, sync::Arc};

mod checkpoint;
mod env;
mod logs;
pub(crate) mod parallel_replay;
mod run;
mod session;

#[cfg(test)]
mod tests;

pub(crate) use crate::sync::import_telemetry::ImportSummary;

/// Default batch size for production `import_acc_file` invocations (clamped to
/// `MAX_EMPTY_BATCH_SIZE` by `clamp_empty_batch_size` unless overridden via
/// `NEO_IMPORT_EMPTY_BATCH_SIZE`).
const DEFAULT_ACC_BATCH_SIZE: usize = 2048;

pub(crate) fn import_acc_file(
    system: &Arc<NeoSystem>,
    path: &Path,
    storage_path: Option<&str>,
) -> Result<ImportSummary> {
    import_acc_file_until_with_default_empty_batch(
        system,
        path,
        storage_path,
        import_stop_height_from_env(),
        DEFAULT_ACC_BATCH_SIZE,
    )
}

pub(crate) fn import_acc_file_with_default_empty_batch(
    system: &Arc<NeoSystem>,
    path: &Path,
    storage_path: Option<&str>,
    default_empty_batch_size: usize,
) -> Result<ImportSummary> {
    import_acc_file_until_with_default_empty_batch(
        system,
        path,
        storage_path,
        import_stop_height_from_env(),
        default_empty_batch_size,
    )
}
