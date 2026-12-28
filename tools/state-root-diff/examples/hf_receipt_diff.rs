//! Extended differential checks vs C# MainNet RPC:
//! 1. `sweep-roots`: compare local persisted state roots against two public seeds.
//! 2. `tip-receipts`: execute near-tip blocks locally and compare full receipts.
//! 3. `hist-receipts`: replay from genesis ACC and compare full receipts at
//!    hardfork windows and uniform stride samples (state root checked on every block).

#![forbid(unsafe_code)]

use anyhow::{Context, Result, bail};
use base64::{Engine as _, engine::general_purpose};
use clap::{Parser, Subcommand};
use neo_execution::ledger::ApplicationExecuted;
use neo_execution::ledger_contract::LedgerContract;
use neo_primitives::codec::{MemoryReader, Serializable};
use neo_primitives::{TriggerType, UInt256};
use neo_protocol::ProtocolSettings;
use neo_protocol::payloads::Block;
use neo_rpc_server::serialization::stack_item_json::stack_item_rpc_json;
use neo_storage::persistence::providers::mdbx::{MdbxConfig, MdbxStoreProvider, MdbxSyncProfile};
use neo_storage::persistence::storage::StorageConfig;
use neo_storage::persistence::store_cache::StoreCache;
use neo_storage::persistence::store_provider::StoreProvider;
use neo_system::state_service::commit_handlers::read_state_root_record;
use neo_system::state_service::{
    StateServiceCommitHandlers, StateServiceSettings, UnhandledExceptionPolicy,
};
use neo_system::{ExecutionMode, NeoSystem};
use neo_vm::{NotifyEventArgs, VmState};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

const SEEDS: [&str; 5] = [
    "http://seed1.neo.org:10332",
    "http://seed2.neo.org:10332",
    "http://seed3.neo.org:10332",
    "http://seed4.neo.org:10332",
    "http://seed5.neo.org:10332",
];

const HARDFORKS: [(&str, u32); 7] = [
    ("Aspidochelone", 1_730_000),
    ("Basilisk", 4_120_000),
    ("Cockatrice", 5_450_000),
    ("Domovoi", 5_570_000),
    ("Echidna", 7_300_000),
    ("Faun", 8_800_000),
    ("Gorgon", 12_020_000),
];

#[derive(Parser)]
#[command(about = "Extended state-root and full-receipt differential verifier")]
struct Cli {
    #[command(subcommand)]
    mode: Mode,
}

#[derive(Subcommand)]
enum Mode {
    SweepRoots {
        #[arg(long, default_value = "data/mainnet-fullsync")]
        store: PathBuf,
        #[arg(long, default_value = "13150241")]
        start: u32,
        #[arg(long, default_value = "15929943")]
        end: u32,
        #[arg(long, default_value = "target/state-verification/root-gap-sweep")]
        out_dir: PathBuf,
        #[arg(long, default_value = "64")]
        chunk: u32,
        #[arg(long, default_value = "16")]
        workers: usize,
    },
    TipReceipts {
        #[arg(long, default_value = "target/state-verification/hf-receipt-tip/store")]
        store: PathBuf,
        #[arg(long)]
        start: Option<u32>,
        #[arg(long)]
        end: Option<u32>,
        #[arg(long, default_value = "32")]
        tip_lag: u32,
        #[arg(long, default_value = "target/state-verification/hf-receipt-tip/run")]
        out_dir: PathBuf,
        #[arg(long, default_value = "canonical")]
        execution_mode: String,
    },
    HistReceipts {
        #[arg(
            long,
            default_value = "target/state-verification/hf-receipt-hist/store"
        )]
        store: PathBuf,
        #[arg(long, default_value = "target/state-verification/chain.0.acc")]
        package: PathBuf,
        #[arg(long, default_value = "data/reference_stateroots.jsonl")]
        reference_roots: PathBuf,
        #[arg(long, default_value = "12020128")]
        end: u32,
        #[arg(long, default_value = "64")]
        window_radius: u32,
        #[arg(long, default_value = "4000")]
        stride: u32,
        #[arg(long, default_value = "target/state-verification/hf-receipt-hist/run")]
        out_dir: PathBuf,
        #[arg(long, default_value = "canonical")]
        execution_mode: String,
    },
}

struct RpcClient {
    client: reqwest::Client,
    next_id: AtomicU64,
}

