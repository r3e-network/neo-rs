use super::store::Store;
use crate::error::StorageResult;
use std::any::Any;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// One store captured by [`StoreProvider::checkpoint_all`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreCheckpoint {
    /// Name of the directory that holds the copy inside the checkpoint.
    pub name: String,
    /// Path the node opened the store at.
    pub source_path: PathBuf,
    /// Directory that holds the copy.
    pub checkpoint_path: PathBuf,
}

/// A provider used to create Store instances.
pub trait StoreProvider: Send + Sync + Any {
    /// Gets the name of the StoreProvider.
    fn name(&self) -> &str;

    /// Creates a new instance of the Store interface.
    fn get_store(&self, path: &str) -> StorageResult<Arc<dyn Store>>;

    /// Copies every store this provider still has open into `target`.
    ///
    /// Each store lands in its own subdirectory named after the store, in the
    /// order the stores were opened, so the first entry is the primary store.
    /// Stores are copied one after another while the node keeps running, so a
    /// later store may include writes the first one does not. `target` must not
    /// exist; a provider that cannot take checkpoints writes nothing there.
    fn checkpoint_all(&self, target: &Path) -> StorageResult<Vec<StoreCheckpoint>> {
        let _ = target;
        Err(crate::error::StorageError::InvalidOperation {
            message: format!("{} does not support checkpoints", self.name()),
        })
    }
}
