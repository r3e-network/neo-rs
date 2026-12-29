use super::{
    MAX_FORK_FIND_CACHE_ENTRIES, MAX_FORK_FIND_PAGES, MAX_FORK_FIND_RESULTS,
    MAX_FORK_RPC_RESPONSE_BYTES, MAX_FORK_STORAGE_CACHE_ENTRIES, MAX_SANDBOX_KEY_B64_LEN,
    MAX_SANDBOX_KEY_BYTES, parse_upstream_contract_state,
};
use anyhow::{Context, Result, bail};
use neo_execution::LedgerContract;
use neo_primitives::UInt160;
use parking_lot::Mutex;
use std::collections::{BTreeMap, VecDeque};
use std::sync::mpsc;

enum ForkReply {
    Sync(mpsc::SyncSender<Result<serde_json::Value>>),
    Async(tokio::sync::oneshot::Sender<Result<serde_json::Value>>),
}

struct ForkRpcJob {
    method: String,
    params: serde_json::Value,
    reply: ForkReply,
}

pub(super) struct RemoteForkState {
    pinned_state_root: Option<String>,
    contract_ids: BTreeMap<i32, String>,
    pub(super) storage_cache: BTreeMap<(String, String), Option<String>>,
    cache_order: VecDeque<(String, String)>,
    find_cache: BTreeMap<(String, String), Vec<(Vec<u8>, Vec<u8>)>>,
    find_cache_order: VecDeque<(String, String)>,
}

