//! Local Anvil-style fork/dev sandbox wrapping an in-memory [`NeoSystem`].
//!
//! Provides deterministic local testing primitives (`snapshot`, `revert`,
//! `set_gas_balance`, `impersonate_account`, `mine_empty_block`) strictly
//! isolated from live consensus networks.

#![forbid(unsafe_code)]

use anyhow::{Context, Result, bail};
use neo_execution::native::composition::default_native_services;
use neo_execution::native::ledger_contract::HashOrIndex;
use neo_execution::{ApplicationEngine, GasToken, LedgerContract};
use neo_primitives::{CallFlags, TriggerType, UInt160, UInt256};
use neo_protocol::ProtocolSettings;
use neo_protocol::payloads::{Block as ExecutionBlock, Header as ExecutionHeader};
use neo_protocol::witness::Witness;
use neo_storage::error::StorageResult;
use neo_storage::persistence::StoreCache;
use neo_storage::persistence::providers::MemoryStore;
use neo_storage::persistence::read_only_store::ReadOnlyStoreGeneric;
use neo_storage::persistence::store::Store;
use neo_storage::persistence::store_provider::StoreProvider;
use neo_storage::types::{SeekDirection, StorageItem, StorageKey};
use neo_system::NeoSystem;
use parking_lot::RwLock;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

mod helpers;
mod remote;
mod server;
mod store;
#[cfg(test)]
mod tests;

use remote::RemoteForkSource;
pub use server::run_dev_server;
use store::RemoteLazyForkStore;

/// Maximum upstream JSON-RPC response body accepted by [`RemoteForkSource`] (1 MiB).
pub(crate) const MAX_FORK_RPC_RESPONSE_BYTES: usize = 1024 * 1024;
/// Maximum cached `(contract, keyBase64)` entries retained by [`RemoteForkSource`].
pub(crate) const MAX_FORK_STORAGE_CACHE_ENTRIES: usize = 16_384;
/// Maximum cached `(contract, prefixBase64)` `findstates` scans retained by [`RemoteForkSource`].
pub(crate) const MAX_FORK_FIND_CACHE_ENTRIES: usize = 512;
/// Maximum paginated `findstates` RPC calls performed for a single prefix scan.
pub(crate) const MAX_FORK_FIND_PAGES: usize = 16;
/// Maximum total entries returned from a single upstream `findstates` prefix scan.
pub(crate) const MAX_FORK_FIND_RESULTS: usize = 4_096;
/// Maximum decoded key size accepted by `anvil_setStorageAt` / `anvil_getStorageAt` (64 KiB).
pub(crate) const MAX_SANDBOX_KEY_BYTES: usize = 64 * 1024;
/// Maximum decoded value size accepted by `anvil_setStorageAt` (1 MiB).
pub(crate) const MAX_SANDBOX_VALUE_BYTES: usize = 1024 * 1024;
/// Maximum encoded base64 length corresponding to [`MAX_SANDBOX_KEY_BYTES`].
pub(crate) const MAX_SANDBOX_KEY_B64_LEN: usize = MAX_SANDBOX_KEY_BYTES.div_ceil(3) * 4;
/// Maximum encoded base64 length corresponding to [`MAX_SANDBOX_VALUE_BYTES`].
pub(crate) const MAX_SANDBOX_VALUE_B64_LEN: usize = MAX_SANDBOX_VALUE_BYTES.div_ceil(3) * 4;

struct PreseededStoreProvider(Arc<dyn Store>);

impl std::fmt::Debug for PreseededStoreProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("PreseededStoreProvider").finish()
    }
}

impl StoreProvider for PreseededStoreProvider {
    fn name(&self) -> &str {
        "ForkSandboxMemory"
    }

    fn get_store(&self, _path: &str) -> StorageResult<Arc<dyn Store>> {
        Ok(Arc::clone(&self.0))
    }
}

/// Snapshot identifier returned by [`ForkSandbox::snapshot`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct SnapshotId(pub(crate) u64);

#[derive(Debug, Clone)]
struct SandboxSnapshot {
    entries: Vec<(Vec<u8>, Vec<u8>)>,
    tombstones: BTreeSet<Vec<u8>>,
    impersonated: BTreeSet<UInt160>,
    timestamp_override_ms: Option<u64>,
}

/// In-memory Neo N3 development sandbox for local replay, simulation, and fuzzing.
pub(crate) struct ForkSandbox {
    settings: ProtocolSettings,
    system: Arc<NeoSystem>,
    local: Arc<MemoryStore>,
    tombstones: Arc<RwLock<BTreeSet<Vec<u8>>>>,
    next_snapshot_id: u64,
    snapshots: BTreeMap<SnapshotId, SandboxSnapshot>,
    impersonated: Arc<RwLock<BTreeSet<UInt160>>>,
    timestamp_override_ms: Option<u64>,
    remote: Arc<RwLock<Option<Arc<RemoteForkSource>>>>,
}

