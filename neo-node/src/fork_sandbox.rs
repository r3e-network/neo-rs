//! Local Anvil-style fork/dev sandbox wrapping an in-memory [`NeoSystem`].
//!
//! Provides deterministic local testing primitives (`snapshot`, `revert`,
//! `set_gas_balance`, `impersonate_account`, `mine_empty_block`) strictly
//! isolated from live consensus networks.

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
use neo_storage::persistence::read_only_store::{ReadOnlyStore, ReadOnlyStoreGeneric};
use neo_storage::types::SeekDirection;
use neo_storage::persistence::store::{OnNewSnapshotDelegate, Store};
use neo_storage::persistence::store_provider::StoreProvider;
use neo_storage::persistence::store_snapshot::{SnapshotCommitResult, StoreSnapshot};
use neo_storage::persistence::write_store::WriteStore;
use neo_storage::types::{StorageItem, StorageKey};
use neo_system::NeoSystem;
use parking_lot::{Mutex, RwLock};
use std::any::Any;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;
use std::sync::mpsc;

/// Maximum upstream JSON-RPC response body accepted by [`RemoteForkSource`] (1 MiB).
const MAX_FORK_RPC_RESPONSE_BYTES: usize = 1024 * 1024;
/// Maximum cached `(contract, keyBase64)` entries retained by [`RemoteForkSource`].
const MAX_FORK_STORAGE_CACHE_ENTRIES: usize = 16_384;
/// Maximum cached `(contract, prefixBase64)` `findstates` scans retained by [`RemoteForkSource`].
const MAX_FORK_FIND_CACHE_ENTRIES: usize = 512;
/// Maximum paginated `findstates` RPC calls performed for a single prefix scan.
const MAX_FORK_FIND_PAGES: usize = 16;
/// Maximum total entries returned from a single upstream `findstates` prefix scan.
const MAX_FORK_FIND_RESULTS: usize = 4_096;
/// Maximum decoded key size accepted by `anvil_setStorageAt` / `anvil_getStorageAt` (64 KiB).
const MAX_SANDBOX_KEY_BYTES: usize = 64 * 1024;
/// Maximum decoded value size accepted by `anvil_setStorageAt` (1 MiB).
const MAX_SANDBOX_VALUE_BYTES: usize = 1024 * 1024;
/// Maximum encoded base64 length corresponding to [`MAX_SANDBOX_KEY_BYTES`].
const MAX_SANDBOX_KEY_B64_LEN: usize = MAX_SANDBOX_KEY_BYTES.div_ceil(3) * 4;
/// Maximum encoded base64 length corresponding to [`MAX_SANDBOX_VALUE_BYTES`].
const MAX_SANDBOX_VALUE_B64_LEN: usize = MAX_SANDBOX_VALUE_BYTES.div_ceil(3) * 4;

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

enum ForkReply {
    Sync(mpsc::SyncSender<Result<serde_json::Value>>),
    Async(tokio::sync::oneshot::Sender<Result<serde_json::Value>>),
}

struct ForkRpcJob {
    method: String,
    params: serde_json::Value,
    reply: ForkReply,
}

struct RemoteForkState {
    pinned_state_root: Option<String>,
    contract_ids: BTreeMap<i32, String>,
    storage_cache: BTreeMap<(String, String), Option<String>>,
    cache_order: VecDeque<(String, String)>,
    find_cache: BTreeMap<(String, String), Vec<(Vec<u8>, Vec<u8>)>>,
    find_cache_order: VecDeque<(String, String)>,
}

impl RemoteForkState {
    fn insert_cached(&mut self, key: (String, String), value: Option<String>) {
        if let Some(existing) = self.storage_cache.get_mut(&key) {
            *existing = value;
            return;
        }
        while self.storage_cache.len() >= MAX_FORK_STORAGE_CACHE_ENTRIES {
            if let Some(evicted) = self.cache_order.pop_front() {
                self.storage_cache.remove(&evicted);
            } else {
                self.storage_cache.clear();
                break;
            }
        }
        self.cache_order.push_back(key.clone());
        self.storage_cache.insert(key, value);
    }

    fn insert_find_cached(&mut self, key: (String, String), entries: Vec<(Vec<u8>, Vec<u8>)>) {
        if let Some(existing) = self.find_cache.get_mut(&key) {
            *existing = entries;
            return;
        }
        while self.find_cache.len() >= MAX_FORK_FIND_CACHE_ENTRIES {
            if let Some(evicted) = self.find_cache_order.pop_front() {
                self.find_cache.remove(&evicted);
            } else {
                self.find_cache.clear();
                break;
            }
        }
        self.find_cache_order.push_back(key.clone());
        self.find_cache.insert(key, entries);
    }
}

/// Dedicated background-thread HTTP JSON-RPC client supporting both sync
/// [`StoreSnapshot`] lazy reads and async `dispatch_dev_rpc` calls without
/// risking deadlocks on single-threaded or multi-threaded Tokio runtimes.
struct RemoteForkSource {
    rpc_url: String,
    pinned_block: Option<u32>,
    tx: Mutex<Option<mpsc::Sender<ForkRpcJob>>>,
    worker: Mutex<Option<std::thread::JoinHandle<()>>>,
    state: Mutex<RemoteForkState>,
}

impl std::fmt::Debug for RemoteForkSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteForkSource")
            .field("rpc_url", &self.rpc_url)
            .field("pinned_block", &self.pinned_block)
            .finish_non_exhaustive()
    }
}

impl Drop for RemoteForkSource {
    fn drop(&mut self) {
        self.tx.lock().take();
        if let Some(handle) = self.worker.lock().take() {
            let _ = handle.join();
        }
    }
}

