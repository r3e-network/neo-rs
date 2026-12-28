//! [`StoreProvider`] implementation for the hybrid `MDBX` + `StaticFileStore` engine.

use super::{MdbxConfig, MdbxSyncProfile, TieringPolicy, store::MdbxStore};
use crate::error::{StorageError, StorageResult};
use crate::persistence::{
    storage::StorageConfig,
    store::Store,
    store_provider::{StoreCheckpoint, StoreProvider, StoreSizes},
};
use parking_lot::Mutex;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};

/// Persistent storage provider backed by a hot `MDBX` B+Tree and cold [`StaticFileStore`](super::super::static_file::StaticFileStore) segments.
#[derive(Clone)]
pub struct MdbxStoreProvider {
    config: MdbxConfig,
    opened: Arc<Mutex<Vec<(PathBuf, Weak<MdbxStore>)>>>,
}

impl std::fmt::Debug for MdbxStoreProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MdbxStoreProvider")
            .field("config", &self.config)
            .field(
                "open_stores",
                &self.opened.try_lock().map(|guard| guard.len()),
            )
            .finish_non_exhaustive()
    }
}

impl MdbxStoreProvider {
    /// Creates a provider from an explicit [`MdbxConfig`].
    #[must_use]
    pub fn new(config: MdbxConfig) -> Self {
        Self {
            config,
            opened: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// Creates a provider from shared node [`StorageConfig`] using the hybrid default tiering policy.
    #[must_use]
    pub fn from_storage_config(storage_config: StorageConfig) -> Self {
        Self::new(MdbxConfig::from_storage_config(storage_config))
    }

    /// Overrides the initial durability sync profile.
    #[must_use]
    pub const fn with_sync_profile(mut self, profile: MdbxSyncProfile) -> Self {
        self.config.sync_profile = profile;
        self
    }

    /// Overrides the hot/cold tier routing policy.
    #[must_use]
    pub const fn with_tiering(mut self, tiering: TieringPolicy) -> Self {
        self.config.tiering = tiering;
        self
    }

    fn resolved_path(&self, override_path: &str) -> PathBuf {
        if override_path.is_empty() {
            self.config.storage.path.clone()
        } else {
            PathBuf::from(override_path)
        }
    }

    /// Opens a concrete [`MdbxStore`] handle for callers or tests inspecting tiering telemetry.
    ///
    /// Deduplicates already-open environments by normalized path so libmdbx's
    /// single-open-per-process constraint is respected.
    pub fn open_mdbx_store(&self, path: &str) -> StorageResult<Arc<MdbxStore>> {
        let resolved = self.resolved_path(path);
        let source = absolute_normalized(&resolved);
        let mut opened = self.opened.lock();
        opened.retain(|(_, store)| store.strong_count() > 0);
        if let Some((_, existing)) = opened.iter().find(|(p, _)| *p == source)
            && let Some(store) = existing.upgrade()
        {
            if store.is_read_only() != self.config.storage.read_only {
                return Err(StorageError::invalid_operation(format!(
                    "MDBX store at {} is already open with read_only={} (requested read_only={})",
                    source.display(),
                    store.is_read_only(),
                    self.config.storage.read_only
                )));
            }
            return Ok(store);
        }

        let is_auxiliary_store = !path.is_empty() && resolved != self.config.storage.path;
        let (max_map_size, growth_step) =
            if is_auxiliary_store && self.config.storage.mdbx_max_map_size_bytes.is_none() {
                let lower = resolved.to_string_lossy().to_ascii_lowercase();
                let aux_cap = if lower.contains("consensus") {
                    1024 * 1024 * 1024 // 1 GiB ceiling for consensus recovery log
                } else {
                    64 * 1024 * 1024 * 1024 // 64 GiB ceiling for plugin stores
                };
                let aux_step = if lower.contains("consensus") {
                    4 * 1024 * 1024 // 4 MiB growth step
                } else {
                    64 * 1024 * 1024 // 64 MiB growth step
                };
                (
                    self.config.max_map_size.min(aux_cap),
                    self.config.growth_step.min(aux_step),
                )
            } else {
                (self.config.max_map_size, self.config.growth_step)
            };
        let store_config = MdbxConfig {
            storage: StorageConfig {
                path: resolved,
                ..self.config.storage.clone()
            },
            max_map_size,
            growth_step,
            ..self.config.clone()
        };
        let store = MdbxStore::open_shared(&store_config)?;
        opened.push((source, Arc::downgrade(&store)));
        Ok(store)
    }

    fn live_stores(&self) -> Vec<(PathBuf, Arc<MdbxStore>)> {
        let mut opened = self.opened.lock();
        opened.retain(|(_, store)| store.strong_count() > 0);
        opened
            .iter()
            .filter_map(|(path, store)| store.upgrade().map(|s| (path.clone(), s)))
            .collect()
    }
}

impl StoreProvider for MdbxStoreProvider {
    fn name(&self) -> &str {
        "MdbxStore"
    }

    fn get_store(&self, path: &str) -> StorageResult<Arc<dyn Store>> {
        let store = self.open_mdbx_store(path)?;
        Ok(store)
    }

    fn checkpoint_all(&self, target: &Path) -> StorageResult<Vec<StoreCheckpoint>> {
        let live = self.live_stores();
        if live.is_empty() {
            return Err(StorageError::invalid_operation(
                "MDBX provider has no open store to checkpoint",
            ));
        }
        if target.exists() {
            return Err(StorageError::invalid_operation(format!(
                "checkpoint directory {} already exists",
                target.display()
            )));
        }
        if let Some((source, _)) = live
            .iter()
            .find(|(source, _)| paths_overlap(target, source))
        {
            return Err(StorageError::invalid_operation(format!(
                "checkpoint directory {} overlaps the open store {}",
                target.display(),
                source.display()
            )));
        }

        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(|err| {
                StorageError::io(format!(
                    "failed to create checkpoint parent {}: {err}",
                    parent.display()
                ))
            })?;
        }
        // A competing job may have claimed the name after the preflight.
        fs::create_dir(target).map_err(|err| {
            StorageError::io(format!(
                "failed to create checkpoint directory {}: {err}",
                target.display()
            ))
        })?;

        let mut taken = vec!["backup_manifest".to_string()];
        let mut checkpoints = Vec::with_capacity(live.len());
        for (source, store) in live {
            let name = unique_store_name(&source, &mut taken);
            let checkpoint_path = target.join(&name);
            if let Err(err) = store.checkpoint(&checkpoint_path) {
                if let Err(cleanup) = fs::remove_dir_all(target)
                    && cleanup.kind() != std::io::ErrorKind::NotFound
                {
                    return Err(StorageError::io(format!(
                        "{err}; failed to remove incomplete checkpoint {}: {cleanup}",
                        target.display()
                    )));
                }
                return Err(err);
            }
            checkpoints.push(StoreCheckpoint {
                name,
                source_path: source,
                checkpoint_path,
            });
        }
        Ok(checkpoints)
    }

    fn key_space_sizes(&self, prefix_len: usize) -> StorageResult<Vec<StoreSizes>> {
        let live = self.live_stores();
        if live.is_empty() {
            return Err(StorageError::invalid_operation(
                "MDBX provider has no open store to measure",
            ));
        }
        live.into_iter()
            .map(|(source_path, store)| {
                let report = store.key_space_sizes(prefix_len)?;
                Ok(StoreSizes {
                    source_path,
                    report,
                })
            })
            .collect()
    }
}

fn unique_store_name(source: &Path, taken: &mut Vec<String>) -> String {
    // The manifest uses comma-separated store labels and key=value lines.
    // Keep the original path in store.<label> even when a label needs an alias.
    let base = source
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.contains([',', '=', '\\']) && !name.trim().is_empty())
        .unwrap_or("store");
    let mut candidate = base.to_string();
    let mut suffix = 2;
    while taken
        .iter()
        .any(|name| name.eq_ignore_ascii_case(&candidate))
    {
        candidate = format!("{base}-{suffix}");
        suffix += 1;
    }
    taken.push(candidate.clone());
    candidate
}

fn absolute_normalized(path: &Path) -> PathBuf {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut normalized = PathBuf::new();
    for component in absolute.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if !normalized.pop() {
                    normalized.push(component);
                }
            }
            _ => normalized.push(component),
        }
    }
    normalized
}

fn paths_overlap(target: &Path, store: &Path) -> bool {
    fn components(path: &Path) -> Vec<String> {
        absolute_normalized(path)
            .components()
            .map(|component| {
                let text = component.as_os_str().to_string_lossy().into_owned();
                if cfg!(windows) {
                    text.to_lowercase()
                } else {
                    text
                }
            })
            .collect()
    }
    fn contains(outer: &[String], inner: &[String]) -> bool {
        inner.len() >= outer.len() && inner[..outer.len()] == *outer
    }

    let target = components(target);
    let store = components(store);
    contains(&target, &store) || contains(&store, &target)
}