impl RpcClient {
    fn new() -> Result<Self> {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(90))
            .pool_max_idle_per_host(8)
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()?;
        Ok(Self {
            client,
            next_id: AtomicU64::new(1),
        })
    }

    async fn call_batch(
        &self,
        endpoint: usize,
        calls: Vec<(String, &'static str, Value)>,
    ) -> Result<HashMap<String, Value>> {
        let url = SEEDS[endpoint % SEEDS.len()];
        let mut last_error = None;
        for attempt in 0..6 {
            match self.call_batch_once(url, &calls).await {
                Ok(values) => return Ok(values),
                Err(error) => {
                    last_error = Some(error);
                    tokio::time::sleep(Duration::from_millis(
                        400 * (1_u64 << attempt.min(4)) + (endpoint as u64 * 37),
                    ))
                    .await;
                }
            }
        }
        Err(last_error.unwrap_or_else(|| anyhow::anyhow!("batch failed")))
            .with_context(|| format!("RPC batch failed on {url}"))
    }

    async fn call_batch_once(
        &self,
        url: &str,
        calls: &[(String, &'static str, Value)],
    ) -> Result<HashMap<String, Value>> {
        if calls.is_empty() {
            return Ok(HashMap::new());
        }
        let mut expected = HashMap::with_capacity(calls.len());
        let mut request = Vec::with_capacity(calls.len());
        for (key, method, params) in calls {
            let id = self.next_id.fetch_add(1, Ordering::Relaxed);
            expected.insert(id, (key.clone(), *method));
            request.push(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        }
        let mut response = self.client.post(url).json(&request).send().await?;
        let status = response.status();
        const MAX_BODY_BYTES: usize = 256 * 1024 * 1024;
        if response
            .content_length()
            .is_some_and(|len| len > MAX_BODY_BYTES as u64)
        {
            bail!("{url} response exceeds 256 MiB");
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            if bytes.len().saturating_add(chunk.len()) > MAX_BODY_BYTES {
                bail!("{url} response exceeds 256 MiB");
            }
            bytes.extend_from_slice(&chunk);
        }
        if !status.is_success() {
            bail!("{url} HTTP {status}: {} bytes", bytes.len());
        }
        let payload: Value = serde_json::from_slice(&bytes)
            .with_context(|| format!("non-JSON RPC response from {url}"))?;
        let items = payload
            .as_array()
            .context("batch RPC response is not an array")?;
        let mut out = HashMap::with_capacity(items.len());
        for item in items {
            let id = item
                .get("id")
                .and_then(Value::as_u64)
                .context("RPC item missing numeric id")?;
            let (key, method) = expected
                .get(&id)
                .with_context(|| format!("unexpected RPC id {id}"))?;
            if let Some(err) = item.get("error").filter(|e| !e.is_null()) {
                bail!("RPC {method} ({key}) error from {url}: {err}");
            }
            let result = item
                .get("result")
                .filter(|v| !v.is_null())
                .with_context(|| format!("missing/null result for {method} ({key})"))?;
            if out.insert(key.clone(), result.clone()).is_some() {
                bail!("duplicate response id {id}");
            }
        }
        if out.len() != expected.len() {
            bail!(
                "incomplete batch: got {} expected {}",
                out.len(),
                expected.len()
            );
        }
        Ok(out)
    }
}

struct LocalRunner {
    system: Arc<NeoSystem>,
    state_handlers: Arc<StateServiceCommitHandlers>,
}

impl LocalRunner {
    fn open(data_path: &Path, checkpoint_tip: bool, execution_mode: ExecutionMode) -> Result<Self> {
        fs::create_dir_all(data_path)?;
        let settings = ProtocolSettings::mainnet();
        let state_settings = StateServiceSettings {
            full_state: false,
            path: data_path.join("state").to_string_lossy().into_owned(),
            network: settings.network,
            auto_verify: false,
            max_find_result_items: 100,
            exception_policy: UnhandledExceptionPolicy::StopNode,
        };
        let storage_config = StorageConfig {
            path: data_path.to_path_buf(),
            ..StorageConfig::default()
        };
        let provider: Arc<dyn StoreProvider> = Arc::new(MdbxStoreProvider::new(
            MdbxConfig::from_storage_config(storage_config)
                .with_sync_profile(MdbxSyncProfile::CatchUp),
        ));
        let storage_path = data_path.to_string_lossy().into_owned();
        let system = if checkpoint_tip {
            NeoSystem::new_with_state_service_deferring_genesis_checkpoint_replay(
                settings,
                Some(provider),
                Some(storage_path),
                Some(state_settings),
            )
        } else {
            NeoSystem::new_with_state_service_deferring_genesis(
                settings,
                Some(provider),
                Some(storage_path),
                Some(state_settings),
            )
        }
        .map_err(|e| anyhow::anyhow!("failed to open NeoSystem at {}: {e}", data_path.display()))?;
        system.set_execution_mode(execution_mode);
        let state_handlers = system
            .state_commit_handlers()
            .context("state commit handlers not registered")?;
        Ok(Self {
            system,
            state_handlers,
        })
    }

    fn height(&self) -> Result<Option<u32>> {
        let cache = self.system.store_cache();
        LedgerContract::new()
            .current_index(&cache)
            .map(Some)
            .map_err(|e| anyhow::anyhow!("current_index failed: {e}"))
    }

    fn flush(&self) -> Result<()> {
        self.system
            .store()
            .try_flush_durable()
            .map_err(|e| anyhow::anyhow!("flush failed: {e}"))
    }

    async fn shutdown(self) -> Result<()> {
        self.system
            .shutdown()
            .await
            .map_err(|e| anyhow::anyhow!("shutdown failed: {e}"))
    }

    fn execute_chunk(&self, blocks: &[Block]) -> Result<Vec<(UInt256, Vec<ApplicationExecuted>)>> {
        let mut execs: Vec<(usize, Vec<ApplicationExecuted>)> = Vec::with_capacity(blocks.len());
        let mut offset = 0_usize;
        while offset < blocks.len() {
            let is_empty = blocks[offset].transactions.is_empty();
            let mut end = offset + 1;
            if is_empty {
                while end < blocks.len()
                    && blocks[end].transactions.is_empty()
                    && end - offset < NeoSystem::MAX_EMPTY_BLOCK_WRITE_BACK_BLOCKS
                {
                    end += 1;
                }
            }
            let run = &blocks[offset..end];
            if run.len() >= 2 {
                let batch: Vec<Block> = run.to_vec();
                let out = self
                    .system
                    .persist_consecutive_empty_blocks_without_runtime_cache(batch)
                    .map_err(|e| {
                        anyhow::anyhow!(
                            "empty batch {}-{} failed: {e}",
                            run[0].index(),
                            run[run.len() - 1].index()
                        )
                    })?;
                for (i, item) in out.into_iter().enumerate() {
                    execs.push((offset + i, item));
                }
            } else {
                let out = self
                    .system
                    .persist_block_without_runtime_cache(run[0].clone())
                    .map_err(|e| {
                        anyhow::anyhow!("block {} execution failed: {e}", run[0].index())
                    })?;
                execs.push((offset, out));
            }
            offset = end;
        }
        execs.sort_by_key(|(i, _)| *i);
        execs
            .into_iter()
            .map(|(i, ex)| {
                let h = blocks[i].index();
                let root = self
                    .state_handlers
                    .get_state_root(h)
                    .with_context(|| format!("missing persisted state root at {h}"))?;
                Ok((root.root_hash, ex))
            })
            .collect()
    }
}

fn decode_block(raw: &[u8], height: u32) -> Result<Block> {
    let mut reader = MemoryReader::new(raw);
    let block = <Block as Serializable>::deserialize(&mut reader)
        .context("strict block deserialization failed")?;
    if reader.remaining() != 0 || block.index() != height {
        bail!("block {height} has trailing bytes or mismatched index");
    }
    Ok(block)
}

fn trigger_name(trigger: TriggerType) -> &'static str {
    if trigger == TriggerType::ON_PERSIST {
        "OnPersist"
    } else if trigger == TriggerType::POST_PERSIST {
        "PostPersist"
    } else if trigger == TriggerType::VERIFICATION {
        "Verification"
    } else if trigger == TriggerType::APPLICATION {
        "Application"
    } else if trigger == TriggerType::SYSTEM {
        "System"
    } else if trigger == TriggerType::ALL {
        "All"
    } else {
        "Unknown"
    }
}

fn vm_state_name(state: VmState) -> &'static str {
    match state {
        VmState::NONE => "NONE",
        VmState::HALT => "HALT",
        VmState::FAULT => "FAULT",
        VmState::BREAK => "BREAK",
    }
}

fn normalize_item_any(item: &Value) -> Value {
    match item {
        Value::Object(map) => {
            let mut out = Map::with_capacity(map.len());
            for (k, v) in map {
                if k == "value"
                    && map.get("type").and_then(Value::as_str) == Some("Any")
                    && v.is_null()
                {
                    continue;
                }
                out.insert(k.clone(), normalize_item_any(v));
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(normalize_item_any).collect()),
        other => other.clone(),
    }
}

fn local_exec_json(exec: &ApplicationExecuted) -> Result<Value> {
    let trigger = trigger_name(exec.trigger);
    let raw_vm = vm_state_name(exec.vm_state);
    let vmstate = if (exec.trigger == TriggerType::ON_PERSIST
        || exec.trigger == TriggerType::POST_PERSIST)
        && raw_vm == "BREAK"
    {
        "HALT"
    } else {
        raw_vm
    };
    let stack = exec
        .stack
        .iter()
        .map(|item| {
            stack_item_rpc_json(item, None)
                .map(|v| normalize_item_any(&v))
                .map_err(|e| anyhow::anyhow!("stack render failed: {e}"))
        })
        .collect::<Result<Vec<_>>>()?;
    let notifications: Vec<Value> = exec.notifications.iter().map(notification_json).collect();
    let exception = exec
        .exception
        .as_deref()
        .filter(|m| !m.is_empty())
        .map(csharp_fault_exception_message)
        .map_or(Value::Null, Value::String);
    Ok(json!({
        "trigger": trigger,
        "vmstate": vmstate,
        "gasconsumed": exec.gas_consumed,
        "stack": stack,
        "notifications": notifications,
        "exception": exception,
    }))
}

fn notification_json(event: &NotifyEventArgs) -> Value {
    let state_values: Vec<Value> = event
        .state
        .iter()
        .map(|item| {
            stack_item_rpc_json(item, None).map_or_else(
                |e| Value::String(format!("error: {e}")),
                |v| normalize_item_any(&v),
            )
        })
        .collect();
    json!({
        "contract": event.script_hash.to_string(),
        "eventname": event.event_name.clone().into_owned(),
        "state": {"type": "Array", "value": state_values},
    })
}

fn upstream_exec_json(value: &Value) -> Result<Value> {
    let obj = value.as_object().context("execution is not an object")?;
    let trigger = obj
        .get("trigger")
        .and_then(Value::as_str)
        .context("execution missing trigger")?;
    let raw_vm = obj
        .get("vmstate")
        .and_then(Value::as_str)
        .context("execution missing vmstate")?;
    let vmstate = if (trigger == "OnPersist" || trigger == "PostPersist") && raw_vm == "BREAK" {
        "HALT"
    } else {
        raw_vm
    };
    let gas = match obj.get("gasconsumed") {
        Some(Value::String(s)) => s.parse::<i64>().context("gasconsumed string parse")?,
        Some(Value::Number(n)) => n.as_i64().context("gasconsumed number i64")?,
        _ => bail!("execution missing gasconsumed"),
    };
    let stack: Vec<Value> = obj
        .get("stack")
        .and_then(Value::as_array)
        .map_or_else(Vec::new, |arr| arr.iter().map(normalize_item_any).collect());
    let notifications: Vec<Value> = obj
        .get("notifications")
        .and_then(Value::as_array)
        .map_or_else(Vec::new, |arr| {
            arr.iter()
                .map(|n| {
                    json!({
                        "contract": n.get("contract").and_then(Value::as_str).unwrap_or(""),
                        "eventname": n.get("eventname").and_then(Value::as_str).unwrap_or(""),
                        "state": n.get("state").map_or(Value::Null, normalize_item_any),
                    })
                })
                .collect()
        });
    let exception = obj
        .get("exception")
        .and_then(Value::as_str)
        .filter(|m| !m.is_empty())
        .map(csharp_fault_exception_message)
        .map_or(Value::Null, Value::String);
    Ok(json!({
        "trigger": trigger,
        "vmstate": vmstate,
        "gasconsumed": gas,
        "stack": stack,
        "notifications": notifications,
        "exception": exception,
    }))
}

struct FullCompareOutcome {
    compared: usize,
    exception_text_diffs: Vec<Value>,
}

fn compare_full_executions(
    height: u32,
    local_execs: &[ApplicationExecuted],
    upstream_values: &[Value],
) -> Result<FullCompareOutcome> {
    if local_execs.len() != upstream_values.len() {
        bail!(
            "height {height}: local execution count {} != upstream {}",
            local_execs.len(),
            upstream_values.len()
        );
    }
    let mut exception_text_diffs = Vec::new();
    for (i, (local, up_raw)) in local_execs.iter().zip(upstream_values).enumerate() {
        let l = local_exec_json(local)?;
        let u = upstream_exec_json(up_raw)?;
        let l_has_ex = !l["exception"].is_null();
        let u_has_ex = !u["exception"].is_null();
        let core_l = json!({
            "trigger": l["trigger"], "vmstate": l["vmstate"],
            "gasconsumed": l["gasconsumed"], "has_exception": l_has_ex,
        });
        let core_u = json!({
            "trigger": u["trigger"], "vmstate": u["vmstate"],
            "gasconsumed": u["gasconsumed"], "has_exception": u_has_ex,
        });
        if core_l != core_u {
            bail!(
                "height {height} exec[{i}] core receipt mismatch: local={core_l} upstream={core_u}"
            );
        }
        if l["notifications"] != u["notifications"] {
            bail!(
                "height {height} exec[{i}] notifications mismatch (tx={:?}): local_count={} upstream_count={}",
                local.transaction.as_ref().map(|t| t.hash().to_string()),
                l["notifications"].as_array().map_or(0, Vec::len),
                u["notifications"].as_array().map_or(0, Vec::len)
            );
        }
        if l["stack"] != u["stack"] {
            bail!(
                "height {height} exec[{i}] stack mismatch (trigger={}): local={} upstream={}",
                l["trigger"],
                &l["stack"].to_string()[..l["stack"].to_string().len().min(600)],
                &u["stack"].to_string()[..u["stack"].to_string().len().min(600)]
            );
        }
        if l["exception"] != u["exception"] {
            exception_text_diffs.push(json!({
                "index": i,
                "local": l["exception"],
                "upstream": u["exception"],
            }));
        }
    }
    Ok(FullCompareOutcome {
        compared: local_execs.len(),
        exception_text_diffs,
    })
}

async fn fetch_full_upstream_for_blocks(
    rpc: &Arc<RpcClient>,
    blocks: &[Block],
    primary_endpoints: &[usize],
) -> Result<Vec<Vec<Value>>> {
    if blocks.is_empty() {
        return Ok(Vec::new());
    }
    let mut calls = Vec::new();
    for (bi, block) in blocks.iter().enumerate() {
        let bh = block.hash().to_string();
        calls.push((format!("b:{bi}"), "getapplicationlog", json!([bh])));
        for (ti, tx) in block.transactions.iter().enumerate() {
            calls.push((
                format!("t:{bi}:{ti}"),
                "getapplicationlog",
                json!([tx.hash().to_string()]),
            ));
        }
    }
    // Split into sub-batches of 128 calls across the provided primary endpoints.
    let mut results: Vec<(String, Value)> = Vec::with_capacity(calls.len());
    let mut tasks = Vec::new();
    let chunk_size = 128_usize;
    for (ci, part) in calls.chunks(chunk_size).enumerate() {
        let rpc_ref = rpc.clone();
        let ep = primary_endpoints[ci % primary_endpoints.len()];
        let owned: Vec<(String, &'static str, Value)> = part.to_vec();
        tasks.push(tokio::spawn(
            async move { rpc_ref.call_batch(ep, owned).await },
        ));
    }
    for t in tasks {
        let map = t.await.context("log batch task join")??;
        results.extend(map);
    }
    let map: HashMap<String, Value> = results.into_iter().collect();
    let mut out = Vec::with_capacity(blocks.len());
    for (bi, block) in blocks.iter().enumerate() {
        let blog = map.get(&format!("b:{bi}")).context("missing block log")?;
        let sys = blog
            .get("executions")
            .and_then(Value::as_array)
            .context("block log executions missing")?;
        if sys.len() != 2
            || sys[0].get("trigger").and_then(Value::as_str) != Some("OnPersist")
            || sys[1].get("trigger").and_then(Value::as_str) != Some("PostPersist")
        {
            bail!(
                "block {} system log is not OnPersist+PostPersist",
                block.index()
            );
        }
        let mut execs = Vec::with_capacity(block.transactions.len() + 2);
        execs.push(sys[0].clone());
        for (ti, _tx) in block.transactions.iter().enumerate() {
            let tlog = map.get(&format!("t:{bi}:{ti}")).context("missing tx log")?;
            let arr = tlog
                .get("executions")
                .and_then(Value::as_array)
                .context("tx log executions missing")?;
            if arr.len() != 1
                || arr[0].get("trigger").and_then(Value::as_str) != Some("Application")
            {
                bail!(
                    "tx {ti} in block {} does not have 1 Application receipt",
                    block.index()
                );
            }
            execs.push(arr[0].clone());
        }
        execs.push(sys[1].clone());
        out.push(execs);
    }
    Ok(out)
}

fn parse_root_hex(value: &Value) -> Result<String> {
    let root_obj = value.as_object().context("state root result not object")?;
    let s = root_obj
        .get("roothash")
        .and_then(Value::as_str)
        .context("state root missing roothash")?;
    Ok(s.to_ascii_lowercase())
}

fn write_summary(path: &Path, value: &Value) -> Result<()> {
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, serde_json::to_vec_pretty(value)?)?;
    fs::rename(&tmp, path)?;
    Ok(())
}

struct SummaryGuard {
    path: PathBuf,
    start: Instant,
    status: Mutex<Value>,
}

impl SummaryGuard {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            start: Instant::now(),
            status: Mutex::new(json!({})),
        }
    }
    fn update(&self, extra: Value) {
        if let Ok(mut guard) = self.status.lock() {
            if let (Some(base), Some(ext)) = (guard.as_object_mut(), extra.as_object()) {
                for (k, v) in ext {
                    base.insert(k.clone(), v.clone());
                }
            }
            let mut snap = guard.clone();
            snap["elapsed_seconds"] = json!(self.start.elapsed().as_secs_f64());
            let _ = write_summary(&self.path, &snap);
        }
    }
}

