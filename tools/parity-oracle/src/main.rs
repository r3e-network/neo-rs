//! Persistent NDJSON differential parity runner for `neo-rs` against C# Neo v3.11.3.

#![forbid(unsafe_code)]

#[global_allocator]
static GLOBAL_ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

mod codec_ops;
mod consensus_fsm_ops;
mod mempool_ops;
mod oracle_ops;
mod plugins_rpc_ops;
mod rpc_ops;
use codec_ops::{handle_dbft_decode, handle_p2p_decode};
use consensus_fsm_ops::handle_consensus_fsm;
use mempool_ops::handle_mempool_sim;
use oracle_ops::{handle_oracle_filter, handle_oracle_policy};
use plugins_rpc_ops::handle_plugins_rpc_batch;
use rpc_ops::{build_blocks_from_req, handle_rpc_batch};

use neo_cryptography::{ECCurve, ECPoint, MerkleTree};
use neo_execution::ContractState;
use neo_execution::application_engine::ApplicationEngine;
use neo_execution::genesis::create_genesis_block;
use neo_execution::ledger::validation::{
    LedgerWitnessHashResolver, TransactionVerificationContext, verify_header,
    verify_transaction_state_dependent, verify_transaction_state_independent,
};
use neo_execution::manifest::ContractManifest;
use neo_execution::native::composition::standard_native_services;
use neo_execution::native::{NativeContract, NativeHelpers};
use neo_execution::{ContractManagement, GasToken, LedgerContract, NeoToken, PolicyContract};
use neo_mpt::{MemorySnapshot, Trie};
use neo_primitives::codec::{MemoryReader, Serializable, SerializableExtensions};
use neo_primitives::trigger_type::TriggerType;
use neo_primitives::{CallFlags, UInt160, UInt256, Verifiable, VerifyResult, WitnessScope};
use neo_protocol::payloads::Block as ExecutionBlock;
use neo_protocol::payloads::{Block, Header, Signer, Transaction, Witness, WitnessRule};
use neo_protocol::{Hardfork, ProtocolSettings};
use neo_storage::persistence::providers::MemoryStore;
use neo_storage::persistence::providers::mdbx::{MdbxConfig, MdbxStoreProvider, TieringPolicy};
use neo_storage::persistence::storage::StorageConfig;
use neo_storage::persistence::{
    PersistenceDataCache, ReadOnlyStoreGeneric, Store, StoreCache, StoreProvider, TrackState,
};
use neo_storage::{SeekDirection, StorageItem, StorageKey};
use neo_system::state_service::record_schema::namespace_id as state_root_namespace_id;
use neo_system::state_service::{StateServiceSettings, UnhandledExceptionPolicy};
use neo_system::{ExecutionMode, NeoSystem};
use neo_vm::{BinarySerializer, ExecutionEngineLimits, Interoperable, OpCode, StackItem, VmState};
use num_bigint::BigInt;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{self, BufRead, Write};
use std::sync::Arc;
use tokio::runtime::Runtime;

const DEFAULT_TIMESTAMP_MS: u64 = 1_700_000_000_000;
const DEFAULT_GAS_LIMIT: i64 = 20_000_000_000;

const MAINNET_COMMITTEE_HEX: [&str; 7] = [
    "03b209fd4f53a7170ea4444e0cb0a6bb6a53c2bd016926989cf85f9b0fba17a70c",
    "02df48f60e8f3e01c48ff40b9b7f1310d7a8b2a193188befe1c2e3df740e895093",
    "03b8d9d5771d8f513aa0869b9cc8d50986403b78c6da36890638c3d46a5adce04a",
    "02ca0e27697b9c248f6f16e085fd0061e26f44da85b58ee835c110caa5ec3ba554",
    "024c7b7fb6c310fccf1ba33b082519d82964ea93868d676662d4a59ad548df0e7d",
    "02aaec38470f6aad0042c6e877cfd8087d2676b0f516fddd362801b9bd3936399e",
    "02486fd15702c4490a26703112a5cc1d0923fd697a33406bd5a1c00e0013b09a70",
];

fn main() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());

    for line in stdin.lock().lines() {
        let Ok(line) = line else {
            break;
        };
        if line.trim().is_empty() {
            continue;
        }
        let response = match serde_json::from_str::<Value>(&line) {
            Ok(req) => handle_request(&req, &rt),
            Err(err) => json!({ "harness_error": format!("JSON parse error: {err}") }),
        };
        if out.write_all(b"@PARITY@").is_err()
            || serde_json::to_writer(&mut out, &response).is_err()
            || out.write_all(b"\n").is_err()
            || out.flush().is_err()
        {
            break;
        }
    }
}

fn handle_request(req: &Value, rt: &Runtime) -> Value {
    let op = req.get("op").and_then(Value::as_str).unwrap_or("");
    match op {
        "capabilities" => handle_capabilities(),
        "native_surface" => handle_native_surface(req),
        "exec_script" => handle_exec_script(req),
        "exec_trace" => handle_exec_trace(req),
        "exec_block" => handle_exec_block(req),
        "exec_blocks" => handle_exec_blocks(req, rt),
        "parse_manifest" => handle_parse_manifest(req),
        "verify_signer" => handle_verify_signer(req),
        "verify_tx" => handle_verify_tx(req),
        "verify_header" => handle_verify_header(req),
        "p2p_decode" => handle_p2p_decode(req),
        "dbft_decode" => handle_dbft_decode(req),
        "rpc_batch" | "state_rpc_batch" => handle_rpc_batch(req, rt),
        "mempool_sim" => handle_mempool_sim(req, rt),
        "oracle_filter" => handle_oracle_filter(req),
        "oracle_policy" => handle_oracle_policy(req, rt),
        "consensus_fsm" => handle_consensus_fsm(req, rt),
        "plugins_rpc_batch" => handle_plugins_rpc_batch(req, rt),
        _ => json!({ "harness_error": format!("unknown op: {op}") }),
    }
}

fn handle_capabilities() -> Value {
    json!({
        "client": "neo-rs",
        "version": env!("CARGO_PKG_VERSION"),
        "hardfork_schedule": true,
        "hardforks": [
            "pre_aspidochelone", "aspidochelone", "basilisk", "cockatrice",
            "domovoi", "echidna", "faun", "gorgon", "huyao", "iara"
        ],
        "ops": [
            "capabilities", "native_surface", "exec_script", "exec_trace", "exec_block", "exec_blocks",
            "parse_manifest", "verify_signer", "verify_tx", "verify_header",
            "p2p_decode", "dbft_decode", "consensus_fsm", "mempool_sim",
            "oracle_filter", "oracle_policy", "rpc_batch", "state_rpc_batch",
            "plugins_rpc_batch"
        ],
    })
}

pub(crate) fn build_settings(hardfork: &str) -> Result<(ProtocolSettings, bool), String> {
    let all_config_forks = [
        Hardfork::HfAspidochelone,
        Hardfork::HfBasilisk,
        Hardfork::HfCockatrice,
        Hardfork::HfDomovoi,
        Hardfork::HfEchidna,
        Hardfork::HfFaun,
        Hardfork::HfGorgon,
        Hardfork::HfHuyao,
    ];
    let max_idx: isize = match hardfork {
        "pre_aspidochelone" => -1,
        "aspidochelone" => 0,
        "basilisk" => 1,
        "cockatrice" => 2,
        "domovoi" => 3,
        "echidna" => 4,
        "faun" => 5,
        "gorgon" => 6,
        "huyao" | "iara" => 7,
        _ => return Err(format!("unknown hardfork preset: {hardfork}")),
    };

    let mut hardforks = HashMap::new();
    for (idx, &hf) in all_config_forks.iter().enumerate() {
        let height = if (idx as isize) <= max_idx {
            0
        } else {
            u32::MAX
        };
        hardforks.insert(hf, height);
    }

    let standby_committee = MAINNET_COMMITTEE_HEX
        .iter()
        .map(|h| {
            let bytes = hex::decode(h).map_err(|e| format!("bad pubkey hex: {e}"))?;
            ECPoint::from_bytes_with_curve(ECCurve::secp256r1(), &bytes)
                .map_err(|e| format!("bad pubkey point: {e}"))
        })
        .collect::<Result<Vec<_>, _>>()?;

    let mut settings = ProtocolSettings::default_settings();
    settings.network = 860_833_102;
    settings.address_version = 0x35;
    settings.standby_committee = standby_committee;
    settings.validators_count = 7;
    settings.milliseconds_per_block = 15_000;
    settings.max_transactions_per_block = 512;
    settings.max_valid_until_block_increment = 5_760;
    settings.memory_pool_max_transactions = 50_000;
    settings.max_traceable_blocks = 2_102_400;
    settings.initial_gas_distribution = 5_200_000_000_000_000;
    settings.hardforks = hardforks;

    Ok((settings, hardfork == "iara"))
}