impl RemoteForkSource {
    fn new(rpc_url: String, pinned_block: Option<u32>) -> Result<Self> {
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .context("failed to build HTTP client for fork RPC upstream")?;
        let url_bg = rpc_url.clone();
        let (tx, rx) = mpsc::channel::<ForkRpcJob>();
        let worker = std::thread::Builder::new()
            .name("neo-fork-rpc".to_string())
            .spawn(move || {
                let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    return;
                };
                rt.block_on(async move {
                    while let Ok(job) = rx.recv() {
                        let res =
                            call_upstream_jsonrpc(&client, &url_bg, &job.method, job.params).await;
                        match job.reply {
                            ForkReply::Sync(tx) => {
                                let _ = tx.send(res);
                            }
                            ForkReply::Async(tx) => {
                                let _ = tx.send(res);
                            }
                        }
                    }
                });
            })
            .context("failed to spawn fork RPC worker thread")?;
        // Pre-seed stateful chain-level native contracts (NeoToken, GasToken, PolicyContract,
        // RoleManagement, OracleContract, Notary, TreasuryContract) because native lookups never
        // pass through `ContractManagement` prefix-`0x08` lazy hydration.
        // Keep `ContractManagement` (handled solely for prefix `0x08` in `fetch_missing_raw`),
        // `LedgerContract` (local sandbox chain height/blocks), and `TemporaryStorage` local-only.
        let mut contract_ids = BTreeMap::new();
        for contract in neo_execution::native::composition::standard_registry().contracts() {
            let id = contract.id();
            if matches!(
                id,
                neo_execution::native::contract_management::ContractManagement::ID
                    | LedgerContract::ID
                    | neo_execution::native::temporary_storage::TemporaryStorage::ID
            ) {
                continue;
            }
            contract_ids.insert(id, contract.hash().to_string());
        }
        Ok(Self {
            rpc_url,
            pinned_block,
            tx: Mutex::new(Some(tx)),
            worker: Mutex::new(Some(worker)),
            state: Mutex::new(RemoteForkState {
                pinned_state_root: None,
                contract_ids,
                storage_cache: BTreeMap::new(),
                cache_order: VecDeque::new(),
                find_cache: BTreeMap::new(),
                find_cache_order: VecDeque::new(),
            }),
        })
    }

    fn call_blocking(&self, method: &str, params: serde_json::Value) -> Result<serde_json::Value> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        let job = ForkRpcJob {
            method: method.to_string(),
            params,
            reply: ForkReply::Sync(reply_tx),
        };
        let tx_guard = self.tx.lock();
        let Some(tx) = tx_guard.as_ref() else {
            bail!("fork RPC worker thread stopped");
        };
        tx.send(job)
            .map_err(|_| anyhow::anyhow!("fork RPC worker disconnected"))?;
        drop(tx_guard);
        let recv = || {
            reply_rx
                .recv()
                .map_err(|_| anyhow::anyhow!("fork RPC worker dropped response"))?
        };
        if tokio::runtime::Handle::try_current()
            .is_ok_and(|h| h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread)
        {
            tokio::task::block_in_place(recv)
        } else {
            recv()
        }
    }

    async fn call_async(
        &self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value> {
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        let job = ForkRpcJob {
            method: method.to_string(),
            params,
            reply: ForkReply::Async(reply_tx),
        };
        {
            let tx_guard = self.tx.lock();
            let Some(tx) = tx_guard.as_ref() else {
                bail!("fork RPC worker thread stopped");
            };
            tx.send(job)
                .map_err(|_| anyhow::anyhow!("fork RPC worker disconnected"))?;
        }
        reply_rx
            .await
            .map_err(|_| anyhow::anyhow!("fork RPC worker dropped response"))?
    }

    /// Resolves and caches the pinned upstream state root via `getstateroot([height])`.
    /// Fails closed if `pinned_block` is configured and the upstream lacks `StateService`.
    fn ensure_pinned_state_root(&self) -> Result<Option<String>> {
        let Some(height) = self.pinned_block else {
            return Ok(None);
        };
        if let Some(root) = self.state.lock().pinned_state_root.clone() {
            return Ok(Some(root));
        }
        let payload = self.call_blocking("getstateroot", serde_json::json!([height]))?;
        Self::parse_and_store_state_root(&self.state, height, &payload)
    }

    async fn ensure_pinned_state_root_async(&self) -> Result<Option<String>> {
        let Some(height) = self.pinned_block else {
            return Ok(None);
        };
        if let Some(root) = self.state.lock().pinned_state_root.clone() {
            return Ok(Some(root));
        }
        let payload = self
            .call_async("getstateroot", serde_json::json!([height]))
            .await?;
        Self::parse_and_store_state_root(&self.state, height, &payload)
    }

    fn parse_and_store_state_root(
        state: &Mutex<RemoteForkState>,
        height: u32,
        payload: &serde_json::Value,
    ) -> Result<Option<String>> {
        if let Some(err) = payload.get("error") {
            bail!(
                "upstream fork RPC refused getstateroot({height}) required for deterministic \
                 pinned_block fork: {err}"
            );
        }
        let root_hash = payload
            .get("result")
            .and_then(|r| r.get("roothash"))
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .with_context(|| {
                format!("upstream getstateroot({height}) missing 'result.roothash'")
            })?;
        state.lock().pinned_state_root = Some(root_hash.clone());
        Ok(Some(root_hash))
    }

    fn register_contract_id(&self, contract_id: i32, contract_hash: String) {
        self.state
            .lock()
            .contract_ids
            .insert(contract_id, contract_hash);
    }

    fn contract_hash_for_id(&self, contract_id: i32) -> Option<String> {
        self.state.lock().contract_ids.get(&contract_id).cloned()
    }

    fn fetch_contract_state_sync(&self, contract_hash_hex: &str) -> Result<Option<(i32, Vec<u8>)>> {
        if let Some(root_hash) = self.ensure_pinned_state_root()? {
            use std::str::FromStr;
            let requested_hash = UInt160::from_str(contract_hash_hex)
                .map_err(|e| anyhow::anyhow!("invalid contract hash '{contract_hash_hex}': {e}"))?;
            let cm_hash =
                neo_execution::native::contract_management::ContractManagement::contract_hash()
                    .to_string();
            let cm_key =
                neo_execution::native::contract_management::ContractManagement::contract_storage_key(
                    &requested_hash,
                );
            let cm_key_b64 = neo_cryptography::Base64::encode(&cm_key);
            let payload = self.call_blocking(
                "getstate",
                serde_json::json!([root_hash, cm_hash, cm_key_b64]),
            )?;
            if payload.get("error").is_some() {
                return Ok(None);
            }
            let Some(val_b64) = payload.get("result").and_then(serde_json::Value::as_str) else {
                return Ok(None);
            };
            let raw_bytes = neo_cryptography::Base64::decode(val_b64).map_err(|e| {
                anyhow::anyhow!("invalid base64 contract state from pinned getstate: {e}")
            })?;
            let contract =
                neo_execution::native::contract_management::ContractManagement::deserialize_contract_state(
                    &raw_bytes,
                )
                .map_err(|e| anyhow::anyhow!("failed decoding pinned contract state: {e}"))?;
            if contract.hash != requested_hash {
                bail!(
                    "pinned getstate contract hash mismatch: expected {requested_hash}, got {}",
                    contract.hash
                );
            }
            let encoded = contract
                .serialize_binary_stack_value(&neo_vm::ExecutionEngineLimits::default())
                .map_err(|e| anyhow::anyhow!("failed serializing hydrated contract state: {e}"))?;
            let id = contract.id;
            self.register_contract_id(id, contract.hash.to_string());
            return Ok(Some((id, encoded)));
        }

        let payload =
            self.call_blocking("getcontractstate", serde_json::json!([contract_hash_hex]))?;
        if payload.get("error").is_some() {
            return Ok(None);
        }
        let Some(result) = payload.get("result").and_then(serde_json::Value::as_object) else {
            return Ok(None);
        };
        let contract = parse_upstream_contract_state(result)?;
        let encoded = contract
            .serialize_binary_stack_value(&neo_vm::ExecutionEngineLimits::default())
            .map_err(|e| anyhow::anyhow!("failed serializing hydrated contract state: {e}"))?;
        let id = contract.id;
        self.register_contract_id(id, contract.hash.to_string());
        Ok(Some((id, encoded)))
    }

    fn resolve_root_hash_for_find(&self) -> Result<Option<String>> {
        if let Some(root) = self.ensure_pinned_state_root()? {
            return Ok(Some(root));
        }
        // Unpinned live fork: query the latest validated/local state root ephemerally
        // without pinning `storage_cache` or `getstorage` calls to it.
        let height_payload = match self.call_blocking("getstateheight", serde_json::json!([])) {
            Ok(p) if p.get("error").is_none() => p,
            _ => return Ok(None),
        };
        let Some(result) = height_payload.get("result") else {
            return Ok(None);
        };
        let height = result
            .get("validatedrootindex")
            .and_then(serde_json::Value::as_u64)
            .or_else(|| {
                result
                    .get("localrootindex")
                    .and_then(serde_json::Value::as_u64)
            });
        let Some(height) = height.and_then(|h| u32::try_from(h).ok()) else {
            return Ok(None);
        };
        let root_payload = self.call_blocking("getstateroot", serde_json::json!([height]))?;
        if root_payload.get("error").is_some() {
            return Ok(None);
        }
        Ok(root_payload
            .get("result")
            .and_then(|r| r.get("roothash"))
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string))
    }

    fn fetch_find_states_sync(
        &self,
        contract_hash: &str,
        prefix: &[u8],
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        if contract_hash.len() > 128 {
            bail!("contract identifier exceeds 128 bytes");
        }
        if prefix.len() > MAX_SANDBOX_KEY_BYTES {
            bail!("storage prefix exceeds {MAX_SANDBOX_KEY_BYTES} bytes");
        }
        let prefix_b64 = neo_cryptography::Base64::encode(prefix);
        let cache_key = (contract_hash.to_string(), prefix_b64.clone());
        if self.pinned_block.is_some()
            && let Some(cached) = self.state.lock().find_cache.get(&cache_key)
        {
            return Ok(cached.clone());
        }
        let Some(root_hash) = self.resolve_root_hash_for_find()? else {
            return Ok(Vec::new());
        };
        let mut collected = Vec::new();
        let mut start_b64: Option<String> = None;
        for _page in 0..MAX_FORK_FIND_PAGES {
            let params = match &start_b64 {
                None => serde_json::json!([root_hash, contract_hash, prefix_b64]),
                Some(cursor) => serde_json::json!([root_hash, contract_hash, prefix_b64, cursor]),
            };
            let payload = self.call_blocking("findstates", params)?;
            if let Some(err) = payload.get("error") {
                bail!("upstream findstates failed for {contract_hash}: {err}");
            }
            let Some(result) = payload.get("result").and_then(serde_json::Value::as_object) else {
                bail!("upstream findstates missing 'result' object for {contract_hash}");
            };
            let truncated = result
                .get("truncated")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            let mut last_key_b64: Option<String> = None;
            let mut hit_cap = false;
            if let Some(entries) = result.get("results").and_then(serde_json::Value::as_array) {
                for entry in entries {
                    let Some(obj) = entry.as_object() else {
                        continue;
                    };
                    let (Some(k_b64), Some(v_b64)) = (
                        obj.get("key").and_then(serde_json::Value::as_str),
                        obj.get("value").and_then(serde_json::Value::as_str),
                    ) else {
                        continue;
                    };
                    // Neo `findstates` `from` cursor is inclusive; skip the already-collected
                    // boundary key on subsequent pages so pagination never duplicates or stalls.
                    if start_b64.as_deref() == Some(k_b64) {
                        last_key_b64 = Some(k_b64.to_string());
                        continue;
                    }
                    let Ok(k_bytes) = neo_cryptography::Base64::decode(k_b64) else {
                        continue;
                    };
                    let Ok(v_bytes) = neo_cryptography::Base64::decode(v_b64) else {
                        continue;
                    };
                    last_key_b64 = Some(k_b64.to_string());
                    collected.push((k_bytes, v_bytes));
                    if collected.len() >= MAX_FORK_FIND_RESULTS {
                        tracing::warn!(
                            target: "neo::dev",
                            contract = %contract_hash,
                            limit = MAX_FORK_FIND_RESULTS,
                            "remote fork findstates hit result safety cap"
                        );
                        hit_cap = true;
                        break;
                    }
                }
            }
            if hit_cap || !truncated {
                break;
            }
            match last_key_b64 {
                Some(next) if start_b64.as_deref() != Some(next.as_str()) => {
                    start_b64 = Some(next);
                }
                _ => {
                    tracing::warn!(
                        target: "neo::dev",
                        contract = %contract_hash,
                        "remote fork findstates stopped because pagination cursor did not advance"
                    );
                    break;
                }
            }
        }
        if self.pinned_block.is_some() {
            self.state
                .lock()
                .insert_find_cached(cache_key, collected.clone());
        }
        Ok(collected)
    }

    fn fetch_storage_lazy_sync(&self, contract: &str, key_b64: &str) -> Result<Option<String>> {
        if contract.len() > 128 {
            bail!("contract identifier exceeds 128 bytes");
        }
        if key_b64.len() > MAX_SANDBOX_KEY_B64_LEN {
            bail!("storage key base64 exceeds {MAX_SANDBOX_KEY_B64_LEN} bytes");
        }
        let cache_key = (contract.to_string(), key_b64.to_string());
        if let Some(cached) = self.state.lock().storage_cache.get(&cache_key) {
            return Ok(cached.clone());
        }
        let payload = if let Some(root_hash) = self.ensure_pinned_state_root()? {
            self.call_blocking(
                "getstate",
                serde_json::json!([root_hash, contract, key_b64]),
            )?
        } else {
            self.call_blocking("getstorage", serde_json::json!([contract, key_b64]))?
        };
        let fetched = if payload.get("error").is_some() {
            None
        } else {
            payload
                .get("result")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
        };
        self.state.lock().insert_cached(cache_key, fetched.clone());
        Ok(fetched)
    }

    async fn fetch_storage_lazy(&self, contract: &str, key_b64: &str) -> Result<Option<String>> {
        if contract.len() > 128 {
            bail!("contract identifier exceeds 128 bytes");
        }
        if key_b64.len() > MAX_SANDBOX_KEY_B64_LEN {
            bail!("storage key base64 exceeds {MAX_SANDBOX_KEY_B64_LEN} bytes");
        }
        let cache_key = (contract.to_string(), key_b64.to_string());
        if let Some(cached) = self.state.lock().storage_cache.get(&cache_key) {
            return Ok(cached.clone());
        }
        let payload = if let Some(root_hash) = self.ensure_pinned_state_root_async().await? {
            self.call_async(
                "getstate",
                serde_json::json!([root_hash, contract, key_b64]),
            )
            .await?
        } else {
            self.call_async("getstorage", serde_json::json!([contract, key_b64]))
                .await?
        };
        let fetched = if payload.get("error").is_some() {
            None
        } else {
            payload
                .get("result")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
        };
        self.state.lock().insert_cached(cache_key, fetched.clone());
        Ok(fetched)
    }
}