impl ForkSandbox {
    /// Starts a fresh in-memory sandbox seeded with the genesis block of `settings`
    /// over a lazy-hydrating [`RemoteLazyForkStore`].
    pub(crate) fn new_in_memory(settings: ProtocolSettings) -> Result<Self> {
        let remote: Arc<RwLock<Option<Arc<RemoteForkSource>>>> = Arc::new(RwLock::new(None));
        let local = Arc::new(MemoryStore::new());
        let tombstones = Arc::new(RwLock::new(BTreeSet::new()));
        let store: Arc<dyn Store> = Arc::new(RemoteLazyForkStore::new(
            Arc::clone(&local),
            Arc::clone(&remote),
            Arc::clone(&tombstones),
        ));
        let system = NeoSystem::new(
            settings.clone(),
            Some(Arc::new(PreseededStoreProvider(store))),
            None,
        )
        .map_err(|e| anyhow::anyhow!(e.to_string()))
        .context("failed to start in-memory fork sandbox")?;
        Ok(Self {
            settings,
            system,
            local,
            tombstones,
            next_snapshot_id: 1,
            snapshots: BTreeMap::new(),
            impersonated: Arc::new(RwLock::new(BTreeSet::new())),
            timestamp_override_ms: None,
            remote,
        })
    }

    /// Attaches an upstream JSON-RPC source for lazy `getstate`/`getstorage` fork hydration
    /// directly behind the live [`ApplicationEngine`] store.
    pub(crate) async fn attach_remote_fork(
        &mut self,
        rpc_url: String,
        pinned_block: Option<u32>,
    ) -> Result<()> {
        let source = Arc::new(RemoteForkSource::new(rpc_url, pinned_block)?);
        if pinned_block.is_some() {
            source.ensure_pinned_state_root_async().await?;
        }
        let native_ids: BTreeSet<i32> = source.remote_hydrated_native_ids().into_iter().collect();
        if !native_ids.is_empty() {
            let mut snap = self.local.snapshot();
            let keys_to_delete: Vec<Vec<u8>> = snap
                .find(None, SeekDirection::Forward)
                .filter_map(|(k, _)| {
                    if k.len() >= 4
                        && let Ok(id_bytes) = <[u8; 4]>::try_from(&k[..4])
                        && native_ids.contains(&i32::from_le_bytes(id_bytes))
                    {
                        Some(k)
                    } else {
                        None
                    }
                })
                .collect();
            if let Some(snap_mut) = Arc::get_mut(&mut snap) {
                for key in keys_to_delete {
                    let _ = snap_mut.delete(key);
                }
                let _ = snap_mut.try_commit();
            }
        }
        *self.remote.write() = Some(source);
        Ok(())
    }

    /// Registers a mapping from numeric `contract_id` to upstream contract hash
    /// so `ApplicationEngine` storage reads lazily hydrate missing slots.
    pub(crate) fn register_remote_contract_id(&self, contract_id: i32, contract_hash: String) {
        if let Some(remote) = self.remote.read().as_ref() {
            remote.register_contract_id(contract_id, contract_hash);
        }
    }

    /// Returns the backing [`NeoSystem`].
    #[must_use]
    pub(crate) fn system(&self) -> &Arc<NeoSystem> {
        &self.system
    }

    /// Returns the current chain tip height.
    #[must_use]
    pub(crate) fn current_height(&self) -> u32 {
        self.system.current_block_index()
    }

    /// Captures a full in-memory checkpoint of store entries and sandbox overrides.
    pub(crate) fn snapshot(&mut self) -> SnapshotId {
        const MAX_SANDBOX_SNAPSHOTS: usize = 64;
        while self.snapshots.len() >= MAX_SANDBOX_SNAPSHOTS {
            let Some(&oldest) = self.snapshots.keys().next() else {
                break;
            };
            self.snapshots.remove(&oldest);
        }
        let snap = self.system.store().snapshot();
        let entries: Vec<(Vec<u8>, Vec<u8>)> = snap.find(None, SeekDirection::Forward).collect();
        let id = SnapshotId(self.next_snapshot_id);
        self.next_snapshot_id = self.next_snapshot_id.saturating_add(1);
        self.snapshots.insert(
            id,
            SandboxSnapshot {
                entries,
                tombstones: self.tombstones.read().clone(),
                impersonated: self.impersonated.read().clone(),
                timestamp_override_ms: self.timestamp_override_ms,
            },
        );
        id
    }

    /// Restores the store, ledger height, native caches, and sandbox overrides
    /// back to `id` by rebuilding a clean [`NeoSystem`] over the snapshot store.
    ///
    /// Invalidates `id` and any newer snapshots created after it, matching
    /// Foundry Anvil `evm_revert` semantics.
    pub(crate) async fn revert(&mut self, id: SnapshotId) -> Result<()> {
        let Some(saved) = self.snapshots.remove(&id) else {
            bail!("unknown or already-reverted sandbox snapshot {}", id.0);
        };
        let newer: Vec<SnapshotId> = self.snapshots.range(id..).map(|(k, _)| *k).collect();
        for key in newer {
            self.snapshots.remove(&key);
        }

        let local = Arc::new(MemoryStore::new());
        let tombstones = Arc::new(RwLock::new(saved.tombstones));
        let restored: Arc<dyn Store> = Arc::new(RemoteLazyForkStore::new(
            Arc::clone(&local),
            Arc::clone(&self.remote),
            Arc::clone(&tombstones),
        ));
        let mut cache = StoreCache::new_from_snapshot(restored.snapshot());
        for (raw_k, raw_v) in saved.entries {
            cache
                .try_add(
                    StorageKey::from_bytes(&raw_k),
                    StorageItem::from_bytes(raw_v),
                )
                .map_err(|e| anyhow::anyhow!(e.to_string()))?;
        }
        cache
            .try_commit()
            .map_err(|e| anyhow::anyhow!(e.to_string()))?;

        let rebuilt = NeoSystem::new(
            self.settings.clone(),
            Some(Arc::new(PreseededStoreProvider(restored))),
            None,
        )
        .map_err(|e| anyhow::anyhow!(e.to_string()))
        .context("failed to rebuild NeoSystem from sandbox snapshot")?;

        let old = std::mem::replace(&mut self.system, rebuilt);
        self.local = local;
        self.tombstones = tombstones;
        let _ = old.shutdown().await;
        *self.impersonated.write() = saved.impersonated;
        self.timestamp_override_ms = saved.timestamp_override_ms;
        Ok(())
    }

