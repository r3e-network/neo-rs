//! Mempool behavioral, conflict, eviction, and ordering differential handler.

use crate::rpc_ops::build_blocks_from_req;
use crate::{DEFAULT_TIMESTAMP_MS, build_settings_from_req, open_oracle_system};
use neo_cryptography::MerkleTree;
use neo_execution::{LedgerContract, NativeHelpers};
use neo_primitives::codec::{MemoryReader, Serializable};
use neo_primitives::{UInt160, UInt256, VerifyResult};
use neo_protocol::payloads::{Block, Header, Transaction, Witness};
use neo_storage::persistence::{PersistenceDataCache, StoreCache};
use neo_system::ExecutionMode;
use neo_system::mempool::{
    AdmissionChainPort, ChainQuery, ChainQueryError, ChainQueryResult, admit_transaction,
};
use neo_vm::OpCode;
use serde_json::{Value, json};
use tokio::runtime::Runtime;

struct HarnessChain<'a> {
    store_cache: &'a StoreCache,
    settings: &'a neo_protocol::ProtocolSettings,
    ledger: LedgerContract,
}

impl AdmissionChainPort for HarnessChain<'_> {
    fn snapshot(&self) -> &PersistenceDataCache {
        self.store_cache.data_cache()
    }

    fn chain_height(&self) -> u32 {
        self.ledger.current_index(self.store_cache).unwrap_or(0)
    }

    fn contains_transaction(&self, hash: &UInt256) -> ChainQueryResult<bool> {
        self.ledger
            .contains_transaction(self.store_cache, hash)
            .map_err(|e| ChainQueryError::new(ChainQuery::TransactionExistence, e.to_string()))
    }

    fn max_traceable_blocks(&self) -> u32 {
        self.ledger
            .max_traceable_blocks_snapshot(self.store_cache, self.settings)
            .unwrap_or(self.settings.max_traceable_blocks)
    }

    fn contains_conflict_hash(
        &self,
        hash: &UInt256,
        signers: &[UInt160],
        max_traceable_blocks: u32,
    ) -> ChainQueryResult<bool> {
        self.ledger
            .contains_conflict_hash(self.store_cache, hash, signers, max_traceable_blocks)
            .map_err(|e| ChainQueryError::new(ChainQuery::ConflictExistence, e.to_string()))
    }

    fn check_transaction_presence_fast(
        &self,
        hash: &UInt256,
        signers: &[UInt160],
    ) -> Option<ChainQueryResult<neo_execution::TransactionPresence>> {
        Some(
            self.ledger
                .check_transaction_presence_lazy(self.store_cache, hash, signers, self.settings)
                .map_err(|e| ChainQueryError::new(ChainQuery::TransactionExistence, e.to_string())),
        )
    }
}

fn verify_result_name(r: VerifyResult) -> &'static str {
    match r {
        VerifyResult::Succeed => "Succeed",
        VerifyResult::AlreadyExists => "AlreadyExists",
        VerifyResult::AlreadyInPool => "AlreadyInPool",
        VerifyResult::OutOfMemory => "OutOfMemory",
        VerifyResult::UnableToVerify => "UnableToVerify",
        VerifyResult::Invalid => "Invalid",
        VerifyResult::InvalidScript => "InvalidScript",
        VerifyResult::InvalidAttribute => "InvalidAttribute",
        VerifyResult::InvalidSignature => "InvalidSignature",
        VerifyResult::OverSize => "OverSize",
        VerifyResult::Expired => "Expired",
        VerifyResult::InsufficientFunds => "InsufficientFunds",
        VerifyResult::PolicyFail => "PolicyFail",
        VerifyResult::HasConflicts => "HasConflicts",
        VerifyResult::NotYetValid => "NotYetValid",
        VerifyResult::Unknown => "Unknown",
        VerifyResult::LocalFailure => "LocalFailure",
    }
}