pub(crate) fn build_settings_from_req(req: &Value) -> Result<(ProtocolSettings, bool), String> {
    let hardfork = req
        .get("hardfork")
        .and_then(Value::as_str)
        .unwrap_or("huyao");
    let (mut settings, mut activate_iara) = build_settings(hardfork)?;
    if let Some(sched) = req.get("hardfork_schedule").and_then(Value::as_object) {
        let all_config_forks = [
            Hardfork::HfAspidochelone,
            Hardfork::HfBasilisk,
            Hardfork::HfCockatrice,
            Hardfork::HfDomovoi,
            Hardfork::HfEchidna,
            Hardfork::HfFaun,
            Hardfork::HfGorgon,
            Hardfork::HfHuyao,
        ];
        settings.hardforks.clear();
        for &hf in &all_config_forks {
            settings.hardforks.insert(hf, u32::MAX);
        }
        activate_iara = false;
        for (name, val) in sched {
            let hf = match name.as_str() {
                "aspidochelone" => Hardfork::HfAspidochelone,
                "basilisk" => Hardfork::HfBasilisk,
                "cockatrice" => Hardfork::HfCockatrice,
                "domovoi" => Hardfork::HfDomovoi,
                "echidna" => Hardfork::HfEchidna,
                "faun" => Hardfork::HfFaun,
                "gorgon" => Hardfork::HfGorgon,
                "huyao" => Hardfork::HfHuyao,
                other => {
                    return Err(format!("unknown hardfork in hardfork_schedule: {other}"));
                }
            };
            let height = val
                .as_u64()
                .and_then(|v| u32::try_from(v).ok())
                .ok_or_else(|| format!("invalid activation height for {name}: {val}"))?;
            settings.hardforks.insert(hf, height);
        }
    }
    Ok((settings, activate_iara))
}

fn create_genesis_cache(
    settings: &ProtocolSettings,
    activate_iara: bool,
) -> Result<(Arc<PersistenceDataCache>, Block), String> {
    let cache = Arc::new(PersistenceDataCache::new(false));
    let genesis = create_genesis_block(settings);
    if activate_iara {
        let mut hf_key = Vec::with_capacity(1 + "Iara".len());
        hf_key.push(25);
        hf_key.extend_from_slice(b"Iara");
        cache.add(
            StorageKey::new(PolicyContract::new().id(), hf_key),
            StorageItem::from_bytes(0u32.to_le_bytes().to_vec()),
        );
    }
    run_system_hook(
        TriggerType::OnPersist,
        Arc::clone(&cache),
        &genesis,
        settings,
    )?;
    run_system_hook(
        TriggerType::PostPersist,
        Arc::clone(&cache),
        &genesis,
        settings,
    )?;
    Ok((cache, genesis))
}

fn run_system_hook(
    trigger: TriggerType,
    cache: Arc<PersistenceDataCache>,
    block: &Block,
    settings: &ProtocolSettings,
) -> Result<(), String> {
    let mut engine = ApplicationEngine::new(
        trigger,
        None,
        cache,
        Some(block.clone()),
        settings.clone(),
        0,
        None,
        standard_native_services(Arc::new(LedgerWitnessHashResolver)),
    )
    .map_err(|e| format!("{trigger:?} engine init: {e}"))?;
    match trigger {
        TriggerType::OnPersist => engine
            .native_on_persist()
            .map_err(|e| format!("OnPersist faulted: {e}"))?,
        TriggerType::PostPersist => engine
            .native_post_persist()
            .map_err(|e| format!("PostPersist faulted: {e}"))?,
        _ => unreachable!(),
    }
    Ok(())
}

fn build_persisting_block(
    settings: &ProtocolSettings,
    prev_hash: UInt256,
    index: u32,
    timestamp: u64,
) -> Block {
    let validators = settings.standby_validators();
    let mut header = Header::new();
    header.set_version(0);
    header.set_prev_hash(prev_hash);
    header.set_merkle_root(UInt256::zero());
    header.set_timestamp(timestamp);
    header.set_nonce(0);
    header.set_index(index);
    header.set_primary_index(0);
    header.set_next_consensus(NativeHelpers::get_bft_address(&validators));
    header.witness = Witness::new_with_scripts(Vec::new(), vec![OpCode::PUSH1.byte()]);
    Block {
        header,
        transactions: Vec::new(),
    }
}

fn handle_native_surface(req: &Value) -> Value {
    let hardfork = req
        .get("hardfork")
        .and_then(Value::as_str)
        .unwrap_or("huyao");
    let (settings, activate_iara) = match build_settings(hardfork) {
        Ok(v) => v,
        Err(e) => return json!({ "harness_error": e }),
    };
    let (cache, genesis) = match create_genesis_cache(&settings, activate_iara) {
        Ok(v) => v,
        Err(e) => return json!({ "harness_error": e }),
    };

    if activate_iara {
        let block1 = build_persisting_block(&settings, genesis.hash(), 1, DEFAULT_TIMESTAMP_MS);
        if let Err(e) = run_system_hook(
            TriggerType::OnPersist,
            Arc::clone(&cache),
            &block1,
            &settings,
        )
        .and_then(|()| {
            run_system_hook(
                TriggerType::PostPersist,
                Arc::clone(&cache),
                &block1,
                &settings,
            )
        }) {
            return json!({ "harness_error": e });
        }
    }

    let prefix = StorageKey::new(ContractManagement::ID, vec![8u8]);
    let mut contracts = Vec::new();
    for (_, item) in cache.find(Some(&prefix), SeekDirection::Forward) {
        let raw_bytes = item.value_bytes();
        let stack_item = match BinarySerializer::deserialize(
            &raw_bytes,
            &ExecutionEngineLimits::default(),
            None,
        ) {
            Ok(si) => si,
            Err(e) => return json!({ "harness_error": format!("deserialize contract item: {e}") }),
        };
        let mut contract = ContractState::default();
        if let Err(e) = contract.from_stack_item(stack_item) {
            return json!({ "harness_error": format!("ContractState::from_stack_item: {e}") });
        }
        let reserialized = match contract
            .to_stack_item()
            .map_err(|e| e.to_string())
            .and_then(|si| BinarySerializer::serialize(&si, &ExecutionEngineLimits::default()))
        {
            Ok(b) => b,
            Err(e) => return json!({ "harness_error": format!("serialize contract item: {e}") }),
        };
        contracts.push((
            contract.id,
            json!({
                "id": contract.id,
                "name": contract.manifest.name,
                "hash": contract.hash.to_string(),
                "update_counter": contract.update_counter,
                "nef_script_hex": hex::encode(&contract.nef.script),
                "nef_checksum": contract.nef.checksum,
                "stack_item_hex": hex::encode(reserialized),
            }),
        ));
    }
    contracts.sort_by_key(|(id, _)| *id);
    let contracts_json: Vec<Value> = contracts.into_iter().map(|(_, v)| v).collect();

    let mut storage_entries: Vec<(i32, String, String)> = cache
        .find(None, SeekDirection::Forward)
        .map(|(k, v)| (k.id, hex::encode(k.suffix()), hex::encode(v.value_bytes())))
        .collect();
    storage_entries.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let storage_json: Vec<Value> = storage_entries
        .into_iter()
        .map(|(id, key_hex, value_hex)| {
            json!({
                "id": id,
                "key_hex": key_hex,
                "value_hex": value_hex,
            })
        })
        .collect();

    json!({
        "contracts": contracts_json,
        "storage": storage_json,
    })
}

fn handle_exec_script(req: &Value) -> Value {
    handle_exec_script_inner(req, false)
}