    /// Overrides an account's GAS balance (in datoshi) and adjusts `totalSupply`
    /// consistently using [`GasToken`]'s canonical encoding.
    pub(crate) fn set_gas_balance(&self, account: &UInt160, new_balance: i128) -> Result<()> {
        if new_balance < 0 {
            bail!("GAS balance override cannot be negative ({new_balance})");
        }
        let gas = GasToken::new();
        let store = self.system.store();
        let mut cache = StoreCache::new_from_snapshot(store.snapshot());
        let (old_balance, existed) = gas
            .balance_with_presence_i128_snapshot(cache.data_cache(), account)
            .context("existing GAS balance does not fit in i128")?;
        let old_supply = gas
            .total_supply_i128_snapshot(cache.data_cache())
            .context("existing GAS totalSupply does not fit in i128")?;
        let new_supply = old_supply
            .checked_sub(old_balance)
            .and_then(|v| v.checked_add(new_balance))
            .filter(|&v| v >= 0)
            .context("GAS totalSupply overflow while overriding balance")?;

        let (acct_k, acct_v) = GasToken::encode_account_entry_i128(account, new_balance);
        if new_balance == 0 {
            if existed {
                cache
                    .try_delete(acct_k)
                    .map_err(|e| anyhow::anyhow!(e.to_string()))?;
            }
        } else if existed {
            cache
                .try_update(acct_k, acct_v)
                .map_err(|e| anyhow::anyhow!(e.to_string()))?;
        } else {
            cache
                .try_add(acct_k, acct_v)
                .map_err(|e| anyhow::anyhow!(e.to_string()))?;
        }

        let (supply_k, supply_v) = GasToken::encode_total_supply_entry_i128(new_supply);
        if cache.data_cache().try_get_uncached(&supply_k).is_some() {
            cache
                .try_update(supply_k, supply_v)
                .map_err(|e| anyhow::anyhow!(e.to_string()))?;
        } else {
            cache
                .try_add(supply_k, supply_v)
                .map_err(|e| anyhow::anyhow!(e.to_string()))?;
        }
        cache
            .try_commit()
            .map_err(|e| anyhow::anyhow!(e.to_string()))?;
        Ok(())
    }

    /// Reads an account's current GAS balance (in datoshi).
    pub(crate) fn gas_balance(&self, account: &UInt160) -> Option<i128> {
        let store = self.system.store();
        let cache = StoreCache::new_from_snapshot(store.snapshot());
        GasToken::new().balance_of_i128_snapshot(cache.data_cache(), account)
    }

    /// Marks `account` as impersonated inside the sandbox.
    pub(crate) fn impersonate_account(&mut self, account: UInt160) {
        self.impersonated.write().insert(account);
    }

    /// Stops impersonating `account`.
    pub(crate) fn stop_impersonating(&mut self, account: &UInt160) {
        self.impersonated.write().remove(account);
    }

    /// Returns whether `account` is currently impersonated.
    #[must_use]
    pub(crate) fn is_impersonated(&self, account: &UInt160) -> bool {
        self.impersonated.read().contains(account)
    }

    /// Builds the block context seen by `invokescript` (`Runtime.GetTime`, block
    /// index) reflecting the active chain tip and any pending `anvil_setNextBlockTimestamp`
    /// / `anvil_increaseTime` override.
    fn current_persisting_block(&self) -> Option<ExecutionBlock> {
        let store: Arc<dyn Store> = self.system.store();
        let cache = StoreCache::new_from_snapshot(store.snapshot());
        let ledger = LedgerContract::new();
        let tip_hash = ledger.current_hash(&cache).ok()?;
        let tip_block = ledger
            .get_block(&cache, HashOrIndex::Hash(tip_hash))
            .ok()??;
        let header = if let Some(ts) = self.timestamp_override_ms {
            ExecutionHeader::from_parts(
                tip_block.header.version(),
                tip_hash,
                UInt256::zero(),
                ts,
                tip_block.header.nonce(),
                tip_block.header.index().saturating_add(1),
                0,
                *tip_block.header.next_consensus(),
                Witness::empty(),
                None,
            )
        } else {
            tip_block.header.clone()
        };
        Some(ExecutionBlock::from_parts(header, Vec::new()))
    }

