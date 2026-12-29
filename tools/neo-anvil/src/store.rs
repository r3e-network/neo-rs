use super::remote::RemoteForkSource;
use neo_primitives::UInt160;
use neo_storage::error::StorageResult;
use neo_storage::persistence::providers::MemoryStore;
use neo_storage::persistence::read_only_store::{ReadOnlyStore, ReadOnlyStoreGeneric};
use neo_storage::persistence::store::{OnNewSnapshotDelegate, Store};
use neo_storage::persistence::store_snapshot::{SnapshotCommitResult, StoreSnapshot};
use neo_storage::persistence::write_store::WriteStore;
use neo_storage::types::{SeekDirection, StorageItem, StorageKey};
use parking_lot::RwLock;
use std::any::Any;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

/// [`Store`] overlay that serves local writes from an in-memory [`MemoryStore`]
/// and lazily hydrates missing storage slots for registered remote contracts
/// directly during `ApplicationEngine` execution.
///
/// Tracks `tombstones` for locally deleted keys so `anvil_setStorageAt(..., null)`
/// and committed `Storage.Delete` calls never resurrect stale upstream values.
pub(super) struct RemoteLazyForkStore {
    local: Arc<MemoryStore>,
    remote: Arc<RwLock<Option<Arc<RemoteForkSource>>>>,
    tombstones: Arc<RwLock<BTreeSet<Vec<u8>>>>,
}

impl RemoteLazyForkStore {
    pub(super) fn new(
        local: Arc<MemoryStore>,
        remote: Arc<RwLock<Option<Arc<RemoteForkSource>>>>,
        tombstones: Arc<RwLock<BTreeSet<Vec<u8>>>>,
    ) -> Self {
        Self {
            local,
            remote,
            tombstones,
        }
    }

    fn fetch_missing_raw(&self, raw_key: &[u8]) -> Option<Vec<u8>> {
        if raw_key.len() < 4 || self.tombstones.read().contains(raw_key) {
            return None;
        }
        let remote = self.remote.read().clone()?;
        let contract_id = i32::from_le_bytes(raw_key[..4].try_into().ok()?);

        // Automatic contract hydration: intercept `ContractManagement` (`id = -1`,
        // prefix `8`, 20-byte `UInt160` hash) misses so `System.Contract.Call`
        // transparently pulls remote NEF + manifest and registers `id -> hash`.
        if contract_id == neo_execution::native::contract_management::ContractManagement::ID
            && raw_key.len() == 25
            && raw_key[4] == neo_execution::native::contract_management::PREFIX_CONTRACT
        {
            let hash = UInt160::from_bytes(&raw_key[5..25]).ok()?;
            let hash_hex = hash.to_string();
            let (hydrated_id, encoded) = match remote.fetch_contract_state_sync(&hash_hex) {
                Ok(Some(pair)) => pair,
                Ok(None) => return None,
                Err(err) => {
                    tracing::warn!(
                        target: "neo::dev",
                        contract = %hash_hex,
                        error = %err,
                        "remote fork contract hydration failed"
                    );
                    return None;
                }
            };
            let mut snap = self.local.snapshot();
            if let Some(snap_mut) = Arc::get_mut(&mut snap) {
                let _ = snap_mut.put(raw_key.to_vec(), encoded.clone());
                let id_key =
                    neo_execution::native::contract_management::ContractManagement::contract_id_key(
                        hydrated_id,
                    );
                let _ = snap_mut.put(id_key.to_array(), hash.to_bytes().clone());
                let _ = snap_mut.try_commit();
            }
            return Some(encoded);
        }

        let contract_hash = remote.contract_hash_for_id(contract_id)?;
        let key_b64 = neo_cryptography::Base64::encode(&raw_key[4..]);
        let val_b64 = match remote.fetch_storage_lazy_sync(&contract_hash, &key_b64) {
            Ok(Some(v)) => v,
            Ok(None) => return None,
            Err(err) => {
                tracing::warn!(
                    target: "neo_anvil",
                    contract = %contract_hash,
                    error = %err,
                    "lazy remote storage fetch failed"
                );
                return None;
            }
        };
        let bytes = neo_cryptography::Base64::decode(&val_b64).ok()?;
        let mut snap = self.local.snapshot();
        if let Some(snap_mut) = Arc::get_mut(&mut snap) {
            let _ = snap_mut.put(raw_key.to_vec(), bytes.clone());
            let _ = snap_mut.try_commit();
        }
        Some(bytes)
    }