async fn call_upstream_jsonrpc(
    client: &reqwest::Client,
    rpc_url: &str,
    method: &str,
    params: serde_json::Value,
) -> Result<serde_json::Value> {
    let body = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": method,
        "params": params,
    });
    let mut resp = client
        .post(rpc_url)
        .json(&body)
        .send()
        .await
        .with_context(|| format!("upstream fork RPC failed for {method}"))?;
    let status = resp.status();
    if !status.is_success() {
        bail!("upstream fork RPC returned HTTP {status} for {method}");
    }
    let mut raw = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .context("failed reading upstream fork RPC response body")?
    {
        if raw.len().saturating_add(chunk.len()) > MAX_FORK_RPC_RESPONSE_BYTES {
            bail!("upstream fork RPC response exceeds {MAX_FORK_RPC_RESPONSE_BYTES} bytes");
        }
        raw.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&raw).context("invalid JSON returned by upstream fork RPC")
}

/// [`Store`] overlay that serves local writes from an in-memory [`MemoryStore`]
/// and lazily hydrates missing storage slots for registered remote contracts
/// directly during `ApplicationEngine` execution.
///
/// Tracks `tombstones` for locally deleted keys so `anvil_setStorageAt(..., null)`
/// and committed `Storage.Delete` calls never resurrect stale upstream values.
struct RemoteLazyForkStore {
    local: Arc<MemoryStore>,
    remote: Arc<RwLock<Option<Arc<RemoteForkSource>>>>,
    tombstones: Arc<RwLock<BTreeSet<Vec<u8>>>>,
}