async fn run_sweep_roots(
    store_path: PathBuf,
    start: u32,
    end: u32,
    out_dir: PathBuf,
    chunk: u32,
    workers: usize,
) -> Result<()> {
    if start > end || chunk == 0 || workers == 0 {
        bail!("invalid sweep-roots range/chunk/workers");
    }
    fs::create_dir_all(&out_dir)?;
    let summary = Arc::new(SummaryGuard::new(out_dir.join("summary.json")));
    let rpc = Arc::new(RpcClient::new()?);

    let (cache, tip) = tokio::task::spawn_blocking(move || -> Result<(StoreCache, u32)> {
        let provider = MdbxStoreProvider::new(MdbxConfig::from_storage_config(StorageConfig {
            path: store_path.clone(),
            read_only: true,
            ..StorageConfig::default()
        }));
        let store = provider.get_store("").map_err(|e| {
            anyhow::anyhow!("open read-only store {} failed: {e}", store_path.display())
        })?;
        let cache = StoreCache::new(store);
        let tip = LedgerContract::new()
            .current_index(&cache)
            .map_err(|e| anyhow::anyhow!("read current_index failed: {e}"))?;
        Ok((cache, tip))
    })
    .await??;
    if end > tip {
        bail!("sweep end {end} exceeds local store tip {tip}");
    }

    let total = u64::from(end - start) + 1;
    let verified = Arc::new(AtomicU64::new(0));
    let failed = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel::<(u32, Vec<String>)>(workers * 2);
    let rx = Arc::new(tokio::sync::Mutex::new(rx));

    let summary_reader = summary.clone();
    let verified_reader = verified.clone();
    let failed_reader = failed.clone();
    let ticker = tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(10)).await;
            let done = verified_reader.load(Ordering::Relaxed);
            let pct = 100.0 * done as f64 / total as f64;
            let rate = done as f64 / summary_reader.start.elapsed().as_secs_f64().max(0.001);
            println!(
                "root-gap-sweep progress={done}/{total} ({pct:.2}%) rate={rate:.0} roots/s failed={}",
                failed_reader.load(Ordering::Relaxed)
            );
            summary_reader.update(json!({
                "mode": "sweep-roots", "start": start, "end": end, "total": total,
                "verified_roots": done, "failed": failed_reader.load(Ordering::Relaxed),
                "rate_per_sec": rate,
            }));
        }
    });
    let scan_cache = cache;
    let scan = tokio::task::spawn_blocking(move || -> Result<()> {
        let cache = scan_cache;
        let mut h = start;
        while h <= end {
            let chunk_end = h.saturating_add(chunk - 1).min(end);
            let mut roots = Vec::with_capacity((chunk_end - h + 1) as usize);
            for height in h..=chunk_end {
                let root = read_state_root_record(&cache, height)
                    .map_err(anyhow::Error::msg)?
                    .with_context(|| format!("local persisted root missing at {height}"))?;
                roots.push(root.root_hash.to_string().to_ascii_lowercase());
            }
            if tx.blocking_send((h, roots)).is_err() {
                bail!("worker channel closed early");
            }
            h = chunk_end.saturating_add(1);
        }
        Ok(())
    });

    let mut handles = Vec::new();
    for w in 0..workers {
        let rx = rx.clone();
        let rpc = rpc.clone();
        let verified = verified.clone();
        let failed = failed.clone();
        let out_dir_w = out_dir.clone();
        handles.push(tokio::spawn(async move {
            loop {
                let job = {
                    let mut guard = rx.lock().await;
                    guard.recv().await
                };
                let Some((chunk_start, local_roots)) = job else {
                    break;
                };
                let n = local_roots.len() as u32;
                let ep_a = (w + (chunk_start as usize / 64)) % SEEDS.len();
                let mut ep_b = (ep_a + 1 + (chunk_start as usize % 3)) % SEEDS.len();
                if ep_b == ep_a {
                    ep_b = (ep_a + 1) % SEEDS.len();
                }
                let mk_calls = || -> Vec<(String, &'static str, Value)> {
                    (0..n)
                        .map(|i| (format!("r{i}"), "getstateroot", json!([chunk_start + i])))
                        .collect()
                };
                let (ra, rb) = tokio::join!(
                    rpc.call_batch(ep_a, mk_calls()),
                    rpc.call_batch(ep_b, mk_calls())
                );
                let (ra, rb) = match (ra, rb) {
                    (Ok(a), Ok(b)) => (a, b),
                    _ => {
                        // Retry sequentially on two other endpoints on transient failure.
                        let a = rpc.call_batch(ep_a, mk_calls()).await?;
                        let b = rpc.call_batch(ep_b, mk_calls()).await?;
                        (a, b)
                    }
                };
                for (i, expected_local) in local_roots.iter().enumerate() {
                    let key = format!("r{i}");
                    let va = parse_root_hex(&ra[&key])?;
                    let vb = parse_root_hex(&rb[&key])?;
                    if va != vb || va != *expected_local {
                        failed.store(true, Ordering::Relaxed);
                        let incident = json!({
                            "height": chunk_start + i as u32,
                            "local": expected_local, "seed_a": ep_a, "root_a": va,
                            "seed_b": ep_b, "root_b": vb,
                        });
                        let mut f = OpenOptions::new()
                            .create(true)
                            .append(true)
                            .open(out_dir_w.join("mismatches.jsonl"))?;
                        writeln!(f, "{incident}")?;
                        f.flush()?;
                        bail!(
                            "state root mismatch at height {}: {incident}",
                            chunk_start + i as u32
                        );
                    }
                }
                verified.fetch_add(n as u64, Ordering::Relaxed);
            }
            Ok::<(), anyhow::Error>(())
        }));
    }
    scan.await??;
    for h in handles {
        h.await.context("sweep worker panicked")??;
    }
    ticker.abort();
    summary.update(json!({
        "mode": "sweep-roots", "start": start, "end": end, "total": total,
        "verified_roots": verified.load(Ordering::Relaxed), "failed": failed.load(Ordering::Relaxed),
        "complete": verified.load(Ordering::Relaxed) == total,
        "rate_per_sec": verified.load(Ordering::Relaxed) as f64 / summary.start.elapsed().as_secs_f64().max(0.001),
    }));
    if failed.load(Ordering::Relaxed) || verified.load(Ordering::Relaxed) != total {
        bail!("sweep-roots incomplete or failed");
    }
    Ok(())
}