fn handle_exec_trace(req: &Value) -> Value {
    handle_exec_script_inner(req, true)
}

fn handle_exec_script_inner(req: &Value, trace: bool) -> Value {
    let script_hex = req.get("script_hex").and_then(Value::as_str).unwrap_or("");
    let script_bytes = match hex::decode(script_hex) {
        Ok(b) => b,
        Err(e) => return json!({ "harness_error": format!("bad script_hex: {e}") }),
    };
    let gas_limit = req
        .get("gas_limit")
        .and_then(Value::as_i64)
        .unwrap_or(DEFAULT_GAS_LIMIT);
    let block_index = req
        .get("block_index")
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
        .unwrap_or(1);
    let timestamp = req
        .get("timestamp")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_TIMESTAMP_MS);
    let with_container = req
        .get("with_container")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let max_steps = req
        .get("max_steps")
        .and_then(Value::as_u64)
        .map_or(512usize, |v| (v as usize).clamp(1, 4096));

    let (settings, activate_iara) = match build_settings_from_req(req) {
        Ok(v) => v,
        Err(e) => return json!({ "harness_error": e }),
    };
    let (base_cache, genesis) = match create_genesis_cache(&settings, activate_iara) {
        Ok(v) => v,
        Err(e) => return json!({ "harness_error": e }),
    };

    if let Some(entries) = req.get("pre_storage").and_then(Value::as_array) {
        for entry in entries {
            let Some(id) = entry.get("id").and_then(Value::as_i64).map(|v| v as i32) else {
                return json!({ "harness_error": "pre_storage missing id" });
            };
            let key = match hex::decode(entry.get("key_hex").and_then(Value::as_str).unwrap_or(""))
            {
                Ok(b) => b,
                Err(e) => return json!({ "harness_error": format!("bad pre_storage key: {e}") }),
            };
            let val =
                match hex::decode(entry.get("value_hex").and_then(Value::as_str).unwrap_or("")) {
                    Ok(b) => b,
                    Err(e) => {
                        return json!({ "harness_error": format!("bad pre_storage val: {e}") });
                    }
                };
            let sk = StorageKey::new(id, key);
            if base_cache.contains(&sk) {
                base_cache.update(sk, StorageItem::from_bytes(val));
            } else {
                base_cache.add(sk, StorageItem::from_bytes(val));
            }
        }
    }

    let container: Option<Arc<dyn Verifiable>> = if with_container {
        let mut signers = Vec::new();
        if let Some(s_arr) = req.get("signers").and_then(Value::as_array) {
            for s in s_arr {
                let acct_hex = s.get("account").and_then(Value::as_str).unwrap_or("");
                let acct_bytes = match hex::decode(acct_hex) {
                    Ok(b) => b,
                    Err(e) => return json!({ "harness_error": format!("bad signer hex: {e}") }),
                };
                let acct = match UInt160::from_bytes(&acct_bytes) {
                    Ok(u) => u,
                    Err(e) => return json!({ "harness_error": format!("bad signer uint160: {e}") }),
                };
                let scopes_byte = s.get("scopes").and_then(Value::as_u64).unwrap_or(1) as u8;
                let scopes =
                    WitnessScope::from_byte(scopes_byte).unwrap_or(WitnessScope::CALLED_BY_ENTRY);
                let mut signer = Signer::new(acct, scopes);
                if let Some(ac) = s.get("allowed_contracts").and_then(Value::as_array) {
                    let mut contracts = Vec::with_capacity(ac.len());
                    for entry in ac {
                        let raw = match hex::decode(entry.as_str().unwrap_or("")) {
                            Ok(b) => b,
                            Err(e) => {
                                return json!({ "harness_error": format!("bad allowed_contract hex: {e}") });
                            }
                        };
                        let u = match UInt160::from_bytes(&raw) {
                            Ok(u) => u,
                            Err(e) => {
                                return json!({ "harness_error": format!("bad allowed_contract uint160: {e}") });
                            }
                        };
                        contracts.push(u);
                    }
                    signer.allowed_contracts = contracts;
                }
                if let Some(ag) = s.get("allowed_groups").and_then(Value::as_array) {
                    let mut groups = Vec::with_capacity(ag.len());
                    for entry in ag {
                        let raw = match hex::decode(entry.as_str().unwrap_or("")) {
                            Ok(b) => b,
                            Err(e) => {
                                return json!({ "harness_error": format!("bad allowed_group hex: {e}") });
                            }
                        };
                        let pt = match ECPoint::from_bytes_with_curve(ECCurve::secp256r1(), &raw) {
                            Ok(p) => p,
                            Err(e) => {
                                return json!({ "harness_error": format!("bad allowed_group pubkey: {e}") });
                            }
                        };
                        groups.push(pt);
                    }
                    signer.allowed_groups = groups;
                }
                if let Some(rules_arr) = s.get("rules_hex").and_then(Value::as_array) {
                    let mut rules = Vec::with_capacity(rules_arr.len());
                    for entry in rules_arr {
                        let raw = match hex::decode(entry.as_str().unwrap_or("")) {
                            Ok(b) => b,
                            Err(e) => {
                                return json!({ "harness_error": format!("bad rule hex: {e}") });
                            }
                        };
                        let mut reader = MemoryReader::new(&raw);
                        let rule = match <WitnessRule as Serializable>::deserialize(&mut reader) {
                            Ok(r) => r,
                            Err(e) => return json!({ "harness_error": format!("bad rule: {e}") }),
                        };
                        rules.push(rule);
                    }
                    signer.rules = rules;
                }
                signers.push(signer);
            }
        }
        let mut tx = Transaction::new();
        tx.set_version(0);
        tx.set_nonce(0);
        tx.set_system_fee(0);
        tx.set_network_fee(0);
        tx.set_valid_until_block(block_index + 100);
        let witnesses = vec![Witness::empty(); signers.len()];
        tx.set_signers(signers);
        tx.set_script(vec![OpCode::RET.byte()]);
        tx.set_witnesses(witnesses);
        Some(Arc::new(tx) as Arc<dyn Verifiable>)
    } else {
        None
    };

    let exec_mode = req
        .get("exec_mode")
        .and_then(Value::as_str)
        .unwrap_or("auto");
    let use_noop_diag = exec_mode == "interpreter";
    let diagnostic: Option<Box<dyn neo_execution::diagnostic::Diagnostic>> = if use_noop_diag {
        struct NoopDiagnostic;
        impl std::fmt::Debug for NoopDiagnostic {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("NoopDiagnostic")
            }
        }
        impl neo_execution::diagnostic::Diagnostic for NoopDiagnostic {
            fn initialized(&mut self, _engine: &mut ApplicationEngine) {}
            fn disposed(&mut self) {}
            fn context_loaded(&mut self, _context: &neo_vm::ExecutionContext) {}
            fn context_unloaded(&mut self, _context: &neo_vm::ExecutionContext) {}
            fn pre_execute_instruction(&mut self, _instruction: &neo_vm::Instruction) {}
            fn post_execute_instruction(&mut self, _instruction: &neo_vm::Instruction) {}
        }
        Some(Box::new(NoopDiagnostic))
    } else {
        None
    };

    let block = build_persisting_block(&settings, genesis.hash(), block_index, timestamp);
    let exec_cache = Arc::new(base_cache.clone_cache_from_arc());
    let mut engine = match ApplicationEngine::new(
        TriggerType::Application,
        container,
        Arc::clone(&exec_cache),
        Some(block),
        settings,
        gas_limit,
        diagnostic,
        standard_native_services(Arc::new(LedgerWitnessHashResolver)),
    ) {
        Ok(e) => e,
        Err(e) => return json!({ "harness_error": format!("ApplicationEngine::new: {e}") }),
    };

    let load_err = engine
        .load_script_with_state(script_bytes, -1, 0, |state| {
            state.call_flags = CallFlags::ALL;
        })
        .err();
    let mut trace_steps: Vec<Value> = Vec::new();
    let mut trace_truncated = false;
    let vm_state = if let Some(err) = load_err {
        engine.set_fault_exception(err.to_string());
        VmState::FAULT
    } else if trace {
        let mut step_idx = 0usize;
        let mut st = engine.state();
        while st != VmState::HALT && st != VmState::FAULT {
            if step_idx >= max_steps {
                trace_truncated = true;
                st = engine.execute_allow_fault();
                break;
            }
            let call_depth = engine.invocation_stack().len();
            if call_depth == 0 {
                st = engine.step_one_instruction();
                break;
            }
            let (ip, opcode_byte) =
                engine
                    .current_context()
                    .map_or((0usize, OpCode::RET.byte()), |ctx| {
                        let cur_ip = ctx.instruction_pointer();
                        let op_b = ctx.current_instruction().map_or_else(
                            |_| ctx.script().get_byte(cur_ip).unwrap_or(OpCode::RET.byte()),
                            |ins| ins.opcode().byte(),
                        );
                        (cur_ip, op_b)
                    });
            let gas_before = engine.fee_consumed();
            st = engine.step_one_instruction();
            let gas_after = engine.fee_consumed();
            let (estack_depth, top_item) = if st == VmState::FAULT {
                (0usize, Value::Null)
            } else if let Some(ctx) = engine.current_context() {
                let estack = ctx.evaluation_stack();
                let depth = estack.len();
                let top = estack
                    .peek(0)
                    .ok()
                    .map_or(Value::Null, |item| encode_trace_item(item, 2));
                (depth, top)
            } else {
                let rstack = engine.result_stack();
                let depth = rstack.len();
                let top = rstack
                    .peek(0)
                    .ok()
                    .map_or(Value::Null, |item| encode_trace_item(item, 2));
                (depth, top)
            };
            let st_after_str = match st {
                VmState::HALT => "HALT",
                VmState::FAULT => "FAULT",
                VmState::BREAK | VmState::NONE => "NONE",
            };
            trace_steps.push(json!({
                "step": step_idx,
                "ip": ip,
                "opcode": opcode_byte,
                "call_depth": call_depth,
                "gas_before": gas_before,
                "gas_after": gas_after,
                "estack_depth": estack_depth,
                "top_item": top_item,
                "state_after": st_after_str,
            }));
            step_idx += 1;
        }
        st
    } else {
        engine.execute_allow_fault()
    };

    let state_str = match vm_state {
        VmState::HALT => "HALT",
        VmState::FAULT => "FAULT",
        VmState::BREAK => "BREAK",
        VmState::NONE => "NONE",
    };

    let mut stack_json = Vec::new();
    if vm_state == VmState::HALT {
        for item in engine.result_stack() {
            stack_json.push(encode_stack_item(item));
        }
    }

    let mut notif_json = Vec::new();
    if vm_state == VmState::HALT {
        for n in engine.notifications() {
            let state_arr: Vec<Value> = n.state.iter().map(encode_stack_item).collect();
            notif_json.push(json!({
                "hash": n.script_hash.to_string(),
                "event_name": n.event_name,
                "state": state_arr,
            }));
        }
    }

    let mut diff_entries = Vec::new();
    if vm_state == VmState::HALT {
        exec_cache.for_each_tracked_change(|key, item, state| {
            let state_label = match state {
                TrackState::Added => "Added",
                TrackState::Changed => "Changed",
                TrackState::Deleted => "Deleted",
                TrackState::None | TrackState::NotFound => return,
            };
            let val_hex = if state == TrackState::Deleted {
                String::new()
            } else {
                hex::encode(item.value_bytes())
            };
            diff_entries.push((key.id, hex::encode(key.suffix()), state_label, val_hex));
        });
        diff_entries.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    }
    let diff_json: Vec<Value> = diff_entries
        .into_iter()
        .map(|(id, key_hex, state, value_hex)| {
            json!({
                "id": id,
                "key_hex": key_hex,
                "state": state,
                "value_hex": value_hex,
            })
        })
        .collect();

    let mut out = json!({
        "vm_state": state_str,
        "fee_consumed": engine.fee_consumed(),
        "gas_left": engine.gas_left(),
        "fault": if vm_state == VmState::FAULT {
            engine.fault_exception().map(str::to_string)
        } else {
            None
        },
        "result_stack": stack_json,
        "notifications": notif_json,
        "storage_diff": diff_json,
    });
    if trace {
        out["truncated"] = json!(trace_truncated);
        out["steps"] = Value::Array(trace_steps);
    }
    out
}