    fn fetch_remote_find_entries(&self, raw_prefix: &[u8]) -> Vec<(Vec<u8>, Vec<u8>)> {
        if raw_prefix.len() < 4 {
            return Vec::new();
        }
        let Some(remote) = self.remote.read().clone() else {
            return Vec::new();
        };
        let Ok(id_bytes) = <[u8; 4]>::try_from(&raw_prefix[..4]) else {
            return Vec::new();
        };
        let contract_id = i32::from_le_bytes(id_bytes);
        let Some(contract_hash) = remote.contract_hash_for_id(contract_id) else {
            return Vec::new();
        };
        let suffix_prefix = &raw_prefix[4..];
        match remote.fetch_find_states_sync(&contract_hash, suffix_prefix) {
            Ok(pairs) => pairs
                .into_iter()
                .map(|(k, v)| {
                    let mut full_key = Vec::with_capacity(4 + k.len());
                    full_key.extend_from_slice(&id_bytes);
                    full_key.extend_from_slice(&k);
                    (full_key, v)
                })
                .collect(),
            Err(err) => {
                tracing::warn!(
                    target: "neo::dev",
                    contract = %contract_hash,
                    error = %err,
                    "remote fork findstates failed"
                );
                Vec::new()
            }
        }
    }
}

impl ReadOnlyStoreGeneric<StorageKey, StorageItem> for RemoteLazyForkStore {
    fn try_get(&self, key: &StorageKey) -> Option<StorageItem> {
        if let Some(hit) = self.local.try_get(key) {
            return Some(hit);
        }
        let raw = key.to_array();
        self.fetch_missing_raw(&raw).map(StorageItem::from_bytes)
    }

    fn find(
        &self,
        key_prefix: Option<&StorageKey>,
        direction: SeekDirection,
    ) -> Box<dyn Iterator<Item = (StorageKey, StorageItem)> + '_> {
        let Some(prefix) = key_prefix else {
            return self.local.find(None, direction);
        };
        let raw_prefix = prefix.to_array();
        let remote_entries = self.fetch_remote_find_entries(&raw_prefix);
        if remote_entries.is_empty() {
            return self.local.find(key_prefix, direction);
        }
        let mut merged = BTreeMap::new();
        {
            let tombs = self.tombstones.read();
            for (k, v) in remote_entries {
                if k.starts_with(&raw_prefix) && !tombs.contains(&k) {
                    merged.insert(k, v);
                }
            }
        }
        for (k, v) in self.local.find(key_prefix, SeekDirection::Forward) {
            merged.insert(k.to_array(), v.value_bytes().to_vec());
        }
        let items: Vec<(StorageKey, StorageItem)> = match direction {
            SeekDirection::Forward => merged
                .into_iter()
                .map(|(k, v)| (StorageKey::from_bytes(&k), StorageItem::from_bytes(v)))
                .collect(),
            SeekDirection::Backward => merged
                .into_iter()
                .rev()
                .map(|(k, v)| (StorageKey::from_bytes(&k), StorageItem::from_bytes(v)))
                .collect(),
        };
        Box::new(items.into_iter())
    }
}

impl ReadOnlyStore for RemoteLazyForkStore {}

impl WriteStore<Vec<u8>, Vec<u8>> for RemoteLazyForkStore {
    fn delete(&mut self, key: Vec<u8>) -> StorageResult<()> {
        let mut snap = self.local.snapshot();
        let snap_mut = Arc::get_mut(&mut snap).ok_or_else(|| {
            neo_storage::error::StorageError::InvalidOperation {
                message: "local fork snapshot unexpectedly shared".to_string(),
            }
        })?;
        snap_mut.delete(key.clone())?;
        snap_mut.try_commit()?;
        self.tombstones.write().insert(key);
        Ok(())
    }

    fn put(&mut self, key: Vec<u8>, value: Vec<u8>) -> StorageResult<()> {
        let mut snap = self.local.snapshot();
        let snap_mut = Arc::get_mut(&mut snap).ok_or_else(|| {
            neo_storage::error::StorageError::InvalidOperation {
                message: "local fork snapshot unexpectedly shared".to_string(),
            }
        })?;
        snap_mut.put(key.clone(), value)?;
        snap_mut.try_commit()?;
        self.tombstones.write().remove(&key);
        Ok(())
    }
}

impl Store for RemoteLazyForkStore {
    fn snapshot(&self) -> Arc<dyn StoreSnapshot> {
        Arc::new(RemoteLazyForkSnapshot {
            parent: Arc::new(Self {
                local: Arc::clone(&self.local),
                remote: Arc::clone(&self.remote),
                tombstones: Arc::clone(&self.tombstones),
            }),
            inner: self.local.snapshot(),
            deleted_keys: RwLock::new(BTreeSet::new()),
            written_keys: RwLock::new(BTreeSet::new()),
        })
    }