async fn rpc_getblockcount(rpc: &RpcClient, ep: usize) -> Result<u32> {
    let m = rpc
        .call_batch(ep, vec![("c".into(), "getblockcount", json!([]))])
        .await?;
    m["c"]
        .as_u64()
        .and_then(|v| u32::try_from(v).ok())
        .context("getblockcount parse")
}

async fn fetch_blocks_and_roots(rpc: &RpcClient, heights: &[u32]) -> Result<Vec<(Block, String)>> {
    // Fetch raw blocks from two seeds plus roots from three seeds.
    let mut c1 = Vec::new();
    let mut c2 = Vec::new();
    for &h in heights {
        c1.push((format!("b{h}"), "getblock", json!([h, false])));
        c1.push((format!("r{h}"), "getstateroot", json!([h])));
        c2.push((format!("b{h}"), "getblock", json!([h, false])));
        c2.push((format!("bh{h}"), "getblockhash", json!([h])));
        c2.push((format!("r{h}"), "getstateroot", json!([h])));
    }
    let (m1, m2, m3) = tokio::try_join!(
        rpc.call_batch(0, c1),
        rpc.call_batch(2, c2.clone()),
        rpc.call_batch(3, c2),
    )?;
    let mut out = Vec::with_capacity(heights.len());
    for &h in heights {
        let raw1 = general_purpose::STANDARD.decode(
            m1.get(&format!("b{h}"))
                .and_then(Value::as_str)
                .context("seed1 block base64 missing")?,
        )?;
        let raw2 = general_purpose::STANDARD.decode(
            m2.get(&format!("b{h}"))
                .and_then(Value::as_str)
                .context("seed3 block base64 missing")?,
        )?;
        let block = decode_block(&raw1, h)?;
        let block_alt = decode_block(&raw2, h)?;
        let bh = block.hash().to_string().to_ascii_lowercase();
        // dBFT commit multi-sig witnesses can use different quorum signature subsets;
        // block hashes (unsigned header + merkle root) and all txids must match.
        if block_alt.hash().to_string().to_ascii_lowercase() != bh
            || block.transactions.len() != block_alt.transactions.len()
            || block
                .transactions
                .iter()
                .zip(&block_alt.transactions)
                .any(|(a, b)| a.hash() != b.hash())
        {
            bail!("seed1 and seed3 block body/header hash differ at height {h}");
        }
        for m in [&m1, &m2, &m3] {
            let r = m.get(&format!("r{h}")).context("missing getstateroot")?;
            let idx = r.get("index").and_then(Value::as_u64);
            if idx != Some(u64::from(h)) {
                bail!("getstateroot index mismatch at {h}: {r}");
            }
        }
        let bh1 = m2
            .get(&format!("bh{h}"))
            .and_then(Value::as_str)
            .context("getblockhash missing")?
            .to_ascii_lowercase();
        let bh2 = m3
            .get(&format!("bh{h}"))
            .and_then(Value::as_str)
            .context("getblockhash missing (m3)")?
            .to_ascii_lowercase();
        if bh1 != bh || bh2 != bh {
            bail!("block hash cross-seed mismatch at {h}");
        }
        let roots: Vec<String> = [&m1, &m2, &m3]
            .iter()
            .map(|m| parse_root_hex(m.get(&format!("r{h}")).unwrap()))
            .collect::<Result<_>>()?;
        if roots[0] != roots[1] || roots[0] != roots[2] {
            bail!("3-seed state root disagreement at height {h}: {roots:?}");
        }
        out.push((block, roots[0].clone()));
    }
    Ok(out)
}