    /// Resolves `contract` (numeric id, native contract name, or hash/address)
    /// to `(local_id, canonical_hash)` without triggering upstream RPC hydration.
    fn resolve_contract_ref(&self, contract: &str) -> (Option<i32>, Option<String>) {
        let contract = contract.trim();
        if let Ok(id) = contract.parse::<i32>() {
            let hash = self
                .remote
                .read()
                .as_ref()
                .and_then(|r| r.contract_hash_for_id(id))
                .or_else(|| {
                    neo_execution::native::composition::standard_registry()
                        .contracts()
                        .find(|c| c.id() == id)
                        .map(|c| c.hash().to_string())
                });
            return (Some(id), hash);
        }
        if let Some(native) = neo_execution::native::composition::standard_registry()
            .contracts()
            .find(|c| c.name().eq_ignore_ascii_case(contract))
        {
            return (Some(native.id()), Some(native.hash().to_string()));
        }
        if let Ok(crate::helpers::ParsedIdentifier::Hash160(hash)) =
            crate::helpers::parse_identifier(contract, self.settings.address_version)
        {
            let hash_str = hash.to_string();
            let cm_key = StorageKey::new(
                neo_execution::native::contract_management::ContractManagement::ID,
                neo_execution::native::contract_management::ContractManagement::contract_storage_key(
                    &hash,
                ),
            );
            let id = if let Some(item) = self.local.try_get(&cm_key)
                && let Ok(state) =
                    neo_execution::native::contract_management::ContractManagement::deserialize_contract_state(
                        item.value_bytes().as_ref(),
                    )
            {
                Some(state.id)
            } else if let Some(remote) = self.remote.read().as_ref()
                && let Some(id) = remote.contract_id_for_hash(&hash_str)
            {
                Some(id)
            } else {
                neo_execution::native::composition::standard_registry()
                    .contracts()
                    .find(|c| c.hash() == hash)
                    .map(|c| c.id())
            };
            return (id, Some(hash_str));
        }
        (None, None)
    }

    /// Executes `script` inside a real [`ApplicationEngine`] wired to both the
    /// lazy-hydrating [`RemoteLazyForkStore`] and [`Self::impersonated`] witness overrides.
    #[allow(dead_code)]
    pub(crate) fn invoke_script_local(&self, script_bytes: Vec<u8>) -> Result<serde_json::Value> {
        invoke_script_on_system(
            Arc::clone(&self.system),
            self.settings.clone(),
            Arc::clone(&self.impersonated),
            self.current_persisting_block(),
            script_bytes,
        )
    }

    /// Overrides the timestamp (Unix milliseconds) used by subsequent mined blocks.
    pub(crate) fn set_next_block_timestamp_ms(&mut self, timestamp_ms: u64) {
        self.timestamp_override_ms = Some(timestamp_ms);
    }

    /// Returns the active tip block timestamp (or pending timestamp override) in Unix milliseconds.
    fn current_or_next_timestamp_ms(&self) -> Result<u64> {
        if let Some(override_ts) = self.timestamp_override_ms {
            return Ok(override_ts);
        }
        let store: Arc<dyn Store> = self.system.store();
        let cache = StoreCache::new_from_snapshot(store.snapshot());
        let ledger = LedgerContract::new();
        let prev_hash = ledger
            .current_hash(&cache)
            .context("failed to read current tip hash")?;
        let prev_block = ledger
            .get_block(&cache, HashOrIndex::Hash(prev_hash))
            .context("failed to read tip block")?
            .context("tip block missing from sandbox store")?;
        Ok(prev_block.header.timestamp())
    }

    /// Advances the next mined block's timestamp by `delta_ms` relative to the
    /// current override or chain tip timestamp, returning the resulting timestamp.
    pub(crate) fn increase_time_ms(&mut self, delta_ms: u64) -> Result<u64> {
        let base = self.current_or_next_timestamp_ms()?;
        let next = base
            .checked_add(delta_ms)
            .context("timestamp overflow in anvil_increaseTime")?;
        self.timestamp_override_ms = Some(next);
        Ok(next)
    }

    /// Directly writes or deletes (`None`) a raw storage slot for `contract_id`.
    ///
    /// Checks only `self.local` so local overrides and deletions never issue
    /// unnecessary upstream RPC reads, and records tombstones even when deleting
    /// a remote slot that has not yet been hydrated locally.
    pub(crate) fn set_storage_at(
        &self,
        contract_id: i32,
        key_suffix: Vec<u8>,
        value: Option<Vec<u8>>,
    ) -> Result<()> {
        let store = self.system.store();
        let mut cache = StoreCache::new_from_snapshot(store.snapshot());
        let key = neo_storage::StorageKey::new(contract_id, key_suffix);
        let existed = self.local.try_get(&key).is_some();
        match value {
            Some(bytes) => {
                let item = neo_storage::StorageItem::from_bytes(bytes);
                if existed {
                    cache
                        .try_update(key, item)
                        .map_err(|e| anyhow::anyhow!(e.to_string()))?;
                } else {
                    cache
                        .try_add(key, item)
                        .map_err(|e| anyhow::anyhow!(e.to_string()))?;
                }
                cache
                    .try_commit()
                    .map_err(|e| anyhow::anyhow!(e.to_string()))?;
            }
            None => {
                if existed {
                    cache
                        .try_delete(key)
                        .map_err(|e| anyhow::anyhow!(e.to_string()))?;
                    cache
                        .try_commit()
                        .map_err(|e| anyhow::anyhow!(e.to_string()))?;
                } else {
                    self.tombstones.write().insert(key.to_array());
                }
            }
        }
        Ok(())
    }