pub(crate) fn handle_mempool_sim(req: &Value, rt: &Runtime) -> Value {
    let (mut settings, _) = match build_settings_from_req(req) {
        Ok(v) => v,
        Err(e) => return json!({ "harness_error": e }),
    };
    if let Some(cap) = req.get("max_transactions").and_then(Value::as_u64) {
        settings.memory_pool_max_transactions = i32::try_from(cap).unwrap_or(50_000);
    }

    let _guard = rt.enter();
    let (system, _tempdir) = match open_oracle_system(req, settings.clone(), None) {
        Ok(s) => s,
        Err(e) => return json!({ "harness_error": e }),
    };

    let genesis_hash = system.genesis_block().hash();
    let built_blocks = match build_blocks_from_req(req, genesis_hash, &settings) {
        Ok(b) => b,
        Err(e) => {
            let _ = rt.block_on(system.shutdown());
            return json!({ "harness_error": e });
        }
    };
    for (pb, eb) in built_blocks {
        let h = pb.index();
        if let Err(e) = system.persist_block_with_execution_mode(eb, ExecutionMode::Auto) {
            let _ = rt.block_on(system.shutdown());
            return json!({ "harness_error": format!("persist_block {h}: {e}") });
        }
    }

    let mut results = Vec::new();
    let mempool = system.mempool();
    if let Some(steps) = req.get("steps").and_then(Value::as_array) {
        for step in steps {
            let action = step.get("action").and_then(Value::as_str).unwrap_or("");
            match action {
                "try_add" => {
                    let tx_bytes =
                        match hex::decode(step.get("tx_hex").and_then(Value::as_str).unwrap_or(""))
                        {
                            Ok(b) => b,
                            Err(e) => {
                                let _ = rt.block_on(system.shutdown());
                                return json!({ "harness_error": format!("bad tx_hex: {e}") });
                            }
                        };
                    let mut reader = MemoryReader::new(&tx_bytes);
                    let res = match <Transaction as Serializable>::deserialize(&mut reader) {
                        Ok(tx) => {
                            let store_cache = match system.try_read_snapshot() {
                                Ok(cache) => cache,
                                Err(_) => system.store_cache(),
                            };
                            let chain = HarnessChain {
                                store_cache: &store_cache,
                                settings: &settings,
                                ledger: LedgerContract::new(),
                            };
                            let mut pool = mempool.lock();
                            admit_transaction(&mut pool, &tx, &chain, &settings)
                        }
                        Err(_) => VerifyResult::Invalid,
                    };
                    results.push(json!({
                        "action": "try_add",
                        "result": verify_result_name(res),
                    }));
                }
                "persist_block" => {
                    let snap = system.store_cache();
                    let ledger = LedgerContract::new();
                    let prev_hash = ledger
                        .current_hash(&snap)
                        .unwrap_or_else(|_| UInt256::zero());
                    let next_index = ledger.current_index(&snap).unwrap_or(0) + 1;
                    let timestamp = step
                        .get("timestamp")
                        .and_then(Value::as_u64)
                        .unwrap_or(DEFAULT_TIMESTAMP_MS + u64::from(next_index) * 15_000);
                    let mut txs = Vec::new();
                    let mut tx_hashes = Vec::new();
                    if let Some(tx_arr) = step.get("txs").and_then(Value::as_array) {
                        for t in tx_arr {
                            let tx_bytes =
                                hex::decode(t.as_str().unwrap_or("")).unwrap_or_default();
                            let mut reader = MemoryReader::new(&tx_bytes);
                            let tx = match <Transaction as Serializable>::deserialize(&mut reader) {
                                Ok(tx) => tx,
                                Err(e) => {
                                    let _ = rt.block_on(system.shutdown());
                                    return json!({ "harness_error": format!("tx deserialize: {e}") });
                                }
                            };
                            tx_hashes.push(tx.hash());
                            txs.push(tx);
                        }
                    }
                    let merkle = MerkleTree::compute_root(&tx_hashes).unwrap_or_else(UInt256::zero);
                    let mut header = Header::new();
                    header.set_version(0);
                    header.set_prev_hash(prev_hash);
                    header.set_merkle_root(merkle);
                    header.set_timestamp(timestamp);
                    header.set_nonce(0);
                    header.set_index(next_index);
                    header.set_primary_index(0);
                    header.set_next_consensus(NativeHelpers::get_bft_address(
                        &settings.standby_validators(),
                    ));
                    header.witness =
                        Witness::new_with_scripts(Vec::new(), vec![OpCode::PUSH1.byte()]);
                    let block = Block {
                        header,
                        transactions: txs,
                    };
                    let exec_block = block.clone();
                    if let Err(e) =
                        system.persist_block_with_execution_mode(exec_block, ExecutionMode::Auto)
                    {
                        let _ = rt.block_on(system.shutdown());
                        return json!({ "harness_error": format!("persist_block {next_index}: {e}") });
                    }
                    let post_cache = system.store_cache();
                    mempool.lock().update_pool_for_block_persisted(
                        &block,
                        post_cache.data_cache(),
                        &settings,
                        false,
                    );
                    results.push(json!({
                        "action": "persist_block",
                        "index": next_index,
                    }));
                }
                "sorted_verified" => {
                    let limit = step
                        .get("max_count")
                        .and_then(Value::as_i64)
                        .map_or(usize::MAX, |n| if n < 0 { usize::MAX } else { n as usize });
                    let sorted = mempool.lock().get_sorted_verified_transactions(limit);
                    let hashes: Vec<String> = sorted.iter().map(|t| t.hash().to_string()).collect();
                    results.push(json!({
                        "action": "sorted_verified",
                        "hashes": hashes,
                    }));
                }
                "snapshot_state" => {
                    let pool = mempool.lock();
                    let (verified, unverified) = pool.verified_and_unverified_transactions();
                    let v_hashes: Vec<String> =
                        verified.iter().map(|t| t.hash().to_string()).collect();
                    let u_hashes: Vec<String> =
                        unverified.iter().map(|t| t.hash().to_string()).collect();
                    results.push(json!({
                        "action": "snapshot_state",
                        "count": pool.count(),
                        "verified_count": pool.verified_count(),
                        "unverified_count": pool.unverified_count(),
                        "verified_hashes": v_hashes,
                        "unverified_hashes": u_hashes,
                    }));
                }
                other => {
                    let _ = rt.block_on(system.shutdown());
                    return json!({ "harness_error": format!("unknown mempool_sim action: {other}") });
                }
            }
        }
    }

    if let Err(e) = rt.block_on(system.shutdown()) {
        return json!({ "harness_error": format!("NeoSystem shutdown: {e}") });
    }
    json!({ "results": results })
}