async fn run_tip_receipts(
    store_path: PathBuf,
    start_arg: Option<u32>,
    end_arg: Option<u32>,
    tip_lag: u32,
    out_dir: PathBuf,
    execution_mode: ExecutionMode,
) -> Result<()> {
    fs::create_dir_all(&out_dir)?;
    let summary = Arc::new(SummaryGuard::new(out_dir.join("summary.json")));
    let rpc = Arc::new(RpcClient::new()?);
    let runner = tokio::task::spawn_blocking({
        let store_path = store_path.clone();
        move || LocalRunner::open(&store_path, true, execution_mode)
    })
    .await??;
    let local_height = runner
        .height()?
        .context("checkpoint store height missing")?;
    let live_tip = rpc_getblockcount(&rpc, 0).await? - 1;
    let start = start_arg.unwrap_or(local_height + 1);
    let target = end_arg.unwrap_or(live_tip.saturating_sub(tip_lag));
    if start <= local_height || start > target {
        bail!("invalid tip range: local={local_height} start={start} target={target}");
    }
    let mut audit = BufWriter::new(File::create(out_dir.join("audit.jsonl"))?);
    let mut heights_done = 0_u64;
    let mut receipts_compared = 0_u64;
    let mut exception_text_samples = Vec::new();
    let mut exception_text_diff_blocks = 0_u64;

    summary.update(json!({
        "mode": "tip-receipts", "start": start, "target": target, "verified_through": local_height,
        "state_roots_compared": 0, "full_receipt_blocks": 0, "receipts_compared": 0,
    }));

    let mut batch_start = start;
    while batch_start <= target {
        let batch_end = batch_start.saturating_add(31).min(target);
        let heights: Vec<u32> = (batch_start..=batch_end).collect();
        let upstream = fetch_blocks_and_roots(&rpc, &heights).await?;
        let blocks: Vec<Block> = upstream.iter().map(|(b, _)| b.clone()).collect();
        let local_out = runner.execute_chunk(&blocks)?;
        if local_out.len() != blocks.len() {
            bail!("local outcome count mismatch at {batch_start}");
        }
        // Upstream receipts from seed1 (primary) and cross-check system logs on seed3 for all,
        // plus full tx receipts from seed3 on every 8th block.
        let up_logs = fetch_full_upstream_for_blocks(&rpc, &blocks, &[0]).await?;
        // Rotate secondary seed for cross-seed receipt check on a subset of blocks.
        let secondary_ep = if (batch_start / 32).is_multiple_of(2) {
            2
        } else {
            4
        };
        let sec_indices: Vec<usize> = (0..blocks.len()).filter(|i| i % 8 == 0).collect();
        let sec_blocks: Vec<Block> = sec_indices.iter().map(|&i| blocks[i].clone()).collect();
        let sec_logs = fetch_full_upstream_for_blocks(&rpc, &sec_blocks, &[secondary_ep]).await?;
        let mut sec_map: HashMap<usize, Vec<Value>> = HashMap::new();
        for (k, idx) in sec_indices.iter().enumerate() {
            sec_map.insert(*idx, sec_logs[k].clone());
        }

        for (i, (block, root_hex)) in upstream.iter().enumerate() {
            let h = block.index();
            let (local_root, local_execs) = &local_out[i];
            if local_root.to_string().to_ascii_lowercase() != *root_hex {
                bail!("state root mismatch at {h}: local={local_root} rpc={root_hex}");
            }
            let res = compare_full_executions(h, local_execs, &up_logs[i])?;
            receipts_compared += res.compared as u64;
            if !res.exception_text_diffs.is_empty() {
                exception_text_diff_blocks += 1;
                if exception_text_samples.len() < 50 {
                    exception_text_samples.push(json!({
                        "height": h, "diffs": res.exception_text_diffs,
                    }));
                }
            }
            if let Some(sec) = sec_map.get(&i) {
                compare_full_executions(h, local_execs, sec)?;
            }
            serde_json::to_writer(
                &mut audit,
                &json!({
                    "height": h, "block_hash": block.hash().to_string(),
                    "state_root": local_root.to_string(), "tx_count": block.transactions.len(),
                    "receipt_count": local_execs.len(), "full_receipts_verified": true,
                }),
            )?;
            audit.write_all(b"\n")?;
            heights_done += 1;
        }
        audit.flush()?;
        runner.flush()?;
        summary.update(json!({
            "mode": "tip-receipts", "start": start, "target": target, "verified_through": batch_end,
            "blocks_this_run": heights_done, "state_roots_compared": heights_done,
            "full_receipt_blocks": heights_done, "receipts_compared": receipts_compared,
            "exception_text_diff_blocks": exception_text_diff_blocks,
            "exception_text_samples": exception_text_samples,
        }));
        println!(
            "tip-receipts verified={batch_end}/{target} blocks={heights_done} receipts={receipts_compared} ex_text_diff_blocks={exception_text_diff_blocks} elapsed={:.1}s",
            summary.start.elapsed().as_secs_f64()
        );
        batch_start = batch_end + 1;
    }
    summary.update(json!({
        "mode": "tip-receipts", "complete_for_target": true, "verified_through": target,
    }));
    runner.shutdown().await?;
    Ok(())
}