    /// Reads a raw storage slot for `contract_id`.
    pub(crate) fn get_storage_at(&self, contract_id: i32, key_suffix: Vec<u8>) -> Option<Vec<u8>> {
        let store = self.system.store();
        let cache = StoreCache::new_from_snapshot(store.snapshot());
        let key = neo_storage::StorageKey::new(contract_id, key_suffix);
        cache
            .data_cache()
            .try_get_uncached(&key)
            .map(|item| item.value_bytes().into_owned())
    }

    /// Mines and persists an empty block advancing the local sandbox height by 1.
    pub(crate) fn mine_empty_block(&mut self) -> Result<u32> {
        let store: Arc<dyn Store> = self.system.store();
        let cache = StoreCache::new_from_snapshot(store.snapshot());
        let ledger = LedgerContract::new();
        let prev_height = ledger
            .current_index(&cache)
            .context("failed to read current tip height")?;
        let prev_hash = ledger
            .current_hash(&cache)
            .context("failed to read current tip hash")?;
        let prev_block = ledger
            .get_block(&cache, HashOrIndex::Hash(prev_hash))
            .context("failed to read previous tip block")?
            .context("previous tip block missing from sandbox store")?;
        let next_height = prev_height
            .checked_add(1)
            .context("sandbox block height overflow")?;
        let next_ts = self
            .timestamp_override_ms
            .take()
            .unwrap_or_else(|| prev_block.header.timestamp().saturating_add(15_000));
        let header = ExecutionHeader::from_parts(
            0,
            prev_hash,
            UInt256::zero(),
            next_ts,
            0,
            next_height,
            0,
            *prev_block.header.next_consensus(),
            Witness::empty(),
            None,
        );
        let block = ExecutionBlock::from_parts(header, Vec::new());
        self.system
            .persist_block_without_runtime_cache(block)
            .map_err(|e| anyhow::anyhow!(e.to_string()))
            .context("failed to persist sandbox empty block")?;
        Ok(next_height)
    }