fn handle_parse_manifest(req: &Value) -> Value {
    let bytes = match hex::decode(
        req.get("manifest_hex")
            .and_then(Value::as_str)
            .unwrap_or(""),
    ) {
        Ok(b) => b,
        Err(e) => return json!({ "ok": false, "error": format!("hex: {e}") }),
    };

    match ContractManifest::parse_bytes(&bytes)
        .map_err(|e| e.to_string())
        .and_then(|m| {
            let item = m.to_stack_item().map_err(|e| e.to_string())?;
            BinarySerializer::serialize(&item, &ExecutionEngineLimits::default())
        }) {
        Ok(serialized) => json!({
            "ok": true,
            "stack_item_hex": hex::encode(serialized),
        }),
        Err(e) => json!({
            "ok": false,
            "error": e,
        }),
    }
}

fn handle_verify_signer(req: &Value) -> Value {
    let bytes = match hex::decode(req.get("signer_hex").and_then(Value::as_str).unwrap_or("")) {
        Ok(b) => b,
        Err(e) => return json!({ "ok": false, "error": format!("hex: {e}") }),
    };

    let mut reader = MemoryReader::new(&bytes);
    match <Signer as Serializable>::deserialize(&mut reader)
        .and_then(|s| s.to_array())
        .map_err(|e| e.to_string())
    {
        Ok(roundtrip) => json!({
            "ok": true,
            "roundtrip_hex": hex::encode(roundtrip),
        }),
        Err(e) => json!({
            "ok": false,
            "error": e,
        }),
    }
}