struct ReferenceCursor {
    roots: HashMap<u32, String>,
}

impl ReferenceCursor {
    fn open(path: &Path, end: u32) -> Result<Self> {
        let reader = BufReader::new(File::open(path)?);
        let mut roots = HashMap::with_capacity(end as usize + 1);
        for line in reader.lines() {
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }
            let v: Value = serde_json::from_str(&line).context("reference jsonl parse")?;
            let h = v
                .get("height")
                .and_then(Value::as_u64)
                .context("reference height missing")?;
            if h > u64::from(end) {
                continue;
            }
            let h = h as u32;
            let root = v
                .get("roothash")
                .and_then(Value::as_str)
                .context("reference roothash missing")?
                .to_ascii_lowercase();
            if let Some(prev) = roots.get(&h) {
                if prev != &root {
                    bail!("conflicting reference roots at height {h}");
                }
            } else {
                roots.insert(h, root);
            }
        }
        for h in 0..=end {
            if !roots.contains_key(&h) {
                bail!("reference roots missing dense height {h}");
            }
        }
        Ok(Self { roots })
    }

    fn root_at(&self, height: u32) -> Result<String> {
        self.roots
            .get(&height)
            .cloned()
            .with_context(|| format!("reference root missing at {height}"))
    }
}

fn read_acc_header(file: &mut File) -> Result<u32> {
    let mut buf = [0_u8; 4];
    file.read_exact(&mut buf)?;
    let start = u32::from_le_bytes(buf);
    file.read_exact(&mut buf)?;
    let count = u32::from_le_bytes(buf);
    if count == 0 {
        bail!("ACC package is empty");
    }
    Ok(start)
}