    /// Parses a `UInt160` account parameter accepting `N...`, `0x` hex, or LE Base64.
    fn parse_account_param(
        &self,
        params: &[serde_json::Value],
        index: usize,
    ) -> std::result::Result<UInt160, (i32, String)> {
        let raw = params
            .get(index)
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| {
                (
                    -32602,
                    format!("missing string account parameter at index {index}"),
                )
            })?;
        match crate::helpers::parse_identifier(raw, self.settings.address_version) {
            Ok(crate::helpers::ParsedIdentifier::Hash160(hash)) => Ok(hash),
            Ok(crate::helpers::ParsedIdentifier::Hash256(_)) => Err((
                -32602,
                "expected UInt160 account hash, got UInt256".to_string(),
            )),
            Err(err) => Err((-32602, err)),
        }
    }

    /// Dispatches one Anvil-style JSON-RPC method against this sandbox.
    pub(crate) async fn dispatch_dev_rpc(
        &mut self,
        method: &str,
        params: &[serde_json::Value],
    ) -> std::result::Result<serde_json::Value, (i32, String)> {
        const MAX_MINE_BATCH: u64 = 1_000;
        match method {
            "getblockcount" => Ok(serde_json::json!(self.current_height().saturating_add(1))),
            "getversion" => {
                let remote = self.remote.read().clone();
                Ok(serde_json::json!({
                    "network": self.settings.network,
                    "useragent": "/neo-rs:dev-sandbox/",
                    "fork_upstream": remote.as_ref().map(|r| r.redacted_url()),
                    "fork_block": remote.as_ref().and_then(|r| r.pinned_block),
                }))
            }
            "invokescript" => {
                let script_b64 = params
                    .first()
                    .and_then(serde_json::Value::as_str)
                    .ok_or_else(|| (-32602, "invokescript expects [scriptBase64]".to_string()))?;
                let script_bytes = neo_cryptography::Base64::decode(script_b64)
                    .map_err(|_| (-32602, "invalid base64 script".to_string()))?;
                let system = Arc::clone(&self.system);
                let settings = self.settings.clone();
                let impersonated = Arc::clone(&self.impersonated);
                let persisting_block = self.current_persisting_block();
                tokio::task::spawn_blocking(move || {
                    invoke_script_on_system(
                        system,
                        settings,
                        impersonated,
                        persisting_block,
                        script_bytes,
                    )
                })
                .await
                .map_err(|e| (-32000, format!("invokescript worker panicked: {e}")))?
                .map_err(|e| (-32000, e.to_string()))
            }
            "fork_registerContractId" => {
                let contract_id = params
                    .first()
                    .and_then(serde_json::Value::as_i64)
                    .and_then(|v| i32::try_from(v).ok())
                    .ok_or_else(|| {
                        (
                            -32602,
                            "fork_registerContractId expects [contractId, contractHash]"
                                .to_string(),
                        )
                    })?;
                let hash = params
                    .get(1)
                    .and_then(serde_json::Value::as_str)
                    .filter(|s| !s.is_empty() && s.len() <= 128)
                    .ok_or_else(|| {
                        (
                            -32602,
                            "fork_registerContractId expects [contractId, contractHash] (non-empty, <= 128 bytes)"
                                .to_string(),
                        )
                    })?;
                self.register_remote_contract_id(contract_id, hash.to_string());
                Ok(serde_json::json!(true))
            }
            "getstorage" => {
                let contract: std::borrow::Cow<'_, str> = match params.first() {
                    Some(serde_json::Value::String(s)) => std::borrow::Cow::Borrowed(s.as_str()),
                    Some(serde_json::Value::Number(n)) => {
                        let id =
                            n.as_i64()
                                .and_then(|v| i32::try_from(v).ok())
                                .ok_or_else(|| {
                                    (
                                        -32602,
                                        "getstorage expects [contract, keyBase64]".to_string(),
                                    )
                                })?;
                        std::borrow::Cow::Owned(id.to_string())
                    }
                    _ => {
                        return Err((
                            -32602,
                            "getstorage expects [contract, keyBase64]".to_string(),
                        ));
                    }
                };
                let key_b64 = params
                    .get(1)
                    .and_then(serde_json::Value::as_str)
                    .ok_or_else(|| {
                        (
                            -32602,
                            "getstorage expects [contract, keyBase64]".to_string(),
                        )
                    })?;
                if key_b64.len() > MAX_SANDBOX_KEY_B64_LEN {
                    return Err((
                        -32602,
                        format!("storage key base64 exceeds {MAX_SANDBOX_KEY_B64_LEN} bytes"),
                    ));
                }
                let key_bytes = neo_cryptography::Base64::decode(key_b64)
                    .map_err(|_| (-32602, "invalid base64 key".to_string()))?;
                if key_bytes.len() > MAX_SANDBOX_KEY_BYTES {
                    return Err((
                        -32602,
                        format!("storage key exceeds {MAX_SANDBOX_KEY_BYTES} bytes"),
                    ));
                }
                // Check local overlay and tombstones first so `anvil_setStorageAt`
                // overrides and deletions stay consistent with `ApplicationEngine`.
                let (contract_id, canonical_hash) = self.resolve_contract_ref(contract.as_ref());
                if let Some(id) = contract_id {
                    let storage_key = StorageKey::new(id, key_bytes);
                    if let Some(item) = self.local.try_get(&storage_key) {
                        return Ok(serde_json::json!(neo_cryptography::Base64::encode(
                            item.value_bytes().as_ref()
                        )));
                    }
                    let raw = storage_key.to_array();
                    if self.tombstones.read().contains(&raw) {
                        return Err((-100, "unknown storage item".to_string()));
                    }
                }
                let Some(remote) = self.remote.read().clone() else {
                    return Err((
                        -100,
                        "unknown storage item (no upstream fork configured)".to_string(),
                    ));
                };
                let upstream_contract = if remote.pinned_block.is_some() {
                    canonical_hash
                        .as_deref()
                        .ok_or_else(|| (-100, "unknown contract".to_string()))?
                } else {
                    canonical_hash.as_deref().unwrap_or(contract.as_ref())
                };
                match remote.fetch_storage_lazy(upstream_contract, key_b64).await {
                    Ok(Some(val)) => Ok(serde_json::json!(val)),
                    Ok(None) => Err((-100, "unknown storage item".to_string())),
                    Err(e) => Err((-32000, e.to_string())),
                }
            }
            "anvil_snapshot" | "evm_snapshot" => {
                let id = self.snapshot();
                Ok(serde_json::json!(id.0))
            }
            "anvil_revert" | "evm_revert" => {
                let id = params
                    .first()
                    .and_then(serde_json::Value::as_u64)
                    .ok_or_else(|| {
                        (
                            -32602,
                            "anvil_revert expects numeric snapshot id".to_string(),
                        )
                    })?;
                self.revert(SnapshotId(id))
                    .await
                    .map_err(|e| (-32602, e.to_string()))?;
                Ok(serde_json::json!(true))
            }
            "anvil_getBlockNumber" => Ok(serde_json::json!(self.current_height())),
            "anvil_getBlockTimestamp" => {
                let ts = self
                    .current_or_next_timestamp_ms()
                    .map_err(|e| (-32000, e.to_string()))?;
                Ok(serde_json::json!(ts))
            }
            "anvil_getBalance" => {
                let acct = self.parse_account_param(params, 0)?;
                let bal = self.gas_balance(&acct).unwrap_or(0);
                Ok(serde_json::json!(bal.to_string()))
            }
            "anvil_setBalance" => {
                let acct = self.parse_account_param(params, 0)?;
                let amount = match params.get(1) {
                    Some(serde_json::Value::String(s)) => s
                        .parse::<i128>()
                        .map_err(|e| (-32602, format!("invalid GAS datoshi amount: {e}")))?,
                    Some(serde_json::Value::Number(n)) => n
                        .as_i64()
                        .map(i128::from)
                        .ok_or_else(|| (-32602, "invalid numeric GAS amount".to_string()))?,
                    _ => {
                        return Err((
                            -32602,
                            "anvil_setBalance expects [account, datoshi]".to_string(),
                        ));
                    }
                };
                self.set_gas_balance(&acct, amount)
                    .map_err(|e| (-32602, e.to_string()))?;
                Ok(serde_json::json!(true))
            }
            "anvil_impersonateAccount" => {
                let acct = self.parse_account_param(params, 0)?;
                self.impersonate_account(acct);
                Ok(serde_json::json!(true))
            }
            "anvil_stopImpersonating" => {
                let acct = self.parse_account_param(params, 0)?;
                self.stop_impersonating(&acct);
                Ok(serde_json::json!(true))
            }
            "anvil_isImpersonated" => {
                let acct = self.parse_account_param(params, 0)?;
                Ok(serde_json::json!(self.is_impersonated(&acct)))
            }
            "anvil_setNextBlockTimestamp" => {
                let ts = params
                    .first()
                    .and_then(serde_json::Value::as_u64)
                    .ok_or_else(|| {
                        (
                            -32602,
                            "anvil_setNextBlockTimestamp expects unix millisecond integer"
                                .to_string(),
                        )
                    })?;
                self.set_next_block_timestamp_ms(ts);
                Ok(serde_json::json!(true))
            }
            "anvil_increaseTime" => {
                let delta = params
                    .first()
                    .and_then(serde_json::Value::as_u64)
                    .ok_or_else(|| {
                        (
                            -32602,
                            "anvil_increaseTime expects millisecond delta integer".to_string(),
                        )
                    })?;
                let next = self
                    .increase_time_ms(delta)
                    .map_err(|e| (-32000, e.to_string()))?;
                Ok(serde_json::json!(next))
            }
            "anvil_setStorageAt" => {
                let contract_id = params
                    .first()
                    .and_then(serde_json::Value::as_i64)
                    .and_then(|v| i32::try_from(v).ok())
                    .ok_or_else(|| {
                        (
                            -32602,
                            "anvil_setStorageAt expects [contractId, keyBase64, valueBase64|null]"
                                .to_string(),
                        )
                    })?;
                let key_b64 = params
                    .get(1)
                    .and_then(serde_json::Value::as_str)
                    .ok_or_else(|| {
                        (
                            -32602,
                            "anvil_setStorageAt expects base64 key as second argument".to_string(),
                        )
                    })?;
                if key_b64.len() > MAX_SANDBOX_KEY_B64_LEN {
                    return Err((
                        -32602,
                        format!("storage key base64 exceeds {MAX_SANDBOX_KEY_B64_LEN} bytes"),
                    ));
                }
                let key_bytes = neo_cryptography::Base64::decode(key_b64)
                    .map_err(|_| (-32602, "invalid base64 key".to_string()))?;
                if key_bytes.len() > MAX_SANDBOX_KEY_BYTES {
                    return Err((
                        -32602,
                        format!("storage key exceeds {MAX_SANDBOX_KEY_BYTES} bytes"),
                    ));
                }
                let val_bytes = match params.get(2) {
                    None | Some(serde_json::Value::Null) => None,
                    Some(serde_json::Value::String(s)) => {
                        if s.len() > MAX_SANDBOX_VALUE_B64_LEN {
                            return Err((
                                -32602,
                                format!(
                                    "storage value base64 exceeds {MAX_SANDBOX_VALUE_B64_LEN} bytes"
                                ),
                            ));
                        }
                        let decoded = neo_cryptography::Base64::decode(s)
                            .map_err(|_| (-32602, "invalid base64 value".to_string()))?;
                        if decoded.len() > MAX_SANDBOX_VALUE_BYTES {
                            return Err((
                                -32602,
                                format!("storage value exceeds {MAX_SANDBOX_VALUE_BYTES} bytes"),
                            ));
                        }
                        Some(decoded)
                    }
                    _ => {
                        return Err((
                            -32602,
                            "anvil_setStorageAt value must be base64 string or null".to_string(),
                        ));
                    }
                };
                self.set_storage_at(contract_id, key_bytes, val_bytes)
                    .map_err(|e| (-32000, e.to_string()))?;
                Ok(serde_json::json!(true))
            }
            "anvil_getStorageAt" => {
                let contract_id = params
                    .first()
                    .and_then(serde_json::Value::as_i64)
                    .and_then(|v| i32::try_from(v).ok())
                    .ok_or_else(|| {
                        (
                            -32602,
                            "anvil_getStorageAt expects [contractId, keyBase64]".to_string(),
                        )
                    })?;
                let key_b64 = params
                    .get(1)
                    .and_then(serde_json::Value::as_str)
                    .ok_or_else(|| {
                        (
                            -32602,
                            "anvil_getStorageAt expects base64 key as second argument".to_string(),
                        )
                    })?;
                if key_b64.len() > MAX_SANDBOX_KEY_B64_LEN {
                    return Err((
                        -32602,
                        format!("storage key base64 exceeds {MAX_SANDBOX_KEY_B64_LEN} bytes"),
                    ));
                }
                let key_bytes = neo_cryptography::Base64::decode(key_b64)
                    .map_err(|_| (-32602, "invalid base64 key".to_string()))?;
                if key_bytes.len() > MAX_SANDBOX_KEY_BYTES {
                    return Err((
                        -32602,
                        format!("storage key exceeds {MAX_SANDBOX_KEY_BYTES} bytes"),
                    ));
                }
                let out = self
                    .get_storage_at(contract_id, key_bytes)
                    .map(neo_cryptography::Base64::encode);
                Ok(serde_json::json!(out))
            }
            "anvil_mine" => {
                let count = params
                    .first()
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(1);
                if count == 0 || count > MAX_MINE_BATCH {
                    return Err((
                        -32602,
                        format!("anvil_mine count must be in 1..={MAX_MINE_BATCH}"),
                    ));
                }
                let mut tip = self.current_height();
                for _ in 0..count {
                    tip = self
                        .mine_empty_block()
                        .map_err(|e| (-32000, e.to_string()))?;
                }
                Ok(serde_json::json!(tip))
            }
            _ => Err((-32601, format!("method not found: {method}"))),
        }
    }
}