fn handle_verify_tx(req: &Value) -> Value {
    let hardfork = req
        .get("hardfork")
        .and_then(Value::as_str)
        .unwrap_or("huyao");
    let tx_bytes = match hex::decode(req.get("tx_hex").and_then(Value::as_str).unwrap_or("")) {
        Ok(b) => b,
        Err(e) => return json!({ "deserialize_ok": false, "error": format!("hex: {e}") }),
    };
    let (settings, activate_iara) = match build_settings(hardfork) {
        Ok(v) => v,
        Err(e) => return json!({ "harness_error": e }),
    };

    let mut reader = MemoryReader::new(&tx_bytes);
    let tx = match <Transaction as Serializable>::deserialize(&mut reader) {
        Ok(tx) => tx,
        Err(e) => {
            return json!({
                "deserialize_ok": false,
                "error": e.to_string(),
            });
        }
    };

    let (cache, genesis) = match create_genesis_cache(&settings, activate_iara) {
        Ok(v) => v,
        Err(e) => return json!({ "harness_error": e }),
    };

    if let Some(block_idx) = req.get("block_index").and_then(Value::as_u64)
        && block_idx > 0
    {
        let current_block_key = StorageKey::new(-4, vec![12u8]);
        let state = StackItem::from_struct(vec![
            StackItem::from_byte_string(genesis.hash().as_bytes().to_vec()),
            StackItem::from_int(block_idx),
        ]);
        let encoded = match BinarySerializer::serialize(&state, &ExecutionEngineLimits::default()) {
            Ok(b) => b,
            Err(e) => return json!({ "harness_error": format!("encode HashIndexState: {e}") }),
        };
        cache.update(current_block_key, StorageItem::from_bytes(encoded));
    }

    if let Some(balances) = req.get("gas_balances").and_then(Value::as_array) {
        for entry in balances {
            let acct_hex = entry.get("account").and_then(Value::as_str).unwrap_or("");
            let amt_str = entry.get("amount").and_then(Value::as_str).unwrap_or("0");
            let acct = match hex::decode(acct_hex) {
                Ok(b) => b,
                Err(e) => return json!({ "harness_error": format!("bad account hex: {e}") }),
            };
            let amount: BigInt = match amt_str.parse() {
                Ok(v) => v,
                Err(e) => return json!({ "harness_error": format!("bad amount: {e}") }),
            };
            let mut key_bytes = Vec::with_capacity(1 + acct.len());
            key_bytes.push(20);
            key_bytes.extend_from_slice(&acct);
            let sk = StorageKey::new(GasToken::new().id(), key_bytes);
            let acct_struct = StackItem::from_struct(vec![StackItem::from_int(amount)]);
            let val = match BinarySerializer::serialize(
                &acct_struct,
                &ExecutionEngineLimits::default(),
            ) {
                Ok(b) => b,
                Err(e) => return json!({ "harness_error": format!("encode AccountState: {e}") }),
            };
            if cache.contains(&sk) {
                cache.update(sk, StorageItem::from_bytes(val));
            } else {
                cache.add(sk, StorageItem::from_bytes(val));
            }
        }
    }

    if let Some(blocked) = req.get("blocked_accounts").and_then(Value::as_array) {
        for entry in blocked {
            let acct = match hex::decode(entry.as_str().unwrap_or("")) {
                Ok(b) => b,
                Err(e) => return json!({ "harness_error": format!("bad blocked acct: {e}") }),
            };
            let mut key_bytes = Vec::with_capacity(1 + acct.len());
            key_bytes.push(15);
            key_bytes.extend_from_slice(&acct);
            let sk = StorageKey::new(PolicyContract::new().id(), key_bytes);
            if !cache.contains(&sk) {
                cache.add(sk, StorageItem::from_bytes(vec![0u8; 8]));
            }
        }
    }

    if let Some(entries) = req.get("pre_storage").and_then(Value::as_array) {
        for entry in entries {
            let Some(id) = entry.get("id").and_then(Value::as_i64).map(|v| v as i32) else {
                return json!({ "harness_error": "pre_storage missing id" });
            };
            let key = match hex::decode(entry.get("key_hex").and_then(Value::as_str).unwrap_or(""))
            {
                Ok(b) => b,
                Err(e) => return json!({ "harness_error": format!("bad pre_storage key: {e}") }),
            };
            let val =
                match hex::decode(entry.get("value_hex").and_then(Value::as_str).unwrap_or("")) {
                    Ok(b) => b,
                    Err(e) => {
                        return json!({ "harness_error": format!("bad pre_storage val: {e}") });
                    }
                };
            let sk = StorageKey::new(id, key);
            if cache.contains(&sk) {
                cache.update(sk, StorageItem::from_bytes(val));
            } else {
                cache.add(sk, StorageItem::from_bytes(val));
            }
        }
    }

    let independent = verify_transaction_state_independent(&tx, &settings);
    let ctx = TransactionVerificationContext::new();
    let dependent = if independent == VerifyResult::Succeed {
        verify_transaction_state_dependent(&tx, &settings, &cache, Some(&ctx), &[])
    } else {
        independent
    };

    let network_fee = match neo_rpc_server::tx_builder::calculate_network_fee(
        &tx,
        &cache,
        &settings,
        None,
        20_00000000,
    ) {
        Ok(fee) => json!(fee),
        Err(_) => json!("error"),
    };

    json!({
        "deserialize_ok": true,
        "hash": tx.hash().to_string(),
        "state_independent": format!("{independent:?}"),
        "state_dependent": format!("{dependent:?}"),
        "network_fee": network_fee,
    })
}

fn encode_bigint_storage(val: &BigInt) -> Vec<u8> {
    if val == &BigInt::from(0) {
        Vec::new()
    } else {
        val.to_signed_bytes_le()
    }
}

fn decode_bigint_storage(bytes: &[u8]) -> BigInt {
    if bytes.is_empty() {
        BigInt::from(0)
    } else {
        BigInt::from_signed_bytes_le(bytes)
    }
}

fn adjust_total_supply(
    cache: &PersistenceDataCache,
    contract_id: i32,
    delta: &BigInt,
) -> Result<(), String> {
    if delta == &BigInt::from(0) {
        return Ok(());
    }
    let total_key = StorageKey::new(contract_id, vec![11u8]);
    let cur = cache.try_get(&total_key).map_or_else(
        || BigInt::from(0),
        |item| decode_bigint_storage(&item.value_bytes()),
    );
    let next = cur + delta;
    let encoded = encode_bigint_storage(&next);
    if cache.contains(&total_key) {
        cache.update(total_key, StorageItem::from_bytes(encoded));
    } else {
        cache.add(total_key, StorageItem::from_bytes(encoded));
    }
    Ok(())
}

fn apply_mpt_changes(
    mpt_store: &Arc<MemorySnapshot>,
    root_hash: Option<UInt256>,
    cache: &PersistenceDataCache,
) -> Result<Option<UInt256>, String> {
    let mut changes: Vec<(Vec<u8>, Option<Vec<u8>>)> = Vec::new();
    cache.for_each_tracked_change(|key, item, state| {
        if key.id == LedgerContract::ID {
            return;
        }
        match state {
            TrackState::Added | TrackState::Changed => {
                changes.push((key.to_array(), Some(item.value_bytes().into_owned())));
            }
            TrackState::Deleted => {
                changes.push((key.to_array(), None));
            }
            TrackState::None | TrackState::NotFound => {}
        }
    });
    if changes.is_empty() {
        return Ok(root_hash);
    }
    changes.sort_by(|a, b| a.0.cmp(&b.0));

    let mut trie = Trie::new(Arc::clone(mpt_store), root_hash, true);
    for (k, v_opt) in changes {
        match v_opt {
            Some(v) => trie.put(&k, &v).map_err(|e| format!("trie.put: {e}"))?,
            None => {
                let _ = trie.delete(&k).map_err(|e| format!("trie.delete: {e}"))?;
            }
        }
    }
    trie.commit().map_err(|e| format!("trie.commit: {e}"))?;
    Ok(trie.root_hash())
}

fn decode_balance_from_account_item(raw: &[u8]) -> BigInt {
    BinarySerializer::deserialize(raw, &ExecutionEngineLimits::default(), None)
        .ok()
        .and_then(|si| match si {
            StackItem::Struct(s) => s.items().first().and_then(|item| item.as_int().ok()),
            StackItem::Array(a) => a.items().first().and_then(|item| item.as_int().ok()),
            _ => None,
        })
        .unwrap_or_else(|| BigInt::from(0))
}