impl RemoteLazyForkStore {
    fn new(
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
                let _ = snap_mut.put(id_key.to_array(), hash.to_bytes().to_vec());
                let _ = snap_mut.try_commit();
            }
            return Some(encoded);
        }

        let contract_hash = remote.contract_hash_for_id(contract_id)?;
        let key_b64 = neo_cryptography::Base64::encode(&raw_key[4..]);
        let val_b64 = remote
            .fetch_storage_lazy_sync(&contract_hash, &key_b64)
            .ok()??;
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
    pub(crate) fn attach_remote_fork(
        &mut self,
        rpc_url: String,
        pinned_block: Option<u32>,
    ) -> Result<()> {
        let source = Arc::new(RemoteForkSource::new(rpc_url, pinned_block)?);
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

    /// Resolves `contract` (hash/address or numeric id) strictly against the local
    /// sandbox overlay without triggering upstream RPC hydration.
    fn resolve_local_contract_id(&self, contract: &str) -> Option<i32> {
        if let Ok(id) = contract.parse::<i32>() {
            return Some(id);
        }
        if let Ok(crate::input_format::ParsedIdentifier::Hash160(hash)) =
            crate::input_format::parse_identifier(contract, self.settings.address_version)
        {
            let cm_key = StorageKey::new(
                neo_execution::native::contract_management::ContractManagement::ID,
                neo_execution::native::contract_management::ContractManagement::contract_storage_key(
                    &hash,
                ),
            );
            let item = self.local.try_get(&cm_key)?;
            let state =
                neo_execution::native::contract_management::ContractManagement::deserialize_contract_state(
                    item.value_bytes().as_ref(),
                )
                .ok()?;
            return Some(state.id);
        }
        None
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
        match crate::input_format::parse_identifier(raw, self.settings.address_version) {
            Ok(crate::input_format::ParsedIdentifier::Hash160(hash)) => Ok(hash),
            Ok(crate::input_format::ParsedIdentifier::Hash256(_)) => Err((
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
                    "fork_upstream": remote.as_ref().map(|r| &r.rpc_url),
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
                let contract = params
                    .first()
                    .and_then(serde_json::Value::as_str)
                    .ok_or_else(|| {
                        (
                            -32602,
                            "getstorage expects [contract, keyBase64]".to_string(),
                        )
                    })?;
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
                if let Some(contract_id) = self.resolve_local_contract_id(contract) {
                    let storage_key = StorageKey::new(contract_id, key_bytes);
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
                match remote.fetch_storage_lazy(contract, key_b64).await {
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

fn invoke_script_on_system(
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

fn parse_upstream_contract_state(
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

fn stack_item_to_json(item: &neo_vm::StackItem) -> serde_json::Value {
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

/// Runs the local in-memory `neo-node dev` (or `neo-node fork`) JSON-RPC sandbox until interrupted.
pub(crate) async fn run_dev_server(
    bind: &str,
    port: u16,
    network: &str,
    fork_rpc: Option<&str>,
    fork_block: Option<u32>,
) -> Result<()> {
    use axum::Router;
    use axum::extract::{DefaultBodyLimit, State};
    use axum::response::Json;
    use axum::routing::post;

    let settings = match network.to_ascii_lowercase().as_str() {
        "testnet" => ProtocolSettings::testnet(),
        "mainnet" => ProtocolSettings::mainnet(),
        other => bail!("unsupported dev network '{other}' (expected 'testnet' or 'mainnet')"),
    };
    let addr = crate::health::resolve_bind(bind, port).map_err(anyhow::Error::msg)?;
    if !addr.ip().is_loopback() {
        tracing::warn!(
            target: "neo::dev",
            %addr,
            "neo-node dev sandbox exposes unauthenticated privileged RPC on a non-loopback address"
        );
    }
    let mut inner_sandbox = ForkSandbox::new_in_memory(settings)?;
    if let Some(url) = fork_rpc {
        inner_sandbox.attach_remote_fork(url.to_string(), fork_block)?;
        tracing::info!(
            target: "neo::dev",
            upstream = url,
            pinned_block = ?fork_block,
            "attached lazy remote RPC fork source"
        );
    }
    let sandbox = Arc::new(tokio::sync::Mutex::new(inner_sandbox));
    let shutdown_sandbox = Arc::clone(&sandbox);
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("failed to bind dev RPC listener on {addr}"))?;
    let bound = listener.local_addr()?;
    tracing::info!(
        target: "neo::dev",
        %bound,
        network,
        "neo-node dev sandbox started (methods: getblockcount, getversion, anvil_*)"
    );

    let route = Router::new()
        .route(
            "/",
            post(
                |State(sandbox): State<Arc<tokio::sync::Mutex<ForkSandbox>>>,
                 Json(body): Json<serde_json::Value>| async move {
                    let id = body.get("id").cloned().unwrap_or(serde_json::Value::Null);
                    let method = body
                        .get("method")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("");
                    let params = body
                        .get("params")
                        .and_then(serde_json::Value::as_array)
                        .map_or(&[][..], Vec::as_slice);
                    let mut guard = sandbox.lock().await;
                    let payload = match guard.dispatch_dev_rpc(method, params).await {
                        Ok(result) => serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": result,
                        }),
                        Err((code, message)) => serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": { "code": code, "message": message },
                        }),
                    };
                    Json(payload)
                },
            ),
        )
        .layer(DefaultBodyLimit::max(2 * 1024 * 1024))
        .with_state(sandbox);

    crate::health::serve_http1_default(listener, route, async {
        let _ = tokio::signal::ctrl_c().await;
    })
    .await;

    let system = shutdown_sandbox.lock().await.system().clone();
    let _ = system.shutdown().await;
    tracing::info!(target: "neo::dev", "neo-node dev sandbox stopped");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn fork_sandbox_overrides_balance_mines_and_reverts_cleanly() {
        let mut sandbox = ForkSandbox::new_in_memory(ProtocolSettings::testnet()).expect("sandbox");
        let acct = UInt160::from_bytes(&[0x42; 20]).expect("acct");
        assert_eq!(sandbox.gas_balance(&acct), Some(0));
        assert_eq!(sandbox.current_height(), 0);

        let snap = sandbox.snapshot();
        sandbox
            .set_gas_balance(&acct, 123_456_789)
            .expect("set gas");
        sandbox.impersonate_account(acct);
        assert_eq!(sandbox.gas_balance(&acct), Some(123_456_789));
        assert!(sandbox.is_impersonated(&acct));

        let mined = sandbox.mine_empty_block().expect("mine");
        assert_eq!(mined, 1);
        assert_eq!(sandbox.current_height(), 1);

        sandbox.revert(snap).await.expect("revert");
        assert_eq!(sandbox.gas_balance(&acct), Some(0));
        assert!(!sandbox.is_impersonated(&acct));
        assert_eq!(sandbox.current_height(), 0);

        let snap2 = sandbox
            .dispatch_dev_rpc("anvil_snapshot", &[])
            .await
            .expect("snapshot rpc");
        let acct_hex = acct.to_string();
        sandbox
            .dispatch_dev_rpc(
                "anvil_setBalance",
                &[serde_json::json!(acct_hex), serde_json::json!("500000")],
            )
            .await
            .expect("setBalance rpc");
        assert_eq!(
            sandbox
                .dispatch_dev_rpc("anvil_getBalance", &[serde_json::json!(acct_hex)])
                .await
                .expect("getBalance rpc"),
            serde_json::json!("500000")
        );
        assert_eq!(
            sandbox
                .dispatch_dev_rpc("anvil_mine", &[serde_json::json!(2)])
                .await
                .expect("mine rpc"),
            serde_json::json!(2)
        );
        assert_eq!(
            sandbox
                .dispatch_dev_rpc("getblockcount", &[])
                .await
                .expect("getblockcount"),
            serde_json::json!(3)
        );
        assert!(
            sandbox
                .dispatch_dev_rpc("anvil_mine", &[serde_json::json!(1001)])
                .await
                .is_err()
        );
        assert!(
            sandbox
                .dispatch_dev_rpc("unknown_method", &[])
                .await
                .is_err()
        );
        sandbox
            .dispatch_dev_rpc("anvil_revert", &[snap2])
            .await
            .expect("revert rpc");
        assert_eq!(sandbox.current_height(), 0);

        sandbox.system().clone().shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn fork_sandbox_lazily_fetches_and_caches_remote_storage() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock upstream");
        let addr = listener.local_addr().expect("local addr");
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let methods_seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let hits_srv = Arc::clone(&hits);
        let methods_srv = Arc::clone(&methods_seen);
        let server = tokio::spawn(async move {
            // Serve `getstateroot([1234])` followed by pinned `getstate([roothash, contract, key])`.
            for _ in 0..2 {
                let (mut sock, _) = listener.accept().await.expect("accept");
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).await.expect("read");
                let req_text = String::from_utf8_lossy(&buf[..n]);
                let json_body = req_text.split("\r\n\r\n").nth(1).unwrap_or("");
                let parsed: serde_json::Value = serde_json::from_str(json_body).expect("json req");
                let method = parsed["method"].as_str().unwrap_or("").to_string();
                methods_srv.lock().push(method.clone());
                hits_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let body = if method == "getstateroot" {
                    assert_eq!(parsed["params"], serde_json::json!([1234]));
                    r#"{"jsonrpc":"2.0","id":1,"result":{"roothash":"0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}}"#
                } else {
                    assert_eq!(
                        method, "getstate",
                        "pinned fork must call getstate, not unpinned getstorage"
                    );
                    assert_eq!(
                        parsed["params"][0],
                        serde_json::json!(
                            "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                        )
                    );
                    r#"{"jsonrpc":"2.0","id":1,"result":"AQID"}"#
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                sock.write_all(resp.as_bytes()).await.expect("write");
            }
        });

        let mut sandbox = ForkSandbox::new_in_memory(ProtocolSettings::testnet()).expect("sandbox");
        sandbox
            .attach_remote_fork(format!("http://{addr}/"), Some(1234))
            .expect("attach remote fork");
        let first = sandbox
            .dispatch_dev_rpc(
                "getstorage",
                &[
                    serde_json::json!("0xd2a4cff31913016155e38e474a2c06d08be276cf"),
                    serde_json::json!("FA=="),
                ],
            )
            .await
            .expect("first fetch");
        assert_eq!(first, serde_json::json!("AQID"));
        server.await.expect("join mock upstream");
        assert_eq!(
            *methods_seen.lock(),
            vec!["getstateroot".to_string(), "getstate".to_string()]
        );

        // Second identical read must serve from local cache without hitting upstream again.
        let second = sandbox
            .dispatch_dev_rpc(
                "getstorage",
                &[
                    serde_json::json!("0xd2a4cff31913016155e38e474a2c06d08be276cf"),
                    serde_json::json!("FA=="),
                ],
            )
            .await
            .expect("cached fetch");
        assert_eq!(second, serde_json::json!("AQID"));
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 2);

        // Verify live `ApplicationEngine` storage read hits `RemoteLazyForkStore`
        // AND `anvil_impersonateAccount` passes `System.Runtime.CheckWitness`.
        let acct = UInt160::from_bytes(&[0x42; 20]).expect("acct");
        sandbox.register_remote_contract_id(
            7,
            "0x1111111111111111111111111111111111111111".to_string(),
        );
        let lazy_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind lazy mock");
        let lazy_addr = lazy_listener.local_addr().expect("lazy addr");
        let lazy_srv = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut sock, _) = lazy_listener.accept().await.expect("accept");
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).await.expect("read");
                let req_text = String::from_utf8_lossy(&buf[..n]);
                let json_body = req_text.split("\r\n\r\n").nth(1).unwrap_or("");
                let parsed: serde_json::Value = serde_json::from_str(json_body).expect("json");
                let body = if parsed["method"] == "getstateroot" {
                    r#"{"jsonrpc":"2.0","id":1,"result":{"roothash":"0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}}"#
                } else {
                    r#"{"jsonrpc":"2.0","id":1,"result":"BAUG"}"#
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                sock.write_all(resp.as_bytes()).await.expect("write");
            }
        });
        sandbox
            .attach_remote_fork(format!("http://{lazy_addr}/"), Some(99))
            .expect("re-attach");
        sandbox.register_remote_contract_id(
            7,
            "0x1111111111111111111111111111111111111111".to_string(),
        );
        // Direct store lookup simulates `ApplicationEngine` missing slot read;
        // run via `spawn_blocking` so the single-threaded test runtime keeps serving mock RPCs.
        let store = sandbox.system().store();
        let hydrated = tokio::task::spawn_blocking(move || {
            store
                .try_get(&StorageKey::new(7, vec![0x01]))
                .expect("lazy store hydrate")
        })
        .await
        .expect("spawn_blocking join");
        assert_eq!(hydrated.value_bytes().as_ref(), &[4, 5, 6]);
        lazy_srv.await.expect("join lazy srv");

        // Build script: PUSHDATA1 <20-byte acct>; SYSCALL System.Runtime.CheckWitness; RET
        let mut sb = neo_vm::ScriptBuilder::new();
        sb.emit_push_byte_array(&acct.to_bytes());
        sb.emit_syscall("System.Runtime.CheckWitness")
            .expect("emit CheckWitness syscall");
        sb.emit_opcode(neo_vm::OpCode::RET);
        let script_b64 = neo_cryptography::Base64::encode(sb.to_array());

        let before = sandbox
            .dispatch_dev_rpc("invokescript", &[serde_json::json!(script_b64)])
            .await
            .expect("invoke before impersonate");
        assert_eq!(before["state"], "HALT");
        assert_eq!(before["stack"][0]["value"], false);

        sandbox.impersonate_account(acct);
        let during = sandbox
            .dispatch_dev_rpc("invokescript", &[serde_json::json!(script_b64)])
            .await
            .expect("invoke while impersonating");
        assert_eq!(during["state"], "HALT");
        assert_eq!(during["stack"][0]["value"], true);

        sandbox.stop_impersonating(&acct);
        let after = sandbox
            .dispatch_dev_rpc("invokescript", &[serde_json::json!(script_b64)])
            .await
            .expect("invoke after stop");
        assert_eq!(after["state"], "HALT");
        assert_eq!(after["stack"][0]["value"], false);

        sandbox.system().clone().shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn fork_sandbox_auto_hydrates_remote_contract_and_reads_pinned_slot_in_contract_call() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // Tiny Neo N3 contract exposing `getVal()`: returns Storage.Get(ctx, [0x01]).
        let mut contract_script = neo_vm::ScriptBuilder::new();
        contract_script.emit_push_byte_array(&[0x01]);
        contract_script
            .emit_syscall("System.Storage.GetReadOnlyContext")
            .expect("ctx syscall");
        contract_script
            .emit_syscall("System.Storage.Get")
            .expect("get syscall");
        contract_script.emit_opcode(neo_vm::OpCode::RET);
        let contract_bytes = contract_script.to_array();
        let contract_hash = "0x2222222222222222222222222222222222222222".to_string();
        let contract_hash_parsed: UInt160 = contract_hash.parse().expect("hash");

        let contract_state = neo_execution::contract_state::ContractState::new(
            42,
            contract_hash_parsed,
            neo_execution::contract_state::NefFile::new(
                "neo-rs-test".to_string(),
                contract_bytes,
            ),
            neo_execution::manifest::ContractManifest::from_json_object(
                serde_json::json!({
                    "name": "RemoteVault",
                    "groups": [],
                    "features": {},
                    "supportedstandards": [],
                    "abi": {
                        "methods": [{
                            "name": "getVal",
                            "parameters": [],
                            "returntype": "ByteArray",
                            "offset": 0,
                            "safe": true
                        }],
                        "events": []
                    },
                    "permissions": [],
                    "trusts": [],
                    "extra": null
                })
                .as_object()
                .expect("manifest object"),
            )
            .expect("manifest"),
        );
        let contract_state_bytes = contract_state
            .serialize_binary_stack_value(&neo_vm::ExecutionEngineLimits::default())
            .expect("serialize contract state");
        let contract_state_b64 = neo_cryptography::Base64::encode(&contract_state_bytes);
        let cm_hash =
            neo_execution::native::contract_management::ContractManagement::contract_hash()
                .to_string();
        let cm_key_b64 = neo_cryptography::Base64::encode(
            neo_execution::native::contract_management::ContractManagement::contract_storage_key(
                &contract_hash_parsed,
            ),
        );
        let pinned_root =
            "0xcccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc".to_string();

        let policy_hash =
            neo_execution::native::NativeContract::hash(&neo_execution::PolicyContract::new())
                .to_string();
        let cm_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let slot_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let cm_hits_srv = Arc::clone(&cm_hits);
        let slot_hits_srv = Arc::clone(&slot_hits);
        let (stop_tx, mut stop_rx) = tokio::sync::oneshot::channel::<()>();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind contract mock");
        let addr = listener.local_addr().expect("addr");
        let srv = tokio::spawn(async move {
            loop {
                let accepted = tokio::select! {
                    res = listener.accept() => res.expect("accept"),
                    _ = &mut stop_rx => break,
                };
                let (mut sock, _) = accepted;
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).await.expect("read");
                let req_text = String::from_utf8_lossy(&buf[..n]);
                let json_body = req_text.split("\r\n\r\n").nth(1).unwrap_or("");
                let parsed: serde_json::Value = serde_json::from_str(json_body).expect("json");
                let body = match parsed["method"].as_str().unwrap_or("") {
                    "getstateroot" => serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": 1,
                        "result": { "roothash": pinned_root }
                    })
                    .to_string(),
                    "getstate" => {
                        let params = parsed["params"].as_array().expect("getstate params");
                        assert_eq!(params[0].as_str(), Some(pinned_root.as_str()));
                        if params[1].as_str() == Some(cm_hash.as_str()) {
                            assert_eq!(params[2].as_str(), Some(cm_key_b64.as_str()));
                            cm_hits_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            serde_json::json!({
                                "jsonrpc": "2.0",
                                "id": 1,
                                "result": contract_state_b64
                            })
                            .to_string()
                        } else if params[1].as_str() == Some(contract_hash.as_str()) {
                            slot_hits_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            r#"{"jsonrpc":"2.0","id":1,"result":"SEVMTE8="}"#.to_string()
                        } else if params[1].as_str() == Some(policy_hash.as_str()) {
                            // `ApplicationEngine` checks unset on-chain hardfork heights on `PolicyContract`.
                            r#"{"jsonrpc":"2.0","id":1,"result":null}"#.to_string()
                        } else {
                            panic!("unexpected pinned getstate target: {params:?}");
                        }
                    }
                    other => panic!(
                        "pinned fork must use getstate (not {other}) for contract & storage hydration"
                    ),
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                sock.write_all(resp.as_bytes()).await.expect("write");
            }
        });

        let mut sandbox = ForkSandbox::new_in_memory(ProtocolSettings::testnet()).expect("sandbox");
        sandbox
            .attach_remote_fork(format!("http://{addr}/"), Some(55))
            .expect("attach");

        // Call remote contract `getVal()` WITHOUT manually registering its id or NEF!
        let mut call_sb = neo_vm::ScriptBuilder::new();
        call_sb.emit_opcode(neo_vm::OpCode::NEWARRAY0);
        call_sb.emit_push_int(i64::from(CallFlags::ALL.bits()));
        call_sb.emit_push_string("getVal");
        call_sb.emit_push_byte_array(&contract_hash_parsed.to_bytes());
        call_sb
            .emit_syscall("System.Contract.Call")
            .expect("call syscall");
        call_sb.emit_opcode(neo_vm::OpCode::RET);
        let call_b64 = neo_cryptography::Base64::encode(call_sb.to_array());

        let res = sandbox
            .dispatch_dev_rpc("invokescript", &[serde_json::json!(call_b64)])
            .await
            .expect("auto-hydrated contract call");
        assert_eq!(res["state"], "HALT", "res={res}");
        assert_eq!(res["stack"][0]["value"], "SEVMTE8=");
        assert_eq!(cm_hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(slot_hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        let _ = stop_tx.send(());
        srv.await.expect("join mock server");
        sandbox.system().clone().shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn fork_sandbox_hydrates_native_contracts_and_merges_paginated_findstates() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let acct = UInt160::from_bytes(&[0x55; 20]).expect("acct");
        let (gas_key, gas_val) = GasToken::encode_account_entry_i128(&acct, 777_000);
        let gas_hash = neo_execution::native::NativeContract::hash(&GasToken::new()).to_string();
        let gas_key_b64 = neo_cryptography::Base64::encode(&gas_key.to_array()[4..]);
        let gas_val_b64 = neo_cryptography::Base64::encode(gas_val.value_bytes().as_ref());
        let neo_hash = neo_execution::native::NativeContract::hash(&neo_execution::NeoToken::new())
            .to_string();
        let find_contract_id = 88i32;
        let find_contract_hash = "0x4444444444444444444444444444444444444444".to_string();
        let pinned_root =
            "0xdddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd".to_string();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock");
        let addr = listener.local_addr().expect("addr");
        let find_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let find_hits_srv = Arc::clone(&find_hits);
        let find_hash_srv = find_contract_hash.clone();
        let gas_hash_srv = gas_hash.clone();
        let gas_key_srv = gas_key_b64.clone();
        let gas_val_srv = gas_val_b64.clone();
        let root_srv = pinned_root.clone();
        let srv = tokio::spawn(async move {
            // Expect: 1x getstateroot, 1x getstate (GAS balance), 2x findstates (paginated).
            for _ in 0..4 {
                let (mut sock, _) = listener.accept().await.expect("accept");
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).await.expect("read");
                let req_text = String::from_utf8_lossy(&buf[..n]);
                let json_body = req_text.split("\r\n\r\n").nth(1).unwrap_or("");
                let parsed: serde_json::Value = serde_json::from_str(json_body).expect("json");
                let body = match parsed["method"].as_str().unwrap_or("") {
                    "getstateroot" => serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": 1,
                        "result": { "roothash": root_srv }
                    })
                    .to_string(),
                    "getstate" => {
                        let params = parsed["params"].as_array().expect("params");
                        assert_eq!(params[0].as_str(), Some(root_srv.as_str()));
                        assert_eq!(params[1].as_str(), Some(gas_hash_srv.as_str()));
                        assert_eq!(params[2].as_str(), Some(gas_key_srv.as_str()));
                        serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": 1,
                            "result": gas_val_srv
                        })
                        .to_string()
                    }
                    "findstates" => {
                        find_hits_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        let params = parsed["params"].as_array().expect("params");
                        assert_eq!(params[0].as_str(), Some(root_srv.as_str()));
                        assert_eq!(params[1].as_str(), Some(find_hash_srv.as_str()));
                        assert_eq!(params[2].as_str(), Some(neo_cryptography::Base64::encode([0x20u8])).as_deref());
                        if params.len() == 3 {
                            serde_json::json!({
                                "jsonrpc": "2.0",
                                "id": 1,
                                "result": {
                                    "truncated": true,
                                    "results": [
                                        {
                                            "key": neo_cryptography::Base64::encode(b"\x20a"),
                                            "value": neo_cryptography::Base64::encode([1u8])
                                        },
                                        {
                                            "key": neo_cryptography::Base64::encode(b"\x20c"),
                                            "value": neo_cryptography::Base64::encode([3u8])
                                        }
                                    ]
                                }
                            })
                            .to_string()
                        } else {
                            assert_eq!(params.len(), 4, "paginated findstates must send 4 params");
                            let start = params[3].as_str().expect("cursor string");
                            assert_eq!(
                                start,
                                neo_cryptography::Base64::encode(b"\x20c")
                            );
                            serde_json::json!({
                                "jsonrpc": "2.0",
                                "id": 1,
                                "result": {
                                    "truncated": false,
                                    "results": [
                                        // Echo inclusive boundary key to verify client-side dedup.
                                        {
                                            "key": neo_cryptography::Base64::encode(b"\x20c"),
                                            "value": neo_cryptography::Base64::encode([3u8])
                                        },
                                        {
                                            "key": neo_cryptography::Base64::encode(b"\x20e"),
                                            "value": neo_cryptography::Base64::encode([5u8])
                                        }
                                    ]
                                }
                            })
                            .to_string()
                        }
                    }
                    other => panic!("unexpected upstream method: {other}"),
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                sock.write_all(resp.as_bytes()).await.expect("write");
            }
        });

        let mut sandbox = ForkSandbox::new_in_memory(ProtocolSettings::testnet()).expect("sandbox");
        sandbox
            .attach_remote_fork(format!("http://{addr}/"), Some(200))
            .expect("attach");

        // Verify stateful native contract IDs are pre-populated automatically while
        // local-only contracts (`ContractManagement`, `LedgerContract`) stay excluded.
        {
            let remote = sandbox.remote.read().clone().expect("remote");
            assert_eq!(
                remote.contract_hash_for_id(neo_execution::NeoToken::ID),
                Some(neo_hash)
            );
            assert_eq!(
                remote.contract_hash_for_id(GasToken::ID),
                Some(gas_hash)
            );
            assert_eq!(remote.contract_hash_for_id(LedgerContract::ID), None);
            assert_eq!(
                remote.contract_hash_for_id(
                    neo_execution::native::contract_management::ContractManagement::ID
                ),
                None
            );
        }

        // Reading GAS balance for a non-genesis account hydrates directly via `getstate`.
        let store_for_gas = sandbox.system().store();
        let gas_bal = tokio::task::spawn_blocking(move || {
            let cache = StoreCache::new_from_snapshot(store_for_gas.snapshot());
            GasToken::new().balance_of_i128_snapshot(cache.data_cache(), &acct)
        })
        .await
        .expect("join gas lookup");
        assert_eq!(gas_bal, Some(777_000));

        // Seed local-only key (`b`), local override (`c`), and tombstone (`a`).
        sandbox.register_remote_contract_id(find_contract_id, find_contract_hash);
        sandbox
            .dispatch_dev_rpc(
                "anvil_setStorageAt",
                &[
                    serde_json::json!(find_contract_id),
                    serde_json::json!(neo_cryptography::Base64::encode(b"\x20b")),
                    serde_json::json!(neo_cryptography::Base64::encode([22u8])),
                ],
            )
            .await
            .expect("put b");
        sandbox
            .dispatch_dev_rpc(
                "anvil_setStorageAt",
                &[
                    serde_json::json!(find_contract_id),
                    serde_json::json!(neo_cryptography::Base64::encode(b"\x20c")),
                    serde_json::json!(neo_cryptography::Base64::encode([99u8])),
                ],
            )
            .await
            .expect("override c");
        sandbox
            .dispatch_dev_rpc(
                "anvil_setStorageAt",
                &[
                    serde_json::json!(find_contract_id),
                    serde_json::json!(neo_cryptography::Base64::encode(b"\x20a")),
                    serde_json::Value::Null,
                ],
            )
            .await
            .expect("tombstone a");

        // `RemoteLazyForkStore::find` merges paginated remote + local - tombstones in both directions.
        let store = sandbox.system().store();
        let prefix = StorageKey::new(find_contract_id, vec![0x20]);
        let (fwd, bwd) = tokio::task::spawn_blocking(move || {
            let fwd: Vec<(Vec<u8>, Vec<u8>)> = store
                .find(Some(&prefix), SeekDirection::Forward)
                .map(|(k, v)| (k.to_array()[4..].to_vec(), v.value_bytes().to_vec()))
                .collect();
            let bwd: Vec<(Vec<u8>, Vec<u8>)> = store
                .find(Some(&prefix), SeekDirection::Backward)
                .map(|(k, v)| (k.to_array()[4..].to_vec(), v.value_bytes().to_vec()))
                .collect();
            (fwd, bwd)
        })
        .await
        .expect("join store find");
        let expected_fwd = vec![
            (b"\x20b".to_vec(), vec![22]),
            (b"\x20c".to_vec(), vec![99]),
            (b"\x20e".to_vec(), vec![5]),
        ];
        assert_eq!(fwd, expected_fwd);
        let expected_bwd: Vec<_> = expected_fwd.iter().cloned().rev().collect();
        assert_eq!(bwd, expected_bwd);
        srv.await.expect("join mock");
        assert_eq!(find_hits.load(std::sync::atomic::Ordering::SeqCst), 2);

        // `RemoteLazyForkSnapshot::find` honors uncommitted writes/deletes and hits the pinned find cache.
        let raw_prefix = StorageKey::new(find_contract_id, vec![0x20]).to_array();
        let raw_d = StorageKey::new(find_contract_id, b"\x20d".to_vec()).to_array();
        let raw_e = StorageKey::new(find_contract_id, b"\x20e".to_vec()).to_array();
        let mut snap = sandbox.system().store().snapshot();
        {
            let snap_mut = Arc::get_mut(&mut snap).expect("unique snap");
            snap_mut.put(raw_d, vec![44]).expect("put d");
            snap_mut.delete(raw_e).expect("delete e");
        }
        let snap_fwd: Vec<(Vec<u8>, Vec<u8>)> = snap
            .find(Some(&raw_prefix), SeekDirection::Forward)
            .map(|(k, v)| (k[4..].to_vec(), v))
            .collect();
        let snap_bwd: Vec<(Vec<u8>, Vec<u8>)> = snap
            .find(Some(&raw_prefix), SeekDirection::Backward)
            .map(|(k, v)| (k[4..].to_vec(), v))
            .collect();
        let expected_snap_fwd = vec![
            (b"\x20b".to_vec(), vec![22]),
            (b"\x20c".to_vec(), vec![99]),
            (b"\x20d".to_vec(), vec![44]),
        ];
        assert_eq!(snap_fwd, expected_snap_fwd);
        assert_eq!(
            snap_bwd,
            expected_snap_fwd.iter().cloned().rev().collect::<Vec<_>>()
        );
        assert_eq!(find_hits.load(std::sync::atomic::Ordering::SeqCst), 2);

        sandbox.system().clone().shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn fork_sandbox_supports_increase_time_and_storage_overrides_with_revert() {
        let mut sandbox = ForkSandbox::new_in_memory(ProtocolSettings::testnet()).expect("sandbox");
        let snap = sandbox.snapshot();

        sandbox
            .dispatch_dev_rpc(
                "anvil_setNextBlockTimestamp",
                &[serde_json::json!(1_700_000_000_000u64)],
            )
            .await
            .expect("set ts");
        let bumped = sandbox
            .dispatch_dev_rpc("anvil_increaseTime", &[serde_json::json!(60_000u64)])
            .await
            .expect("increaseTime");
        assert_eq!(bumped, serde_json::json!(1_700_000_060_000u64));
        assert_eq!(
            sandbox
                .dispatch_dev_rpc("anvil_getBlockTimestamp", &[])
                .await
                .expect("getBlockTimestamp"),
            serde_json::json!(1_700_000_060_000u64)
        );
        assert_eq!(
            sandbox
                .dispatch_dev_rpc("anvil_getBlockNumber", &[])
                .await
                .expect("getBlockNumber"),
            serde_json::json!(0)
        );
        let evm_snap = sandbox
            .dispatch_dev_rpc("evm_snapshot", &[])
            .await
            .expect("evm_snapshot");
        assert_eq!(
            sandbox
                .dispatch_dev_rpc("anvil_mine", &[serde_json::json!(1)])
                .await
                .expect("mine"),
            serde_json::json!(1)
        );
        assert_eq!(
            sandbox
                .dispatch_dev_rpc("evm_revert", &[evm_snap])
                .await
                .expect("evm_revert"),
            serde_json::json!(true)
        );
        assert_eq!(
            sandbox
                .dispatch_dev_rpc("anvil_getBlockNumber", &[])
                .await
                .expect("reverted height"),
            serde_json::json!(0)
        );

        // Write, read, overwrite, delete storage slot.
        sandbox
            .dispatch_dev_rpc(
                "anvil_setStorageAt",
                &[
                    serde_json::json!(42),
                    serde_json::json!("AQ=="),
                    serde_json::json!("AAECAw=="),
                ],
            )
            .await
            .expect("set storage");
        let read1 = sandbox
            .dispatch_dev_rpc(
                "anvil_getStorageAt",
                &[serde_json::json!(42), serde_json::json!("AQ==")],
            )
            .await
            .expect("get storage");
        assert_eq!(read1, serde_json::json!("AAECAw=="));

        sandbox
            .dispatch_dev_rpc(
                "anvil_setStorageAt",
                &[
                    serde_json::json!(42),
                    serde_json::json!("AQ=="),
                    serde_json::Value::Null,
                ],
            )
            .await
            .expect("delete storage");
        let read2 = sandbox
            .dispatch_dev_rpc(
                "anvil_getStorageAt",
                &[serde_json::json!(42), serde_json::json!("AQ==")],
            )
            .await
            .expect("get deleted storage");
        assert_eq!(read2, serde_json::Value::Null);

        sandbox
            .dispatch_dev_rpc(
                "anvil_setStorageAt",
                &[
                    serde_json::json!(42),
                    serde_json::json!("Ag=="),
                    serde_json::json!("AQ=="),
                ],
            )
            .await
            .expect("set slot 2");
        sandbox.revert(snap).await.expect("revert");
        let after_revert = sandbox
            .dispatch_dev_rpc(
                "anvil_getStorageAt",
                &[serde_json::json!(42), serde_json::json!("Ag==")],
            )
            .await
            .expect("get after revert");
        assert_eq!(after_revert, serde_json::Value::Null);

        sandbox.system().clone().shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn fork_sandbox_respects_tombstones_getstorage_overrides_and_runtime_time() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let mut sandbox = ForkSandbox::new_in_memory(ProtocolSettings::testnet()).expect("sandbox");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock");
        let addr = listener.local_addr().expect("addr");
        let remote_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_srv = Arc::clone(&remote_hits);
        let srv = tokio::spawn(async move {
            // Serve exactly one `getstorage` read before local deletion tombstones the key.
            let (mut sock, _) = listener.accept().await.expect("accept");
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await.expect("read");
            hits_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let body = r#"{"jsonrpc":"2.0","id":1,"result":"BAUG"}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            sock.write_all(resp.as_bytes()).await.expect("write");
        });

        sandbox
            .attach_remote_fork(format!("http://{addr}/"), None)
            .expect("attach");
        sandbox.register_remote_contract_id(
            77,
            "0x3333333333333333333333333333333333333333".to_string(),
        );
        let store_before = sandbox.system().store();
        let initial = tokio::task::spawn_blocking(move || {
            store_before
                .try_get(&StorageKey::new(77, vec![0x01]))
                .expect("remote fetch")
        })
        .await
        .expect("join");
        assert_eq!(initial.value_bytes().as_ref(), &[4, 5, 6]);
        srv.await.expect("join srv");
        assert_eq!(remote_hits.load(std::sync::atomic::Ordering::SeqCst), 1);

        // Snapshot while key exists, then delete it via `anvil_setStorageAt(..., null)`.
        let snap = sandbox.snapshot();
        sandbox
            .dispatch_dev_rpc(
                "anvil_setStorageAt",
                &[
                    serde_json::json!(77),
                    serde_json::json!("AQ=="),
                    serde_json::Value::Null,
                ],
            )
            .await
            .expect("tombstone delete");

        // Tombstone prevents zombie resurrection from remote upstream on both store and `getstorage`.
        assert!(
            sandbox
                .system()
                .store()
                .try_get(&StorageKey::new(77, vec![0x01]))
                .is_none()
        );
        let gs_deleted = sandbox
            .dispatch_dev_rpc(
                "getstorage",
                &[serde_json::json!("77"), serde_json::json!("AQ==")],
            )
            .await;
        assert!(gs_deleted.is_err());
        assert_eq!(remote_hits.load(std::sync::atomic::Ordering::SeqCst), 1);

        // Local override is returned by `getstorage` without hitting upstream.
        sandbox
            .dispatch_dev_rpc(
                "anvil_setStorageAt",
                &[
                    serde_json::json!(77),
                    serde_json::json!("AQ=="),
                    serde_json::json!("CQ=="),
                ],
            )
            .await
            .expect("override write");
        assert_eq!(
            sandbox
                .dispatch_dev_rpc(
                    "getstorage",
                    &[serde_json::json!("77"), serde_json::json!("AQ==")],
                )
                .await
                .expect("override read"),
            serde_json::json!("CQ==")
        );

        // Reverting restores the pre-deletion value cleanly.
        sandbox.revert(snap).await.expect("revert");
        assert_eq!(
            sandbox
                .get_storage_at(77, vec![0x01])
                .expect("restored value"),
            vec![4, 5, 6]
        );

        // `System.Runtime.GetTime` reflects `anvil_setNextBlockTimestamp` / `anvil_increaseTime`.
        let mut time_sb = neo_vm::ScriptBuilder::new();
        time_sb
            .emit_syscall("System.Runtime.GetTime")
            .expect("GetTime syscall");
        time_sb.emit_opcode(neo_vm::OpCode::RET);
        let time_b64 = neo_cryptography::Base64::encode(time_sb.to_array());

        sandbox
            .dispatch_dev_rpc(
                "anvil_setNextBlockTimestamp",
                &[serde_json::json!(1_700_000_000_000u64)],
            )
            .await
            .expect("set ts");
        let res_ts = sandbox
            .dispatch_dev_rpc("invokescript", &[serde_json::json!(time_b64)])
            .await
            .expect("invoke GetTime");
        assert_eq!(res_ts["state"], "HALT", "res={res_ts}");
        assert_eq!(res_ts["stack"][0]["value"], "1700000000000");

        sandbox
            .dispatch_dev_rpc("anvil_increaseTime", &[serde_json::json!(45_000u64)])
            .await
            .expect("increaseTime");
        let res_ts2 = sandbox
            .dispatch_dev_rpc("invokescript", &[serde_json::json!(time_b64)])
            .await
            .expect("invoke GetTime 2");
        assert_eq!(res_ts2["stack"][0]["value"], "1700000045000");

        // `fork_registerContractId` rejects empty / oversized hash identifiers.
        assert!(
            sandbox
                .dispatch_dev_rpc(
                    "fork_registerContractId",
                    &[serde_json::json!(1), serde_json::json!("")],
                )
                .await
                .is_err()
        );

        sandbox.system().clone().shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn fork_sandbox_rejects_oversized_storage_inputs_and_bad_upstream_responses() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let mut sandbox = ForkSandbox::new_in_memory(ProtocolSettings::testnet()).expect("sandbox");
        let huge_key = "A".repeat(MAX_SANDBOX_KEY_B64_LEN + 4);
        assert!(
            sandbox
                .dispatch_dev_rpc(
                    "anvil_setStorageAt",
                    &[serde_json::json!(1), serde_json::json!(huge_key)],
                )
                .await
                .is_err()
        );
        assert!(
            sandbox
                .dispatch_dev_rpc(
                    "anvil_getStorageAt",
                    &[serde_json::json!(1), serde_json::json!(huge_key)],
                )
                .await
                .is_err()
        );
        let huge_val = "A".repeat(MAX_SANDBOX_VALUE_B64_LEN + 4);
        assert!(
            sandbox
                .dispatch_dev_rpc(
                    "anvil_setStorageAt",
                    &[
                        serde_json::json!(1),
                        serde_json::json!("AQ=="),
                        serde_json::json!(huge_val),
                    ],
                )
                .await
                .is_err()
        );

        // Non-2xx upstream response must fail instead of caching a bogus None.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock 502 upstream");
        let addr = listener.local_addr().expect("local addr");
        let server_502 = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.expect("accept");
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await.expect("read");
            let resp = "HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            sock.write_all(resp.as_bytes()).await.expect("write");
        });
        sandbox
            .attach_remote_fork(format!("http://{addr}/"), None)
            .expect("attach 502 upstream");
        let err = sandbox
            .dispatch_dev_rpc(
                "getstorage",
                &[
                    serde_json::json!("0xd2a4cff31913016155e38e474a2c06d08be276cf"),
                    serde_json::json!("FA=="),
                ],
            )
            .await
            .expect_err("502 must error");
        assert!(err.1.contains("502"), "unexpected error: {}", err.1);
        assert!(
            sandbox
                .remote
                .read()
                .as_ref()
                .unwrap()
                .state
                .lock()
                .storage_cache
                .is_empty()
        );
        server_502.await.expect("join 502 server");

        // Oversized upstream response body must fail before JSON parsing.
        let listener_big = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock oversized upstream");
        let addr_big = listener_big.local_addr().expect("local addr");
        let server_big = tokio::spawn(async move {
            let (mut sock, _) = listener_big.accept().await.expect("accept");
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await.expect("read");
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                MAX_FORK_RPC_RESPONSE_BYTES + 64
            );
            let _ = sock.write_all(header.as_bytes()).await;
            let chunk = vec![b'a'; 64 * 1024];
            let mut remaining = MAX_FORK_RPC_RESPONSE_BYTES + 64;
            while remaining > 0 {
                let n = remaining.min(chunk.len());
                if sock.write_all(&chunk[..n]).await.is_err() {
                    break;
                }
                remaining -= n;
            }
        });
        sandbox
            .attach_remote_fork(format!("http://{addr_big}/"), None)
            .expect("attach big upstream");
        let err_big = sandbox
            .dispatch_dev_rpc(
                "getstorage",
                &[
                    serde_json::json!("0xd2a4cff31913016155e38e474a2c06d08be276cf"),
                    serde_json::json!("FQ=="),
                ],
            )
            .await
            .expect_err("oversized body must error");
        assert!(
            err_big.1.contains("exceeds"),
            "unexpected error: {}",
            err_big.1
        );
        server_big.await.expect("join big server");

        // Verify FIFO cache bound.
        let remote = sandbox.remote.read().clone().unwrap();
        {
            let mut state = remote.state.lock();
            for i in 0..(MAX_FORK_STORAGE_CACHE_ENTRIES + 5) {
                state.insert_cached(("c".to_string(), i.to_string()), None);
            }
            assert_eq!(state.storage_cache.len(), MAX_FORK_STORAGE_CACHE_ENTRIES);
            assert!(
                !state
                    .storage_cache
                    .contains_key(&("c".to_string(), "0".to_string()))
            );
        }

        sandbox.system().clone().shutdown().await.expect("shutdown");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn call_blocking_uses_block_in_place_on_multithread_tokio() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock upstream");
        let addr = listener.local_addr().expect("local addr");
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.expect("accept");
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await.expect("read");
            let body = r#"{"jsonrpc":"2.0","id":1,"result":"ok"}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            sock.write_all(resp.as_bytes()).await.expect("write");
        });

        let remote = RemoteForkSource::new(format!("http://{addr}/"), None).expect("remote");
        let res = remote
            .call_blocking("getblockcount", serde_json::json!([]))
            .expect("call_blocking succeeds on multithread tokio worker");
        assert_eq!(res["result"], "ok");
        server.await.expect("join server");
    }
}