pub(crate) fn invoke_script_on_system(
    system: Arc<NeoSystem>,
    settings: ProtocolSettings,
    impersonated: Arc<RwLock<BTreeSet<UInt160>>>,
    persisting_block: Option<ExecutionBlock>,
    script_bytes: Vec<u8>,
) -> Result<serde_json::Value> {
    let store = system.store();
    let snapshot_cache = StoreCache::new_from_snapshot(store.snapshot()).data_cache_arc();
    let mut engine = ApplicationEngine::new(
        TriggerType::APPLICATION,
        None,
        snapshot_cache,
        persisting_block,
        Arc::new(settings),
        20_000_000_000,
        None,
        default_native_services(),
    )
    .map_err(|e| anyhow::anyhow!(e.to_string()))?;
    engine.set_witness_override(Some(Arc::new(move |hash| {
        impersonated.read().contains(hash)
    })));
    engine
        .load_script(script_bytes, CallFlags::ALL, None)
        .map_err(|e| anyhow::anyhow!(e.to_string()))?;
    let _ = engine.execute();
    let state = engine.state();
    let stack: Vec<serde_json::Value> = engine
        .result_stack()
        .iter()
        .map(stack_item_to_json)
        .collect();
    Ok(serde_json::json!({
        "state": format!("{state:?}").to_uppercase(),
        "gasconsumed": engine.gas_consumed().to_string(),
        "exception": engine.fault_exception(),
        "stack": stack,
    }))
}