fn handle_exec_block(req: &Value) -> Value {
    let block_index = req
        .get("block_index")
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
        .unwrap_or(1);
    let timestamp = req
        .get("timestamp")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_TIMESTAMP_MS);
    let primary_index = req
        .get("primary_index")
        .and_then(Value::as_u64)
        .and_then(|v| u8::try_from(v).ok())
        .unwrap_or(0);

    let (settings, activate_iara) = match build_settings_from_req(req) {
        Ok(v) => v,
        Err(e) => return json!({ "harness_error": e }),
    };

    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let mpt_store = Arc::new(MemorySnapshot::new());
    let mut mpt_root: Option<UInt256> = None;

    let genesis = create_genesis_block(&settings);
    {
        let mut gen_store = StoreCache::new_from_store(Arc::clone(&store), false);
        let gen_cache = gen_store.data_cache_arc();
        if let Err(e) = run_system_hook(
            TriggerType::OnPersist,
            Arc::clone(&gen_cache),
            &genesis,
            &settings,
        )
        .and_then(|()| {
            run_system_hook(
                TriggerType::PostPersist,
                Arc::clone(&gen_cache),
                &genesis,
                &settings,
            )
        }) {
            return json!({ "harness_error": e });
        }
        mpt_root = match apply_mpt_changes(&mpt_store, mpt_root, &gen_cache) {
            Ok(r) => r,
            Err(e) => return json!({ "harness_error": e }),
        };
        gen_store.commit();
    }

    {
        let mut seed_store = StoreCache::new_from_store(Arc::clone(&store), false);
        let seed_cache = seed_store.data_cache_arc();
        if activate_iara {
            let mut hf_key = Vec::with_capacity(1 + 4);
            hf_key.push(25);
            hf_key.extend_from_slice(b"Iara");
            seed_cache.add(
                StorageKey::new(PolicyContract::new().id(), hf_key),
                StorageItem::from_bytes(1u32.to_le_bytes().to_vec()),
            );
        }
        if let Some(balances) = req.get("gas_balances").and_then(Value::as_array) {
            for entry in balances {
                let acct =
                    match hex::decode(entry.get("account").and_then(Value::as_str).unwrap_or("")) {
                        Ok(b) => b,
                        Err(e) => {
                            return json!({ "harness_error": format!("bad gas acct hex: {e}") });
                        }
                    };
                let amount: BigInt = match entry
                    .get("amount")
                    .and_then(Value::as_str)
                    .unwrap_or("0")
                    .parse()
                {
                    Ok(v) => v,
                    Err(e) => return json!({ "harness_error": format!("bad gas amount: {e}") }),
                };
                let mut key_bytes = Vec::with_capacity(1 + acct.len());
                key_bytes.push(20);
                key_bytes.extend_from_slice(&acct);
                let sk = StorageKey::new(GasToken::new().id(), key_bytes);
                let old_amt = seed_cache.try_get(&sk).map_or_else(
                    || BigInt::from(0),
                    |prev| decode_balance_from_account_item(&prev.value_bytes()),
                );
                let val = match BinarySerializer::serialize(
                    &StackItem::from_struct(vec![StackItem::from_int(amount.clone())]),
                    &ExecutionEngineLimits::default(),
                ) {
                    Ok(b) => b,
                    Err(e) => {
                        return json!({ "harness_error": format!("encode gas AccountState: {e}") });
                    }
                };
                if seed_cache.contains(&sk) {
                    seed_cache.update(sk, StorageItem::from_bytes(val));
                } else {
                    seed_cache.add(sk, StorageItem::from_bytes(val));
                }
                if let Err(e) =
                    adjust_total_supply(&seed_cache, GasToken::new().id(), &(amount - old_amt))
                {
                    return json!({ "harness_error": e });
                }
            }
        }
        if let Some(balances) = req.get("neo_balances").and_then(Value::as_array) {
            for entry in balances {
                let acct =
                    match hex::decode(entry.get("account").and_then(Value::as_str).unwrap_or("")) {
                        Ok(b) => b,
                        Err(e) => {
                            return json!({ "harness_error": format!("bad neo acct hex: {e}") });
                        }
                    };
                let amount: BigInt = match entry
                    .get("amount")
                    .and_then(Value::as_str)
                    .unwrap_or("0")
                    .parse()
                {
                    Ok(v) => v,
                    Err(e) => return json!({ "harness_error": format!("bad neo amount: {e}") }),
                };
                let mut key_bytes = Vec::with_capacity(1 + acct.len());
                key_bytes.push(20);
                key_bytes.extend_from_slice(&acct);
                let sk = StorageKey::new(NeoToken::ID, key_bytes);
                let old_amt = seed_cache.try_get(&sk).map_or_else(
                    || BigInt::from(0),
                    |prev| decode_balance_from_account_item(&prev.value_bytes()),
                );
                let state_struct = StackItem::from_struct(vec![
                    StackItem::from_int(amount.clone()),
                    StackItem::from_int(0),
                    StackItem::null(),
                    StackItem::from_int(0),
                ]);
                let val = match BinarySerializer::serialize(
                    &state_struct,
                    &ExecutionEngineLimits::default(),
                ) {
                    Ok(b) => b,
                    Err(e) => {
                        return json!({ "harness_error": format!("encode NeoAccountState: {e}") });
                    }
                };
                if seed_cache.contains(&sk) {
                    seed_cache.update(sk, StorageItem::from_bytes(val));
                } else {
                    seed_cache.add(sk, StorageItem::from_bytes(val));
                }
                if let Err(e) = adjust_total_supply(&seed_cache, NeoToken::ID, &(amount - old_amt))
                {
                    return json!({ "harness_error": e });
                }
            }
        }
        if let Some(blocked) = req.get("blocked_accounts").and_then(Value::as_array) {
            for entry in blocked {
                let acct = match hex::decode(entry.as_str().unwrap_or("")) {
                    Ok(b) => b,
                    Err(e) => return json!({ "harness_error": format!("bad blocked acct: {e}") }),
                };
                let mut key_bytes = Vec::with_capacity(1 + acct.len());
                key_bytes.push(15);
                key_bytes.extend_from_slice(&acct);
                let sk = StorageKey::new(PolicyContract::new().id(), key_bytes);
                if !seed_cache.contains(&sk) {
                    seed_cache.add(sk, StorageItem::from_bytes(vec![0u8; 8]));
                }
            }
        }
        mpt_root = match apply_mpt_changes(&mpt_store, mpt_root, &seed_cache) {
            Ok(r) => r,
            Err(e) => return json!({ "harness_error": e }),
        };
        seed_store.commit();
    }

    let mut txs = Vec::new();
    let mut tx_hashes = Vec::new();
    if let Some(tx_arr) = req.get("txs").and_then(Value::as_array) {
        for t in tx_arr {
            let tx_bytes = match hex::decode(t.as_str().unwrap_or("")) {
                Ok(b) => b,
                Err(e) => return json!({ "harness_error": format!("bad tx hex: {e}") }),
            };
            let mut reader = MemoryReader::new(&tx_bytes);
            let tx = match <Transaction as Serializable>::deserialize(&mut reader) {
                Ok(tx) => tx,
                Err(e) => return json!({ "harness_error": format!("tx deserialize: {e}") }),
            };
            let h = tx.hash();
            tx_hashes.push(h);
            txs.push(tx);
        }
    }

    let merkle = MerkleTree::compute_root(&tx_hashes).unwrap_or_else(UInt256::zero);
    let mut header = Header::new();
    header.set_version(0);
    header.set_prev_hash(genesis.hash());
    header.set_merkle_root(merkle);
    header.set_timestamp(timestamp);
    header.set_nonce(0);
    header.set_index(block_index);
    header.set_primary_index(primary_index);
    header.set_next_consensus(NativeHelpers::get_bft_address(
        &settings.standby_validators(),
    ));
    header.witness = Witness::new_with_scripts(Vec::new(), vec![OpCode::PUSH1.byte()]);
    let block = Block {
        header,
        transactions: txs.clone(),
    };

    let mut tx_results_json = Vec::with_capacity(txs.len());
    {
        let mut block_store = StoreCache::new_from_store(Arc::clone(&store), false);
        let block_cache = block_store.data_cache_arc();

        if let Err(e) = run_system_hook(
            TriggerType::OnPersist,
            Arc::clone(&block_cache),
            &block,
            &settings,
        ) {
            return json!({ "harness_error": e });
        }

        let persist_tx_vm_state = settings.is_hardfork_enabled(Hardfork::HfHuyao, block.index());
        for tx in txs {
            let tx_hash = tx.hash();
            let tx_overlay = Arc::new(block_cache.clone_cache_from_arc());
            let mut engine = match ApplicationEngine::new(
                TriggerType::Application,
                Some(Arc::new(tx.clone()) as Arc<dyn Verifiable>),
                Arc::clone(&tx_overlay),
                Some(block.clone()),
                settings.clone(),
                tx.system_fee(),
                None,
                standard_native_services(Arc::new(LedgerWitnessHashResolver)),
            ) {
                Ok(e) => e,
                Err(e) => return json!({ "harness_error": format!("tx engine init: {e}") }),
            };
            let load_err = engine
                .load_script(tx.script().to_vec(), CallFlags::ALL, None)
                .err();
            let vm_state = if let Some(err) = load_err {
                engine.set_fault_exception(err.to_string());
                VmState::FAULT
            } else {
                engine.execute_allow_fault()
            };

            if persist_tx_vm_state
                && let Err(e) = LedgerContract::update_transaction_vm_state_static(
                    &block_cache,
                    &tx_hash,
                    vm_state,
                )
            {
                return json!({ "harness_error": format!("update tx vm_state: {e}") });
            }

            let state_str = match vm_state {
                VmState::HALT => "HALT",
                VmState::FAULT => "FAULT",
                VmState::BREAK => "BREAK",
                VmState::NONE => "NONE",
            };
            let mut stack_json = Vec::new();
            if vm_state == VmState::HALT {
                for item in engine.result_stack() {
                    stack_json.push(encode_stack_item(item));
                }
            }
            let mut notif_json = Vec::new();
            if vm_state == VmState::HALT {
                for n in engine.notifications() {
                    let state_arr: Vec<Value> = n.state.iter().map(encode_stack_item).collect();
                    notif_json.push(json!({
                        "hash": n.script_hash.to_string(),
                        "event_name": n.event_name,
                        "state": state_arr,
                    }));
                }
            }
            tx_results_json.push(json!({
                "vm_state": state_str,
                "fee_consumed": engine.fee_consumed(),
                "fault": if vm_state == VmState::FAULT {
                    engine.fault_exception().map(str::to_string)
                } else {
                    None
                },
                "result_stack": stack_json,
                "notifications": notif_json,
            }));

            if vm_state == VmState::HALT {
                block_cache.merge_from_child(&tx_overlay);
            }
        }

        if let Err(e) = run_system_hook(
            TriggerType::PostPersist,
            Arc::clone(&block_cache),
            &block,
            &settings,
        ) {
            return json!({ "harness_error": e });
        }

        mpt_root = match apply_mpt_changes(&mpt_store, mpt_root, &block_cache) {
            Ok(r) => r,
            Err(e) => return json!({ "harness_error": e }),
        };
        block_store.commit();
    }

    let read_store = StoreCache::new_from_store(Arc::clone(&store), true);
    let mut storage_entries: Vec<(i32, String, String)> = read_store
        .data_cache()
        .find(None, SeekDirection::Forward)
        .map(|(k, v)| (k.id, hex::encode(k.suffix()), hex::encode(v.value_bytes())))
        .collect();
    storage_entries.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let storage_json: Vec<Value> = storage_entries
        .into_iter()
        .map(|(id, key_hex, value_hex)| {
            json!({
                "id": id,
                "key_hex": key_hex,
                "value_hex": value_hex,
            })
        })
        .collect();

    json!({
        "tx_results": tx_results_json,
        "state_root": hex::encode(mpt_root.unwrap_or_else(UInt256::zero).as_bytes()),
        "storage": storage_json,
    })
}