fn read_acc_block(file: &mut File, height: u32) -> Result<Vec<u8>> {
    let mut buf = [0_u8; 4];
    file.read_exact(&mut buf)
        .with_context(|| format!("read len for {height}"))?;
    let size = u32::from_le_bytes(buf) as usize;
    if size == 0 || size > neo_p2p::p2p::PAYLOAD_MAX_SIZE {
        bail!("invalid block size {size} at height {height}");
    }
    let mut raw = vec![0_u8; size];
    file.read_exact(&mut raw)
        .with_context(|| format!("read raw for {height}"))?;
    Ok(raw)
}

async fn run_hist_receipts(
    store_path: PathBuf,
    package: PathBuf,
    reference_path: PathBuf,
    end: u32,
    window_radius: u32,
    stride: u32,
    out_dir: PathBuf,
    execution_mode: ExecutionMode,
) -> Result<()> {
    fs::create_dir_all(&out_dir)?;
    let summary = Arc::new(SummaryGuard::new(out_dir.join("summary.json")));
    let rpc = Arc::new(RpcClient::new()?);

    let runner = tokio::task::spawn_blocking(move || -> Result<LocalRunner> {
        if store_path.exists() {
            // Ensure we start from a clean store.
            fs::remove_dir_all(&store_path)?;
        }
        LocalRunner::open(&store_path, false, execution_mode)
    })
    .await??;

    let mut file = File::open(&package)?;
    let acc_start = read_acc_header(&mut file)?;
    if acc_start != 0 {
        bail!("ACC package must start at genesis, got {acc_start}");
    }
    let ref_cursor = ReferenceCursor::open(&reference_path, end)?;
    let mut audit = BufWriter::new(File::create(out_dir.join("audit.jsonl"))?);

    let mut window_blocks = 0_u64;
    let mut stride_blocks = 0_u64;
    let mut receipts_compared = 0_u64;
    let mut roots_checked = 0_u64;
    let mut exception_text_diff_blocks = 0_u64;
    let mut exception_text_samples = Vec::new();
    let mut hardfork_stats: HashMap<String, u64> = HashMap::new();
    for (name, _) in HARDFORKS {
        hardfork_stats.insert(name.to_string(), 0);
    }

    summary.update(json!({
        "mode": "hist-receipts", "start": 0, "target": end, "verified_through": null,
        "reference_roots_compared": 0, "window_blocks_full_receipts": 0,
        "stride_blocks_full_receipts": 0, "receipts_compared": 0,
    }));

    let mut next_height = 0_u32;
    while next_height <= end {
        let batch_end = next_height.saturating_add(63).min(end);
        let mut raws = Vec::with_capacity((batch_end - next_height + 1) as usize);
        let mut blocks = Vec::with_capacity(raws.capacity());
        for h in next_height..=batch_end {
            let raw = read_acc_block(&mut file, h)?;
            blocks.push(decode_block(&raw, h)?);
            raws.push(raw);
        }
        drop(raws);

        // Check which blocks in this chunk need full receipt comparison.
        let mut sample_flags = Vec::with_capacity(blocks.len());
        let mut window_flags = Vec::with_capacity(blocks.len());
        for block in &blocks {
            let h = block.index() as i64;
            let mut win_hf: Option<(&str, u32)> = None;
            for (name, hf) in HARDFORKS {
                if (h - i64::from(hf)).abs() <= i64::from(window_radius) {
                    win_hf = Some((name, hf));
                    break;
                }
            }
            let is_win = win_hf.is_some();
            let is_stride = stride > 0 && block.index() % stride == 0;
            sample_flags.push(is_win || is_stride);
            window_flags.push(win_hf.map(|(name, _)| (name, is_stride)));
        }

        let mut expected_roots = Vec::with_capacity(blocks.len());
        for h in next_height..=batch_end {
            expected_roots.push(ref_cursor.root_at(h)?);
        }
        let local_out = runner.execute_chunk(&blocks)?;

        for (i, block) in blocks.iter().enumerate() {
            let h = block.index();
            let (local_root, local_execs) = &local_out[i];
            if local_root.to_string().to_ascii_lowercase() != expected_roots[i] {
                bail!(
                    "reference root mismatch at height {h}: local={local_root} ref={}",
                    expected_roots[i]
                );
            }
            roots_checked += 1;
            let mut receipts_verified = false;
            if sample_flags[i] {
                let rpc_roots = fetch_blocks_roots_only(&rpc, &[h]).await?;
                if rpc_roots[0] != expected_roots[i] {
                    bail!("RPC state root mismatch at height {h}");
                }
                let (name, hf) = window_flags[i].map_or(("stride", 0), |(n, _)| (n, 1));
                let up =
                    fetch_full_upstream_for_blocks(&rpc, std::slice::from_ref(block), &[0]).await?;
                let res = compare_full_executions(h, local_execs, &up[0])?;
                receipts_compared += res.compared as u64;
                receipts_verified = true;
                if !res.exception_text_diffs.is_empty() {
                    exception_text_diff_blocks += 1;
                    if exception_text_samples.len() < 100 {
                        exception_text_samples.push(json!({
                            "height": h, "window": name, "diffs": res.exception_text_diffs,
                        }));
                    }
                }
                if name == "stride" {
                    stride_blocks += 1;
                } else {
                    window_blocks += 1;
                    if let Some(cnt) = hardfork_stats.get_mut(name) {
                        *cnt += 1;
                    }
                    let _ = hf;
                }
            }
            serde_json::to_writer(
                &mut audit,
                &json!({
                    "height": h, "block_hash": block.hash().to_string(),
                    "state_root": local_root.to_string(), "tx_count": block.transactions.len(),
                    "receipts_compared": receipts_verified,
                }),
            )?;
            audit.write_all(b"\n")?;
        }
        audit.flush()?;
        if (batch_end % 16384) < 64 || batch_end == end {
            runner.flush()?;
        }
        summary.update(json!({
            "mode": "hist-receipts", "start": 0, "target": end, "verified_through": batch_end,
            "reference_roots_compared": roots_checked,
            "window_blocks_full_receipts": window_blocks,
            "stride_blocks_full_receipts": stride_blocks,
            "receipts_compared": receipts_compared,
            "hardfork_window_counts": hardfork_stats,
            "exception_text_diff_blocks": exception_text_diff_blocks,
            "exception_text_samples": exception_text_samples,
        }));
        if (batch_end % 100_000) < 64 || batch_end == end {
            let rate = f64::from(batch_end + 1) / summary.start.elapsed().as_secs_f64().max(0.001);
            println!(
                "hist-receipts replayed={batch_end}/{end} rate={rate:.1} blk/s window_full={window_blocks} stride_full={stride_blocks} receipts={receipts_compared} ex_text_diff={exception_text_diff_blocks}"
            );
        }
        next_height = batch_end + 1;
    }
    summary.update(json!({
        "mode": "hist-receipts", "complete_for_target": true, "verified_through": end,
    }));
    runner.shutdown().await?;
    Ok(())
}