pub(crate) fn parse_upstream_contract_state(
    obj: &serde_json::Map<String, serde_json::Value>,
) -> Result<neo_execution::contract_state::ContractState> {
    use std::str::FromStr;

    let id = obj
        .get("id")
        .and_then(serde_json::Value::as_i64)
        .and_then(|v| i32::try_from(v).ok())
        .context("upstream getcontractstate missing integer 'id'")?;
    let update_counter = obj
        .get("updatecounter")
        .and_then(serde_json::Value::as_u64)
        .and_then(|v| u16::try_from(v).ok())
        .unwrap_or(0);
    let hash_str = obj
        .get("hash")
        .and_then(serde_json::Value::as_str)
        .context("upstream getcontractstate missing string 'hash'")?;
    let hash = UInt160::from_str(hash_str)
        .map_err(|e| anyhow::anyhow!("invalid contract hash '{hash_str}': {e}"))?;
    let nef_obj = obj
        .get("nef")
        .and_then(serde_json::Value::as_object)
        .context("upstream getcontractstate missing object 'nef'")?;
    let compiler = nef_obj
        .get("compiler")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("fork-hydrated")
        .to_string();
    let source = nef_obj
        .get("source")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .to_string();
    let script_b64 = nef_obj
        .get("script")
        .and_then(serde_json::Value::as_str)
        .context("upstream getcontractstate nef missing base64 'script'")?;
    let script = neo_cryptography::Base64::decode(script_b64)
        .map_err(|e| anyhow::anyhow!("invalid base64 NEF script: {e}"))?;
    let mut nef = neo_execution::contract_state::NefFile::new(compiler, script);
    nef.source = source;
    if let Some(tokens_arr) = nef_obj.get("tokens").and_then(serde_json::Value::as_array) {
        let mut tokens = Vec::with_capacity(tokens_arr.len());
        for token_val in tokens_arr {
            let token = neo_execution::method_token::MethodToken::from_json(token_val)
                .map_err(|e| anyhow::anyhow!("invalid upstream nef method token: {e}"))?;
            tokens.push(token);
        }
        nef.tokens = tokens;
    }
    if let Some(checksum) = nef_obj
        .get("checksum")
        .and_then(serde_json::Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
    {
        nef.checksum = checksum;
    }
    let manifest_obj = obj
        .get("manifest")
        .and_then(serde_json::Value::as_object)
        .context("upstream getcontractstate missing object 'manifest'")?;
    let manifest = neo_execution::manifest::ContractManifest::from_json_object(manifest_obj)
        .map_err(|e| anyhow::anyhow!("invalid upstream contract manifest: {e}"))?;
    Ok(neo_execution::contract_state::ContractState {
        id,
        update_counter,
        hash,
        nef,
        manifest,
    })
}

pub(crate) fn stack_item_to_json(item: &neo_vm::StackItem) -> serde_json::Value {
    match item {
        neo_vm::StackItem::Boolean(b) => serde_json::json!({ "type": "Boolean", "value": b }),
        neo_vm::StackItem::Integer(i) => {
            serde_json::json!({ "type": "Integer", "value": i.to_string() })
        }
        neo_vm::StackItem::ByteString(b) => {
            serde_json::json!({ "type": "ByteString", "value": neo_cryptography::Base64::encode(b) })
        }
        neo_vm::StackItem::Buffer(b) => {
            serde_json::json!({ "type": "Buffer", "value": neo_cryptography::Base64::encode(b.data()) })
        }
        neo_vm::StackItem::Null => serde_json::json!({ "type": "Any" }),
        other => serde_json::json!({ "type": format!("{:?}", other.stack_item_type()) }),
    }
}
