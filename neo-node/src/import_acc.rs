//! Offline `.acc` block importer.
//!
//! The file format is:
//! - `u32` start index (little-endian)
//! - `u32` block count (little-endian)
//! - repeated `count` times:
//!   - `u32` block byte length
//!   - serialized `Block` payload bytes

use self::{env::import_stop_height_from_env, session::import_acc_file_until};
use anyhow::Result;
use neo_system::NeoSystem;
use std::{path::Path, sync::Arc};

mod checkpoint;
mod env;
mod logs;
mod run;
mod session;

#[cfg(test)]
mod tests;

pub use crate::import_telemetry::ImportSummary;

pub fn import_acc_file(
    system: &Arc<NeoSystem>,
    path: &Path,
    storage_path: Option<&str>,
) -> Result<ImportSummary> {
    import_acc_file_until(system, path, storage_path, import_stop_height_from_env())
}