fn handle_verify_header(req: &Value) -> Value {
    let hardfork = req
        .get("hardfork")
        .and_then(Value::as_str)
        .unwrap_or("huyao");
    let header_bytes =
        match hex::decode(req.get("header_hex").and_then(Value::as_str).unwrap_or("")) {
            Ok(b) => b,
            Err(e) => return json!({ "deserialize_ok": false, "error": format!("hex: {e}") }),
        };
    let (settings, activate_iara) = match build_settings(hardfork) {
        Ok(v) => v,
        Err(e) => return json!({ "harness_error": e }),
    };

    let mut reader = MemoryReader::new(&header_bytes);
    let header = match <Header as Serializable>::deserialize(&mut reader) {
        Ok(h) => h,
        Err(e) => {
            return json!({
                "deserialize_ok": false,
                "error": e.to_string(),
            });
        }
    };

    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let genesis = create_genesis_block(&settings);
    {
        let mut gen_store = StoreCache::new_from_store(Arc::clone(&store), false);
        let gen_cache = gen_store.data_cache_arc();
        if activate_iara {
            let mut hf_key = Vec::with_capacity(1 + 4);
            hf_key.push(25);
            hf_key.extend_from_slice(b"Iara");
            gen_cache.add(
                StorageKey::new(PolicyContract::new().id(), hf_key),
                StorageItem::from_bytes(0u32.to_le_bytes().to_vec()),
            );
        }
        if let Err(e) = run_system_hook(
            TriggerType::OnPersist,
            Arc::clone(&gen_cache),
            &genesis,
            &settings,
        )
        .and_then(|()| {
            run_system_hook(
                TriggerType::PostPersist,
                Arc::clone(&gen_cache),
                &genesis,
                &settings,
            )
        }) {
            return json!({ "harness_error": e });
        }
        gen_store.commit();
    }

    if let Some(prev_hex) = req.get("prev_header_hex").and_then(Value::as_str) {
        let prev_bytes = match hex::decode(prev_hex) {
            Ok(b) => b,
            Err(e) => return json!({ "harness_error": format!("bad prev_header_hex: {e}") }),
        };
        let mut p_reader = MemoryReader::new(&prev_bytes);
        let prev_header = match <Header as Serializable>::deserialize(&mut p_reader) {
            Ok(h) => h,
            Err(e) => return json!({ "harness_error": format!("prev_header deserialize: {e}") }),
        };
        let prev_block = Block {
            header: prev_header,
            transactions: Vec::new(),
        };
        let prev_exec = prev_block.clone();
        let prev_hash = prev_exec.hash();
        let prev_index = prev_exec.index();
        let mut prev_store = StoreCache::new_from_store(Arc::clone(&store), false);
        let prev_cache = prev_store.data_cache_arc();
        let ledger = LedgerContract::new();
        if let Err(e) = ledger.store_block_state(&prev_cache, &prev_exec, &[]) {
            return json!({ "harness_error": format!("store_block_state: {e}") });
        }
        if let Err(e) = ledger.set_current_block_state(&prev_cache, &prev_hash, prev_index) {
            return json!({ "harness_error": format!("set_current_block_state: {e}") });
        }
        prev_store.commit();
    }

    let read_store = StoreCache::new_from_store(Arc::clone(&store), true);
    let ok = verify_header(&header, &settings, &read_store);
    json!({
        "deserialize_ok": true,
        "hash": header.hash().to_string(),
        "verify_ok": ok,
    })
}

pub(crate) fn open_oracle_system(
    req: &Value,
    settings: ProtocolSettings,
    state_settings: Option<StateServiceSettings>,
) -> Result<(Arc<NeoSystem>, Option<tempfile::TempDir>), String> {
    let backend = req
        .get("storage_backend")
        .and_then(Value::as_str)
        .unwrap_or("memory");
    let (system, tempdir) = match backend {
        "memory" => (
            NeoSystem::new_with_state_service(settings, None, None, state_settings)
                .map_err(|e| format!("NeoSystem::new: {e}"))?,
            None,
        ),
        "mdbx" => {
            let dir = tempfile::tempdir().map_err(|e| format!("mdbx tempdir: {e}"))?;
            let db_path = dir.path().join("chain");
            let db_path_str = db_path.to_string_lossy().into_owned();
            // Low thresholds force both inline MDBX entries and cold StaticFileStore segments.
            let cfg = MdbxConfig::from_storage_config(StorageConfig {
                path: db_path,
                ..StorageConfig::default()
            })
            .with_tiering(TieringPolicy::HybridDefault {
                inline_threshold_bytes: 32,
                cold_ledger_min_bytes: 32,
            });
            let provider: Arc<dyn StoreProvider> = Arc::new(MdbxStoreProvider::new(cfg));
            let system = NeoSystem::new_with_state_service(
                settings,
                Some(provider),
                Some(db_path_str),
                state_settings,
            )
            .map_err(|e| format!("NeoSystem::new (mdbx): {e}"))?;
            (system, Some(dir))
        }
        other => return Err(format!("unknown storage_backend: {other}")),
    };
    if req
        .get("block_stm")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        system.set_block_stm_execution(true);
    }
    Ok((system, tempdir))
}