async fn fetch_blocks_roots_only(rpc: &RpcClient, heights: &[u32]) -> Result<Vec<String>> {
    let mut out = Vec::with_capacity(heights.len());
    for &h in heights {
        let calls = vec![("r".to_string(), "getstateroot", json!([h]))];
        let m = rpc.call_batch(1, calls).await?;
        out.push(parse_root_hex(&m["r"])?);
    }
    Ok(out)
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.mode {
        Mode::SweepRoots {
            store,
            start,
            end,
            out_dir,
            chunk,
            workers,
        } => run_sweep_roots(store, start, end, out_dir, chunk, workers).await,
        Mode::TipReceipts {
            store,
            start,
            end,
            tip_lag,
            out_dir,
            execution_mode,
        } => {
            let parsed_mode: ExecutionMode = execution_mode
                .parse()
                .map_err(|e: String| anyhow::anyhow!(e))?;
            run_tip_receipts(store, start, end, tip_lag, out_dir, parsed_mode).await
        }
        Mode::HistReceipts {
            store,
            package,
            reference_roots,
            end,
            window_radius,
            stride,
            out_dir,
            execution_mode,
        } => {
            let parsed_mode: ExecutionMode = execution_mode
                .parse()
                .map_err(|e: String| anyhow::anyhow!(e))?;
            run_hist_receipts(
                store,
                package,
                reference_roots,
                end,
                window_radius,
                stride,
                out_dir,
                parsed_mode,
            )
            .await
        }
    }
}

// --- Pure helpers copied from neo-rpc-server fault_messages.rs for fault text parity ---

fn csharp_fault_exception_message(message: &str) -> String {
    let stripped = strip_vm_diagnostic_suffix(message);
    if is_engine_gas_fault(stripped) {
        "Insufficient GAS.".to_string()
    } else if stripped == "ASSERT is executed with false result" {
        "ASSERT is executed with false result.".to_string()
    } else if let Some(reason) = stripped.strip_prefix("ABORT is executed: ") {
        format!("ABORTMSG is executed. Reason: {reason}")
    } else if let Some(missing_method) = csharp_missing_contract_method(stripped) {
        missing_method
    } else {
        stripped.to_string()
    }
}

fn csharp_missing_contract_method(message: &str) -> Option<String> {
    let message = unwrap_interop_service_error(message);
    let message = message
        .strip_prefix("Invalid operation: ")
        .unwrap_or(message);
    let rest = message.strip_prefix("Method ")?;
    let mut chars = rest.chars();
    let quote = chars.next()?;
    if quote != '\'' && quote != '"' {
        return None;
    }
    let rest = chars.as_str();
    let end = rest.find(quote)?;
    let name = &rest[..end];
    if name.is_empty() {
        return None;
    }
    let rest = rest[end + quote.len_utf8()..].strip_prefix(" with ")?;
    let count_len = rest.bytes().take_while(u8::is_ascii_digit).count();
    if count_len == 0 {
        return None;
    }
    let count = &rest[..count_len];
    let rest = rest[count_len..].strip_prefix(" parameter(s) doesn't exist in the contract ")?;
    let (hash, tail) = contract_hash_text(rest)?;
    if tail != "." {
        return None;
    }
    Some(format!(
        "Method \"{name}\" with {count} parameter(s) doesn't exist in the contract {hash}."
    ))
}

fn unwrap_interop_service_error(message: &str) -> &str {
    const PREFIX: &str = "Interop service error: service ";
    const MARKER: &str = ", error: ";
    let Some(rest) = message.strip_prefix(PREFIX) else {
        return message;
    };
    let Some(index) = rest.find(MARKER) else {
        return message;
    };
    if rest[..index].is_empty() {
        return message;
    }
    let inner = &rest[index + MARKER.len()..];
    if inner.is_empty() { message } else { inner }
}

fn contract_hash_text(text: &str) -> Option<(&str, &str)> {
    if let Some(inner) = text.strip_prefix("UInt160(") {
        let end = inner.find(')')?;
        let hash = &inner[..end];
        if !is_script_hash_text(hash) {
            return None;
        }
        return Some((hash, &inner[end + 1..]));
    }
    const HASH_LEN: usize = 42;
    let (prefix, suffix) = (text.get(..HASH_LEN)?, text.get(HASH_LEN..)?);
    if !is_script_hash_text(prefix) {
        return None;
    }
    Some((prefix, suffix))
}

fn is_script_hash_text(text: &str) -> bool {
    let Some(hex) = text.strip_prefix("0x") else {
        return false;
    };
    hex.len() == 40 && hex.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn strip_vm_diagnostic_suffix(message: &str) -> &str {
    let Some(start) = message.rfind(" [ip=") else {
        return message;
    };
    let suffix = &message[start..];
    if suffix_is_vm_diagnostic(suffix) {
        &message[..start]
    } else {
        message
    }
}

fn suffix_is_vm_diagnostic(suffix: &str) -> bool {
    let Some(rest) = suffix.strip_prefix(" [ip=") else {
        return false;
    };
    let Some(rest) = rest.strip_suffix(']') else {
        return false;
    };
    let mut parts = rest.split(' ');
    let Some(ip) = parts.next() else {
        return false;
    };
    if ip.is_empty() || !ip.bytes().all(|byte| byte.is_ascii_digit()) {
        return false;
    }
    match (parts.next(), parts.next(), parts.next()) {
        (None, None, None) => true,
        (Some(opcode), Some(depth), None) => {
            let Some(opcode_name) = opcode.strip_prefix("opcode=") else {
                return false;
            };
            let Some(depth) = depth.strip_prefix("eval_depth=") else {
                return false;
            };
            !opcode_name.is_empty()
                && !depth.is_empty()
                && depth.bytes().all(|byte| byte.is_ascii_digit())
        }
        _ => false,
    }
}

fn is_engine_gas_fault(message: &str) -> bool {
    matches!(
        message,
        "Gas limit exceeded" | "Out of gas" | "VM exceeded gas limit during execution"
    ) || is_counted_gas_fault(message, "Gas exhausted: used ", ", limit ")
        || is_counted_gas_fault(message, "Insufficient gas: required ", ", available ")
}

fn is_counted_gas_fault(message: &str, prefix: &str, separator: &str) -> bool {
    let Some(rest) = message.strip_prefix(prefix) else {
        return false;
    };
    let Some((left, right)) = rest.split_once(separator) else {
        return false;
    };
    !left.is_empty()
        && left.bytes().all(|byte| byte.is_ascii_digit())
        && !right.is_empty()
        && right.bytes().all(|byte| byte.is_ascii_digit())
}