impl RemoteForkState {
    pub(super) fn insert_cached(&mut self, key: (String, String), value: Option<String>) {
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

    pub(super) fn insert_find_cached(
        &mut self,
        key: (String, String),
        entries: Vec<(Vec<u8>, Vec<u8>)>,
    ) {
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
pub(super) struct RemoteForkSource {
    pub(super) rpc_url: String,
    pub(super) pinned_block: Option<u32>,
    tx: Mutex<Option<mpsc::Sender<ForkRpcJob>>>,
    worker: Mutex<Option<std::thread::JoinHandle<()>>>,
    pub(super) state: Mutex<RemoteForkState>,
}

impl std::fmt::Debug for RemoteForkSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteForkSource")
            .field("rpc_url", &self.rpc_url)
            .field("pinned_block", &self.pinned_block)
            .finish_non_exhaustive()
    }
}

pub(super) fn redact_url(raw: &str) -> String {
    reqwest::Url::parse(raw).map_or_else(
        |_| "<redacted>".to_string(),
        |u| {
            let host = u.host_str().unwrap_or("unknown");
            match u.port() {
                Some(port) => format!("{}://{host}:{port}{}", u.scheme(), u.path()),
                None => format!("{}://{host}{}", u.scheme(), u.path()),
            }
        },
    )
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
    pub(super) fn new(rpc_url: String, pinned_block: Option<u32>) -> Result<Self> {
        let parsed =
            reqwest::Url::parse(&rpc_url).with_context(|| "invalid fork RPC upstream URL")?;
        if !matches!(parsed.scheme(), "http" | "https") {
            anyhow::bail!(
                "unsupported fork RPC scheme '{}' (expected http or https)",
                parsed.scheme()
            );
        }
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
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

    pub(super) fn redacted_url(&self) -> String {
        redact_url(&self.rpc_url)
    }

    pub(super) fn remote_hydrated_native_ids(&self) -> Vec<i32> {
        self.state
            .lock()
            .contract_ids
            .keys()
            .copied()
            .filter(|&id| id < 0)
            .collect()
    }

    pub(super) fn contract_id_for_hash(&self, contract_hash: &str) -> Option<i32> {
        self.state
            .lock()
            .contract_ids
            .iter()
            .find(|(_, hash)| hash.eq_ignore_ascii_case(contract_hash))
            .map(|(id, _)| *id)
    }

    pub(super) fn call_blocking(
        &self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value> {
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
    pub(super) fn ensure_pinned_state_root(&self) -> Result<Option<String>> {
        let Some(height) = self.pinned_block else {
            return Ok(None);
        };
        if let Some(root) = self.state.lock().pinned_state_root.clone() {
            return Ok(Some(root));
        }
        let payload = self.call_blocking("getstateroot", serde_json::json!([height]))?;
        Self::parse_and_store_state_root(&self.state, height, &payload)
    }

    pub(super) async fn ensure_pinned_state_root_async(&self) -> Result<Option<String>> {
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

    pub(super) fn parse_and_store_state_root(
        state: &Mutex<RemoteForkState>,
        height: u32,
        payload: &serde_json::Value,
    ) -> Result<Option<String>> {
        if let Some(err) = non_null_error(payload) {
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

    pub(super) fn register_contract_id(&self, contract_id: i32, contract_hash: String) {
        self.state
            .lock()
            .contract_ids
            .insert(contract_id, contract_hash);
    }

    pub(super) fn contract_hash_for_id(&self, contract_id: i32) -> Option<String> {
        self.state.lock().contract_ids.get(&contract_id).cloned()
    }

    pub(super) fn fetch_contract_state_sync(
        &self,
        contract_hash_hex: &str,
    ) -> Result<Option<(i32, Vec<u8>)>> {
        use std::str::FromStr;
        let requested_hash = UInt160::from_str(contract_hash_hex)
            .map_err(|e| anyhow::anyhow!("invalid contract hash '{contract_hash_hex}': {e}"))?;
        if let Some(root_hash) = self.ensure_pinned_state_root()? {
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
            let Some(val_b64) = parse_storage_rpc_result(&payload)? else {
                return Ok(None);
            };
            let raw_bytes = neo_cryptography::Base64::decode(&val_b64).map_err(|e| {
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
            if contract.id <= 0 {
                bail!(
                    "pinned getstate contract {requested_hash} returned non-positive id {}",
                    contract.id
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
        if let Some(err) = non_null_error(&payload) {
            if is_absent_rpc_error(err, &[-102, -100]) {
                return Ok(None);
            }
            bail!("upstream getcontractstate error for {contract_hash_hex}: {err}");
        }
        let result = match payload.get("result") {
            Some(serde_json::Value::Object(obj)) => obj,
            Some(serde_json::Value::Null) => return Ok(None),
            other => bail!("upstream getcontractstate returned unexpected result: {other:?}"),
        };
        let contract = parse_upstream_contract_state(result)?;
        if contract.hash != requested_hash {
            bail!(
                "getcontractstate contract hash mismatch: expected {requested_hash}, got {}",
                contract.hash
            );
        }
        if contract.id <= 0 {
            bail!(
                "getcontractstate contract {requested_hash} returned non-positive id {}",
                contract.id
            );
        }
        let encoded = contract
            .serialize_binary_stack_value(&neo_vm::ExecutionEngineLimits::default())
            .map_err(|e| anyhow::anyhow!("failed serializing hydrated contract state: {e}"))?;
        let id = contract.id;
        self.register_contract_id(id, contract.hash.to_string());
        Ok(Some((id, encoded)))
    }

    pub(super) fn resolve_root_hash_for_find(&self) -> Result<Option<String>> {
        if let Some(root) = self.ensure_pinned_state_root()? {
            return Ok(Some(root));
        }
        // Unpinned live fork: query the latest validated/local state root ephemerally
        // without pinning `storage_cache` or `getstorage` calls to it.
        let height_payload = match self.call_blocking("getstateheight", serde_json::json!([])) {
            Ok(p) if non_null_error(&p).is_none() => p,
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
        if non_null_error(&root_payload).is_some() {
            return Ok(None);
        }
        Ok(root_payload
            .get("result")
            .and_then(|r| r.get("roothash"))
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string))
    }

    pub(super) fn fetch_find_states_sync(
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
            if let Some(err) = non_null_error(&payload) {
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

    pub(super) fn fetch_storage_lazy_sync(
        &self,
        contract: &str,
        key_b64: &str,
    ) -> Result<Option<String>> {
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
        let fetched = parse_storage_rpc_result(&payload)?;
        self.state.lock().insert_cached(cache_key, fetched.clone());
        Ok(fetched)
    }

    pub(super) async fn fetch_storage_lazy(
        &self,
        contract: &str,
        key_b64: &str,
    ) -> Result<Option<String>> {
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
        let fetched = parse_storage_rpc_result(&payload)?;
        self.state.lock().insert_cached(cache_key, fetched.clone());
        Ok(fetched)
    }
}

fn non_null_error(payload: &serde_json::Value) -> Option<&serde_json::Value> {
    payload.get("error").filter(|v| !v.is_null())
}

fn is_absent_rpc_error(err: &serde_json::Value, codes: &[i64]) -> bool {
    let code = err.get("code").and_then(serde_json::Value::as_i64);
    code.is_some_and(|c| codes.contains(&c))
        || (code == Some(-32602)
            && ["message", "data"].iter().any(|field| {
                err.get(*field)
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|s| s.to_ascii_lowercase().contains("unknown"))
            }))
}

pub(super) fn parse_storage_rpc_result(payload: &serde_json::Value) -> Result<Option<String>> {
    if let Some(err) = non_null_error(payload) {
        if is_absent_rpc_error(err, &[-104, -102, -100]) {
            return Ok(None);
        }
        bail!("upstream storage RPC error: {err}");
    }
    match payload.get("result") {
        Some(serde_json::Value::String(s)) => Ok(Some(s.clone())),
        Some(serde_json::Value::Null) => Ok(None),
        other => bail!("upstream storage RPC returned unexpected result: {other:?}"),
    }
}

pub(super) async fn call_upstream_jsonrpc(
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