    fn on_new_snapshot(&self, handler: OnNewSnapshotDelegate) {
        self.local.on_new_snapshot(handler);
    }

    fn is_in_memory(&self) -> bool {
        true
    }

    fn state_generation(&self) -> u64 {
        self.local.state_generation()
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

struct RemoteLazyForkSnapshot {
    parent: Arc<RemoteLazyForkStore>,
    inner: Arc<dyn StoreSnapshot>,
    deleted_keys: RwLock<BTreeSet<Vec<u8>>>,
    written_keys: RwLock<BTreeSet<Vec<u8>>>,
}

impl ReadOnlyStoreGeneric<Vec<u8>, Vec<u8>> for RemoteLazyForkSnapshot {
    fn try_get(&self, key: &Vec<u8>) -> Option<Vec<u8>> {
        self.try_get_bytes(key.as_slice())
    }

    fn find(
        &self,
        key_prefix: Option<&Vec<u8>>,
        direction: SeekDirection,
    ) -> Box<dyn Iterator<Item = (Vec<u8>, Vec<u8>)> + '_> {
        let Some(prefix) = key_prefix else {
            return self.inner.find(None, direction);
        };
        let remote_entries = self.parent.fetch_remote_find_entries(prefix.as_slice());
        if remote_entries.is_empty() {
            return self.inner.find(key_prefix, direction);
        }
        let mut merged = BTreeMap::new();
        {
            let tombs = self.parent.tombstones.read();
            let deleted = self.deleted_keys.read();
            for (k, v) in remote_entries {
                if k.starts_with(prefix.as_slice()) && !tombs.contains(&k) && !deleted.contains(&k)
                {
                    merged.insert(k, v);
                }
            }
        }
        for (k, v) in self.inner.find(key_prefix, SeekDirection::Forward) {
            merged.insert(k, v);
        }
        {
            let deleted = self.deleted_keys.read();
            for key in deleted.iter() {
                merged.remove(key);
            }
        }
        let items: Vec<(Vec<u8>, Vec<u8>)> = match direction {
            SeekDirection::Forward => merged.into_iter().collect(),
            SeekDirection::Backward => merged.into_iter().rev().collect(),
        };
        Box::new(items.into_iter())
    }
}

impl WriteStore<Vec<u8>, Vec<u8>> for RemoteLazyForkSnapshot {
    fn delete(&mut self, key: Vec<u8>) -> StorageResult<()> {
        self.deleted_keys.write().insert(key.clone());
        self.written_keys.write().remove(&key);
        Arc::get_mut(&mut self.inner)
            .ok_or_else(|| neo_storage::error::StorageError::InvalidOperation {
                message: "fork snapshot unexpectedly shared".to_string(),
            })?
            .delete(key)
    }

    fn put(&mut self, key: Vec<u8>, value: Vec<u8>) -> StorageResult<()> {
        self.deleted_keys.write().remove(&key);
        self.written_keys.write().insert(key.clone());
        Arc::get_mut(&mut self.inner)
            .ok_or_else(|| neo_storage::error::StorageError::InvalidOperation {
                message: "fork snapshot unexpectedly shared".to_string(),
            })?
            .put(key, value)
    }
}

impl StoreSnapshot for RemoteLazyForkSnapshot {
    fn try_get_bytes(&self, key: &[u8]) -> Option<Vec<u8>> {
        if let Some(hit) = self.inner.try_get_bytes(key) {
            return Some(hit);
        }
        if self.deleted_keys.read().contains(key) || self.written_keys.read().contains(key) {
            return None;
        }
        self.parent.fetch_missing_raw(key)
    }

    fn store(&self) -> Arc<dyn Store> {
        Arc::clone(&self.parent) as Arc<dyn Store>
    }

    fn try_commit(&mut self) -> SnapshotCommitResult {
        Arc::get_mut(&mut self.inner)
            .ok_or_else(|| neo_storage::error::StorageError::InvalidOperation {
                message: "fork snapshot unexpectedly shared".to_string(),
            })?
            .try_commit()?;
        let written: BTreeSet<Vec<u8>> = std::mem::take(&mut *self.written_keys.write());
        let deleted: BTreeSet<Vec<u8>> = std::mem::take(&mut *self.deleted_keys.write());
        if !written.is_empty() || !deleted.is_empty() {
            let mut tombs = self.parent.tombstones.write();
            for key in written {
                tombs.remove(&key);
            }
            for key in deleted {
                tombs.insert(key);
            }
        }
        Ok(())
    }
}