fn handle_exec_blocks(req: &Value, rt: &Runtime) -> Value {
    let mode = req.get("mode").and_then(Value::as_str).unwrap_or("single");
    let (settings, _) = match build_settings_from_req(req) {
        Ok(v) => v,
        Err(e) => return json!({ "harness_error": e }),
    };

    let _guard = rt.enter();
    let state_settings = StateServiceSettings {
        full_state: false,
        path: String::new(),
        network: settings.network,
        auto_verify: false,
        max_find_result_items: 100,
        exception_policy: UnhandledExceptionPolicy::StopPlugin,
    };
    let (system, _tempdir) = match open_oracle_system(req, settings.clone(), Some(state_settings)) {
        Ok(s) => s,
        Err(e) => return json!({ "harness_error": e }),
    };

    let Some(handlers) = system.state_commit_handlers() else {
        return json!({ "harness_error": "missing StateServiceCommitHandlers" });
    };
    let genesis_hash = system.genesis_block().hash();
    let genesis_root = match handlers.get_state_root(0) {
        Some(r) => hex::encode(r.root_hash.as_bytes()),
        None => return json!({ "harness_error": "missing genesis state root" }),
    };

    let mut per_block_json = vec![json!({
        "index": 0,
        "hash": genesis_hash.to_string(),
        "state_root": genesis_root,
    })];

    let mut built_blocks = match build_blocks_from_req(req, genesis_hash, &settings) {
        Ok(b) => b,
        Err(e) => {
            let _ = rt.block_on(system.shutdown());
            return json!({ "harness_error": e });
        }
    };

    if mode == "batch" {
        system.set_execution_mode(ExecutionMode::Auto);
        let execs: Vec<ExecutionBlock> = built_blocks.iter().map(|(_, eb)| eb.clone()).collect();
        if let Err(e) = system.persist_block_batch(execs) {
            let _ = rt.block_on(system.shutdown());
            return json!({ "harness_error": format!("persist_block_batch: {e}") });
        }
        for (pb, _) in &mut built_blocks {
            let h = pb.index();
            let b_hash = pb.hash().to_string();
            let root_hex = match handlers.get_state_root(h) {
                Some(r) => hex::encode(r.root_hash.as_bytes()),
                None => {
                    let _ = rt.block_on(system.shutdown());
                    return json!({ "harness_error": format!("missing state root {h}") });
                }
            };
            per_block_json.push(json!({
                "index": h,
                "hash": b_hash,
                "state_root": root_hex,
            }));
        }
    } else if matches!(mode, "noreceipt" | "verify" | "canonical") {
        // Production sync path without receipts. `noreceipt` uses Auto (direct
        // NEP-17 and unobserved-notification fast paths eligible), `verify`
        // dual-executes every fast-path candidate against the canonical VM and
        // fails closed on divergence, `canonical` disables all fast paths.
        let exec_mode = match mode {
            "verify" => ExecutionMode::Verify,
            "canonical" => ExecutionMode::Canonical,
            _ => ExecutionMode::Auto,
        };
        for (pb, eb) in built_blocks {
            let h = pb.index();
            let b_hash = pb.hash().to_string();
            if let Err(e) = system.persist_block_with_execution_mode(eb, exec_mode) {
                let _ = rt.block_on(system.shutdown());
                return json!({ "harness_error": format!("persist_block {h}: {e}") });
            }
            let root_hex = match handlers.get_state_root(h) {
                Some(r) => hex::encode(r.root_hash.as_bytes()),
                None => {
                    let _ = rt.block_on(system.shutdown());
                    return json!({ "harness_error": format!("missing state root {h}") });
                }
            };
            per_block_json.push(json!({
                "index": h,
                "hash": b_hash,
                "state_root": root_hex,
            }));
        }
    } else {
        for (pb, eb) in built_blocks {
            let h = pb.index();
            let b_hash = pb.hash().to_string();
            let receipts = match system
                .persist_block_with_receipts_and_execution_mode(eb, ExecutionMode::Auto)
            {
                Ok(r) => r,
                Err(e) => {
                    let _ = rt.block_on(system.shutdown());
                    return json!({ "harness_error": format!("persist_block {h}: {e}") });
                }
            };
            let mut tx_results_json = Vec::new();
            for rec in receipts {
                if rec.trigger != TriggerType::Application {
                    continue;
                }
                let state_str = match rec.vm_state {
                    VmState::HALT => "HALT",
                    VmState::FAULT => "FAULT",
                    VmState::BREAK => "BREAK",
                    VmState::NONE => "NONE",
                };
                let mut stack_json = Vec::new();
                if rec.vm_state == VmState::HALT {
                    for item in &rec.stack {
                        stack_json.push(encode_stack_item(item));
                    }
                }
                let mut notif_json = Vec::new();
                if rec.vm_state == VmState::HALT {
                    for n in &rec.notifications {
                        let state_arr: Vec<Value> = n.state.iter().map(encode_stack_item).collect();
                        notif_json.push(json!({
                            "hash": n.script_hash.to_string(),
                            "event_name": n.event_name,
                            "state": state_arr,
                        }));
                    }
                }
                tx_results_json.push(json!({
                    "vm_state": state_str,
                    "fee_consumed": rec.gas_consumed,
                    "fault": if rec.vm_state == VmState::FAULT {
                        rec.exception
                    } else {
                        None
                    },
                    "result_stack": stack_json,
                    "notifications": notif_json,
                }));
            }
            let root_hex = match handlers.get_state_root(h) {
                Some(r) => hex::encode(r.root_hash.as_bytes()),
                None => {
                    let _ = rt.block_on(system.shutdown());
                    return json!({ "harness_error": format!("missing state root {h}") });
                }
            };
            per_block_json.push(json!({
                "index": h,
                "hash": b_hash,
                "state_root": root_hex,
                "tx_results": tx_results_json,
            }));
        }
    }

    let state_ns = state_root_namespace_id();
    let mut storage_entries: Vec<(i32, String, String)> = system
        .store()
        .find(None, SeekDirection::Forward)
        .filter(|(k, _)| k.id != state_ns)
        .map(|(k, v)| (k.id, hex::encode(k.suffix()), hex::encode(v.value_bytes())))
        .collect();
    storage_entries.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let storage_json: Vec<Value> = storage_entries
        .into_iter()
        .map(|(id, key_hex, value_hex)| {
            json!({
                "id": id,
                "key_hex": key_hex,
                "value_hex": value_hex,
            })
        })
        .collect();

    if let Err(e) = rt.block_on(system.shutdown()) {
        return json!({ "harness_error": format!("NeoSystem shutdown: {e}") });
    }

    json!({
        "per_block": per_block_json,
        "final_storage": storage_json,
    })
}

fn encode_trace_item(item: &StackItem, depth: u8) -> Value {
    match item {
        StackItem::Null => json!({ "t": "Null" }),
        StackItem::Boolean(b) => json!({ "t": "Boolean", "v": b }),
        StackItem::Integer(i) => json!({ "t": "Integer", "v": i.to_string() }),
        StackItem::ByteString(b) => {
            json!({ "t": "ByteString", "v": hex::encode(&b[..b.len().min(64)]) })
        }
        StackItem::Buffer(b) => json!({
            "t": "Buffer",
            "v": b.with_data(|bytes| hex::encode(&bytes[..bytes.len().min(64)])),
        }),
        StackItem::Array(a) => {
            if depth == 0 {
                json!({ "t": "Array", "len": a.len() })
            } else {
                json!({
                    "t": "Array",
                    "v": a.items().iter().take(8).map(|c| encode_trace_item(c, depth - 1)).collect::<Vec<_>>(),
                })
            }
        }
        StackItem::Struct(s) => {
            if depth == 0 {
                json!({ "t": "Struct", "len": s.len() })
            } else {
                json!({
                    "t": "Struct",
                    "v": s.items().iter().take(8).map(|c| encode_trace_item(c, depth - 1)).collect::<Vec<_>>(),
                })
            }
        }
        StackItem::Map(m) => json!({ "t": "Map", "len": m.len() }),
        StackItem::Pointer(p) => json!({ "t": "Pointer", "v": p.position() }),
        StackItem::InteropInterface(_) => json!({ "t": "Interop" }),
    }
}

fn encode_stack_item(item: &StackItem) -> Value {
    match item {
        StackItem::Null => json!({ "t": "Null" }),
        StackItem::Boolean(b) => json!({ "t": "Boolean", "v": b }),
        StackItem::Integer(i) => json!({ "t": "Integer", "v": i.to_string() }),
        StackItem::ByteString(b) => json!({ "t": "ByteString", "v": hex::encode(b) }),
        StackItem::Buffer(b) => json!({
            "t": "Buffer",
            "v": b.with_data(|bytes| hex::encode(bytes)),
        }),
        StackItem::Array(a) => json!({
            "t": "Array",
            "v": a.items().iter().map(encode_stack_item).collect::<Vec<_>>(),
        }),
        StackItem::Struct(s) => json!({
            "t": "Struct",
            "v": s.items().iter().map(encode_stack_item).collect::<Vec<_>>(),
        }),
        StackItem::Map(m) => {
            let entries: Vec<Value> = m
                .iter()
                .map(|(k, v)| json!([encode_stack_item(&k), encode_stack_item(&v)]))
                .collect();
            json!({ "t": "Map", "v": entries })
        }
        StackItem::Pointer(p) => json!({ "t": "Pointer", "v": p.position() }),
        StackItem::InteropInterface(_) => json!({ "t": "Interop" }),
    }
}
