//! Heavy deep soak probes:
//! 1. `lifecycle_hardfork_crossing`: multi-block contract lifecycle (`deploy`,
//!    `>64`-key `PagedLiveCursor` pagination, `CallFlags::ALL` iterate+mutate+`TRY/CATCH`
//!    rollback, `TemporaryStorage`, and `GAS`/`NEO` transfers) across hardforks.
//! 2. `internal_4way_self_diff`: pure in-process Rust equivalence check comparing
//!    serial `MemoryStore` + archive `HashTrie` against `Block-STM` + `MdbxStore`
//!    (with cold `StaticFileStore` tiering) + pruned `PathTrie` (with random
//!    `catchup_defer_mpt` gap rebuild) across dynamic per-block hardfork crossings.

use crate::coverage::CoverageBitmap;
use crate::targets::{
    DEFAULT_TIMESTAMP_MS, FuzzExecOutcome, build_pusht_tx, build_transfer_script,
    oracle_bft_account,
};
use arbitrary::Unstructured;
use neo_cryptography::MerkleTree;
use neo_cryptography::{ECCurve, ECPoint};
use neo_execution::contract_state::{ContractState, NefFile};
use neo_execution::native::{NativeContract, NativeHelpers};
use neo_execution::{ContractManagement, GasToken, NeoToken, TemporaryStorage};
use neo_primitives::codec::{BinaryWriter, MemoryReader, Serializable};
use neo_primitives::{CallFlags, UInt160, UInt256, WitnessScope};
use neo_protocol::payloads::{Block, Header, Transaction, Witness};
use neo_protocol::{Hardfork, ProtocolSettings};
use neo_storage::SeekDirection;
use neo_storage::persistence::StoreProvider;
use neo_storage::persistence::providers::mdbx::{MdbxConfig, MdbxStoreProvider, TieringPolicy};
use neo_storage::persistence::storage::StorageConfig;
use neo_system::state_service::commit_handlers::read_state_root_record;
use neo_system::state_service::{
    AsyncStateRootConfig, StateServiceSettings, UnhandledExceptionPolicy,
};
use neo_system::{ExecutionMode, NeoSystem};
use neo_vm::{OpCode, ScriptBuilder};
use serde_json::{Value, json};
use std::sync::Arc;

const MAINNET_COMMITTEE_HEX: [&str; 7] = [
    "03b209fd4f53a7170ea4444e0cb0a6bb6a53c2bd016926989cf85f9b0fba17a70c",
    "02df48f60e8f3e01c48ff40b9b7f1310d7a8b2a193188befe1c2e3df740e895093",
    "03b8d9d5771d8f513aa0869b9cc8d50986403b78c6da36890638c3d46a5adce04a",
    "02ca0e27697b9c248f6f16e085fd0061e26f44da85b58ee835c110caa5ec3ba554",
    "024c7b7fb6c310fccf1ba33b082519d82964ea93868d676662d4a59ad548df0e7d",
    "02aaec38470f6aad0042c6e877cfd8087d2676b0f516fddd362801b9bd3936399e",
    "02486fd15702c4490a26703112a5cc1d0923fd697a33406bd5a1c00e0013b09a70",
];

fn build_lifecycle_contract_deploy_tx(bft: &UInt160, nonce: u32) -> (Vec<u8>, UInt160) {
    // Method 0: `bulkPut(count)` — writes `count` keys under prefix 0x50 (crosses 64-entry page boundary).
    let mut bulk_code = ScriptBuilder::new();
    bulk_code.emit_opcode(OpCode::INITSLOT);
    bulk_code.emit_raw(&[1, 1]); // 1 local (i), 1 arg (count)
    bulk_code.emit_push_int(0);
    bulk_code.emit_opcode(OpCode::STLOC0);
    // loop top (ip = 5):
    let loop_start = bulk_code.len();
    bulk_code.emit_opcode(OpCode::LDLOC0);
    bulk_code.emit_opcode(OpCode::LDARG0);
    let jmp_exit_pos = bulk_code.len();
    bulk_code.emit_opcode(OpCode::JMPGE);
    bulk_code.emit_raw(&[0]); // patched below
    // value = i, key = CAT(0x50, i)
    bulk_code.emit_opcode(OpCode::LDLOC0);
    bulk_code.emit_push_byte_array(&[0x50]);
    bulk_code.emit_opcode(OpCode::LDLOC0);
    bulk_code.emit_opcode(OpCode::CAT);
    let _ = bulk_code.emit_syscall("System.Storage.Local.Put");
    bulk_code.emit_opcode(OpCode::LDLOC0);
    bulk_code.emit_opcode(OpCode::INC);
    bulk_code.emit_opcode(OpCode::STLOC0);
    let back_off = (loop_start as i8) - (bulk_code.len() as i8);
    bulk_code.emit_opcode(OpCode::JMP);
    bulk_code.emit_raw(&[back_off as u8]);
    let exit_pos = bulk_code.len();
    bulk_code.emit_opcode(OpCode::LDLOC0);
    bulk_code.emit_opcode(OpCode::RET);
    let mut bulk_bytes = bulk_code.to_array();
    bulk_bytes[jmp_exit_pos + 1] = (exit_pos - jmp_exit_pos) as u8;

    // Method 1: `scanMutate(prefix, skipThrow)` — iterates prefix while mutating & optionally throwing inside TRY.
    let mut scan_code = ScriptBuilder::new();
    scan_code.emit_opcode(OpCode::INITSLOT);
    scan_code.emit_raw(&[2, 2]); // local0=iter, local1=hits, arg0=prefix, arg1=doThrow
    scan_code.emit_push_int(0);
    scan_code.emit_opcode(OpCode::STLOC1);
    scan_code.emit_push_int(0x04); // ValuesOnly
    scan_code.emit_opcode(OpCode::LDARG0);
    let _ = scan_code.emit_syscall("System.Storage.Local.Find");
    scan_code.emit_opcode(OpCode::STLOC0);
    let sloop = scan_code.len();
    scan_code.emit_opcode(OpCode::LDLOC0);
    let _ = scan_code.emit_syscall("System.Iterator.Next");
    let sjmp_exit = scan_code.len();
    scan_code.emit_opcode(OpCode::JMPIFNOT);
    scan_code.emit_raw(&[0]);
    scan_code.emit_opcode(OpCode::LDLOC1);
    scan_code.emit_opcode(OpCode::INC);
    scan_code.emit_opcode(OpCode::STLOC1);
    // Write a mutation key while iterator is open to test live cell isolation.
    scan_code.emit_push_byte_array(b"mut");
    scan_code.emit_push_byte_array(b"mk");
    scan_code.emit_opcode(OpCode::LDLOC1);
    scan_code.emit_opcode(OpCode::CAT);
    let _ = scan_code.emit_syscall("System.Storage.Local.Put");
    let sback = (sloop as i8) - (scan_code.len() as i8);
    scan_code.emit_opcode(OpCode::JMP);
    scan_code.emit_raw(&[sback as u8]);
    let sexit = scan_code.len();
    scan_code.emit_opcode(OpCode::LDARG1);
    let sjmp_ret = scan_code.len();
    scan_code.emit_opcode(OpCode::JMPIFNOT);
    scan_code.emit_raw(&[0]);
    scan_code.emit_push_byte_array(b"rollback");
    scan_code.emit_opcode(OpCode::THROW);
    let sret = scan_code.len();
    scan_code.emit_opcode(OpCode::LDLOC1);
    scan_code.emit_opcode(OpCode::RET);
    let mut scan_bytes = scan_code.to_array();
    scan_bytes[sjmp_exit + 1] = (sexit - sjmp_exit) as u8;
    scan_bytes[sjmp_ret + 1] = (sret - sjmp_ret) as u8;

    let scan_offset = bulk_bytes.len();
    let mut code = bulk_bytes;
    code.extend_from_slice(&scan_bytes);

    let nef = NefFile::new("parity-soak".to_string(), code);
    let mut nef_w = BinaryWriter::new();
    let _ = nef.serialize(&mut nef_w);
    let nef_bytes = nef_w.into_bytes();

    let manifest = json!({
        "name": "SoakLifecycle",
        "groups": [],
        "features": {},
        "supportedstandards": [],
        "abi": {
            "methods": [
                {
                    "name": "bulkPut",
                    "parameters": [{ "name": "count", "type": "Integer" }],
                    "returntype": "Integer",
                    "offset": 0,
                    "safe": false
                },
                {
                    "name": "scanMutate",
                    "parameters": [
                        { "name": "prefix", "type": "ByteArray" },
                        { "name": "doThrow", "type": "Boolean" }
                    ],
                    "returntype": "Integer",
                    "offset": scan_offset,
                    "safe": false
                }
            ],
            "events": []
        },
        "permissions": [{ "contract": "*", "methods": "*" }],
        "trusts": [],
        "extra": Value::Null
    });
    let manifest_bytes = serde_json::to_vec(&manifest).expect("manifest json");
    let contract_hash = ContractState::calculate_hash(bft, nef.checksum, "SoakLifecycle");
    let cm_hash = ContractManagement::contract_hash();
    let mut sb = ScriptBuilder::new();
    sb.emit_push_byte_array(&manifest_bytes);
    sb.emit_push_byte_array(&nef_bytes);
    sb.emit_push_int(2);
    sb.emit_opcode(OpCode::PACK);
    sb.emit_push_int(i64::from(CallFlags::ALL.bits()));
    sb.emit_push_byte_array(b"deploy");
    sb.emit_push_byte_array(&cm_hash.to_bytes());
    let _ = sb.emit_syscall("System.Contract.Call");
    sb.emit_opcode(OpCode::RET);
    let tx = build_pusht_tx(
        nonce,
        1_500_000_000,
        500_000,
        200,
        &[(*bft, WitnessScope::CALLED_BY_ENTRY)],
        &[],
        &sb.to_array(),
    );
    (tx, contract_hash)
}

fn build_lifecycle_tx_matrix(u: &mut Unstructured<'_>) -> Vec<Vec<Vec<u8>>> {
    let bft = oracle_bft_account();
    let gas_hash = GasToken::contract_hash();
    let neo_hash = NeoToken::contract_hash();
    let mut nonce = u.int_in_range(1u32..=100_000).unwrap_or(1);
    let mut out_blocks: Vec<Vec<Vec<u8>>> = Vec::new();
    let (deploy_tx, contract_hash) = build_lifecycle_contract_deploy_tx(&bft, nonce);
    nonce = nonce.wrapping_add(1);
    out_blocks.push(vec![deploy_tx]);

    // Write 66..=80 keys to cross `STORAGE_ITERATOR_PAGE_SIZE = 64` boundary.
    let count = i64::from(u.int_in_range(66u8..=80).unwrap_or(70));
    let mut bulk_sb = ScriptBuilder::new();
    bulk_sb.emit_push_int(count);
    bulk_sb.emit_push_int(1);
    bulk_sb.emit_opcode(OpCode::PACK);
    bulk_sb.emit_push_int(i64::from(CallFlags::ALL.bits()));
    bulk_sb.emit_push_byte_array(b"bulkPut");
    bulk_sb.emit_push_byte_array(&contract_hash.to_bytes());
    let _ = bulk_sb.emit_syscall("System.Contract.Call");
    bulk_sb.emit_opcode(OpCode::RET);
    let bulk_tx = build_pusht_tx(
        nonce,
        2_000_000_000,
        500_000,
        200,
        &[(bft, WitnessScope::CALLED_BY_ENTRY)],
        &[],
        &bulk_sb.to_array(),
    );
    nonce = nonce.wrapping_add(1);
    out_blocks.push(vec![bulk_tx]);

    let extra_blocks = u.int_in_range(4usize..=10).unwrap_or(6);
    let users = [
        UInt160::from_bytes(&[0xB1; 20]).expect("u0"),
        UInt160::from_bytes(&[0xB2; 20]).expect("u1"),
    ];
    for _ in 0..extra_blocks {
        let tx_n = u.int_in_range(1usize..=3).unwrap_or(2);
        let mut txs = Vec::with_capacity(tx_n);
        for _ in 0..tx_n {
            let kind = u.int_in_range(0u8..=3).unwrap_or(0);
            let tx = match kind {
                0 | 1 => {
                    let do_throw = kind == 1;
                    let mut sb = ScriptBuilder::new();
                    sb.emit_opcode(OpCode::TRY);
                    let catch_patch = sb.len();
                    sb.emit_raw(&[0, 0]);
                    sb.emit_push_bool(do_throw);
                    sb.emit_push_byte_array(&[0x50]);
                    sb.emit_push_int(2);
                    sb.emit_opcode(OpCode::PACK);
                    sb.emit_push_int(i64::from(CallFlags::ALL.bits()));
                    sb.emit_push_byte_array(b"scanMutate");
                    sb.emit_push_byte_array(&contract_hash.to_bytes());
                    let _ = sb.emit_syscall("System.Contract.Call");
                    let end_pos = sb.len();
                    sb.emit_opcode(OpCode::ENDTRY);
                    sb.emit_raw(&[3]);
                    let catch_pos = sb.len();
                    sb.emit_opcode(OpCode::RET);
                    let exit_pos = sb.len();
                    sb.emit_opcode(OpCode::RET);
                    let mut arr = sb.to_array();
                    arr[catch_patch] = (catch_pos - (catch_patch - 1)) as u8;
                    arr[end_pos + 1] = (exit_pos - end_pos) as u8;
                    build_pusht_tx(
                        nonce,
                        2_000_000_000,
                        500_000,
                        200,
                        &[(bft, WitnessScope::CALLED_BY_ENTRY)],
                        &[],
                        &arr,
                    )
                }
                2 => {
                    let to = &users[u.int_in_range(0usize..=1).unwrap_or(0)];
                    let s = build_transfer_script(&gas_hash, &bft, to, 1_000_000);
                    build_pusht_tx(
                        nonce,
                        100_000_000,
                        300_000,
                        200,
                        &[(bft, WitnessScope::CALLED_BY_ENTRY)],
                        &[],
                        &s,
                    )
                }
                _ => {
                    let to = &users[u.int_in_range(0usize..=1).unwrap_or(1)];
                    let s = build_transfer_script(&neo_hash, &bft, to, 1);
                    build_pusht_tx(
                        nonce,
                        100_000_000,
                        300_000,
                        200,
                        &[(bft, WitnessScope::CALLED_BY_ENTRY)],
                        &[],
                        &s,
                    )
                }
            };
            nonce = nonce.wrapping_add(1);
            txs.push(tx);
        }
        out_blocks.push(txs);
    }
    out_blocks
}

/// Deep Probe 1: 6..=12 block lifecycle crossing `>64`-key pagination and child `TRY/CATCH` rollbacks.
pub(crate) fn target_lifecycle_hardfork_crossing(
    u: &mut Unstructured<'_>,
    bitmap: &CoverageBitmap,
) -> FuzzExecOutcome {
    const FORKS: &[&str] = &["faun", "gorgon", "huyao", "huyao"];
    let hardfork = FORKS[u.int_in_range(0usize..=(FORKS.len() - 1)).unwrap_or(3)];
    let raw_blocks = build_lifecycle_tx_matrix(u);
    let mut prev_ts = DEFAULT_TIMESTAMP_MS;
    let mut blocks = Vec::with_capacity(raw_blocks.len());
    let mut new_cov = bitmap.record_edge(0x800, raw_blocks.len() as u64, 1);
    new_cov |= bitmap.record_edge(0x801, hardfork.len() as u64, 1);
    for (idx, txs) in raw_blocks.iter().enumerate() {
        prev_ts += 15_000;
        new_cov |= bitmap.record_edge(0x802 + idx as u64, txs.len() as u64, 1);
        let hex_txs: Vec<String> = txs.iter().map(hex::encode).collect();
        blocks.push(json!({
            "block_index": (idx + 1) as u32,
            "timestamp": prev_ts,
            "primary_index": idx % 7,
            "txs": hex_txs,
        }));
    }
    FuzzExecOutcome {
        new_coverage: new_cov,
        internal_bug: None,
        oracle_req: Some(json!({
            "op": "exec_blocks",
            "hardfork": hardfork,
            "include_mpt": true,
            "mode": "single",
            "blocks": blocks,
        })),
    }
}

fn build_settings_dynamic_hardforks() -> ProtocolSettings {
    let standby_committee = MAINNET_COMMITTEE_HEX
        .iter()
        .map(|h| {
            let bytes = hex::decode(h).expect("hex");
            ECPoint::from_bytes_with_curve(ECCurve::secp256r1(), &bytes).expect("ecpoint")
        })
        .collect();
    let mut settings = ProtocolSettings::default_settings();
    settings.network = 860_833_102;
    settings.address_version = 0x35;
    settings.standby_committee = standby_committee;
    settings.validators_count = 7;
    settings.milliseconds_per_block = 15_000;
    settings.max_transactions_per_block = 512;
    settings.max_valid_until_block_increment = 5_760;
    settings.memory_pool_max_transactions = 50_000;
    settings.hardforks.clear();
    settings.hardforks.insert(Hardfork::HfAspidochelone, 0);
    settings.hardforks.insert(Hardfork::HfBasilisk, 0);
    settings.hardforks.insert(Hardfork::HfCockatrice, 1);
    settings.hardforks.insert(Hardfork::HfDomovoi, 1);
    settings.hardforks.insert(Hardfork::HfEchidna, 2);
    settings.hardforks.insert(Hardfork::HfFaun, 2);
    settings.hardforks.insert(Hardfork::HfGorgon, 3);
    settings.hardforks.insert(Hardfork::HfHuyao, 4);
    settings
}

fn build_blocks(
    raw_blocks: &[Vec<Vec<u8>>],
    genesis_hash: UInt256,
    settings: &ProtocolSettings,
) -> Result<Vec<Block>, String> {
    let mut prev_hash = genesis_hash;
    let mut out = Vec::with_capacity(raw_blocks.len());
    for (i, raw_txs) in raw_blocks.iter().enumerate() {
        let block_index = (i + 1) as u32;
        let mut txs = Vec::with_capacity(raw_txs.len());
        let mut tx_hashes = Vec::with_capacity(raw_txs.len());
        for raw in raw_txs {
            let mut r = MemoryReader::new(raw);
            let tx = <Transaction as Serializable>::deserialize(&mut r)
                .map_err(|e| format!("tx deser: {e}"))?;
            tx_hashes.push(tx.hash());
            txs.push(tx);
        }
        let merkle = MerkleTree::compute_root(&tx_hashes).unwrap_or_else(UInt256::zero);
        let mut header = Header::new();
        header.set_version(0);
        header.set_prev_hash(prev_hash);
        header.set_merkle_root(merkle);
        header.set_timestamp(DEFAULT_TIMESTAMP_MS + u64::from(block_index) * 15_000);
        header.set_nonce(0);
        header.set_index(block_index);
        header.set_primary_index((i % 7) as u8);
        header.set_next_consensus(NativeHelpers::get_bft_address(
            &settings.standby_validators(),
        ));
        header.witness = Witness::new_with_scripts(Vec::new(), vec![OpCode::PUSH1.byte()]);
        let block = Block {
            header,
            transactions: txs,
        };
        prev_hash = block.hash();
        out.push(block);
    }
    Ok(out)
}

/// Deep Probe 2: Pure in-process 4-way equivalence check:
/// - Stack A: `ExecutionMode::Canonical` (serial) + `MemoryStore` + archive `HashTrie` (`full_state=true`)
/// - Stack B: `ExecutionMode::Auto` (Block-STM + fast-ops) + `MdbxStore` (`HybridDefault`) + pruned `PathTrie`
///   with random `catchup_defer_mpt` gap + atomic rebuild mid-chain, OR `persist_block_batch`,
///   OR `persist_block_batch` + `AsyncStateRootPipeline`.
pub(crate) fn target_internal_4way_self_diff(
    u: &mut Unstructured<'_>,
    bitmap: &CoverageBitmap,
) -> FuzzExecOutcome {
    let raw_blocks = build_lifecycle_tx_matrix(u);
    let mode_sel = u.int_in_range(0u8..=2).unwrap_or(0);
    let defer_until = if mode_sel == 0 {
        u.int_in_range(0usize..=(raw_blocks.len().saturating_sub(2)))
            .unwrap_or(0)
    } else {
        0
    };
    let settings = build_settings_dynamic_hardforks();
    let mut new_cov = bitmap.record_edge(0x900, raw_blocks.len() as u64, 1);
    new_cov |= bitmap.record_edge(0x901, defer_until as u64, 1);
    new_cov |= bitmap.record_edge(0x902, u64::from(mode_sel), 1);

    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(e) => {
            return FuzzExecOutcome {
                new_coverage: new_cov,
                internal_bug: Some(format!("runtime init: {e}")),
                oracle_req: None,
            };
        }
    };
    let _guard = rt.enter();

    let state_a = StateServiceSettings {
        full_state: true,
        path: String::new(),
        network: settings.network,
        auto_verify: false,
        max_find_result_items: 100,
        exception_policy: UnhandledExceptionPolicy::StopPlugin,
    };
    let sys_a = match NeoSystem::new_with_state_service(settings.clone(), None, None, Some(state_a))
    {
        Ok(s) => s,
        Err(e) => {
            return FuzzExecOutcome {
                new_coverage: new_cov,
                internal_bug: Some(format!("sys_a init: {e}")),
                oracle_req: None,
            };
        }
    };
    let Ok(tmp) = tempfile::tempdir() else {
        let _ = rt.block_on(sys_a.shutdown());
        return FuzzExecOutcome {
            new_coverage: new_cov,
            internal_bug: Some("tempdir failed".to_string()),
            oracle_req: None,
        };
    };
    let db_path = tmp.path().join("chain");
    let db_path_str = db_path.to_string_lossy().into_owned();
    let cfg = MdbxConfig::from_storage_config(StorageConfig {
        path: db_path,
        ..StorageConfig::default()
    })
    .with_max_map_size(64 * 1024 * 1024)
    .with_tiering(TieringPolicy::HybridDefault {
        inline_threshold_bytes: 32,
        cold_ledger_min_bytes: 32,
    });
    let provider: Arc<dyn StoreProvider> = Arc::new(MdbxStoreProvider::new(cfg));
    let state_b = StateServiceSettings {
        full_state: false,
        path: String::new(),
        network: settings.network,
        auto_verify: false,
        max_find_result_items: 100,
        exception_policy: UnhandledExceptionPolicy::StopPlugin,
    };
    let sys_b = match NeoSystem::new_with_state_service(
        settings.clone(),
        Some(provider),
        Some(db_path_str),
        Some(state_b),
    ) {
        Ok(s) => s,
        Err(e) => {
            let _ = rt.block_on(sys_a.shutdown());
            return FuzzExecOutcome {
                new_coverage: new_cov,
                internal_bug: Some(format!("sys_b init: {e}")),
                oracle_req: None,
            };
        }
    };

    let mut internal_bug = None;
    let genesis_hash = sys_a.genesis_block().hash();
    let blocks = match build_blocks(&raw_blocks, genesis_hash, &settings) {
        Ok(b) => b,
        Err(e) => {
            let _ = rt.block_on(sys_a.shutdown());
            let _ = rt.block_on(sys_b.shutdown());
            return FuzzExecOutcome {
                new_coverage: new_cov,
                internal_bug: Some(e),
                oracle_req: None,
            };
        }
    };

    let tip = blocks.len() as u32;
    if mode_sel == 2 {
        sys_b.set_block_stm_execution(true);
        if let Err(e) = sys_b.enable_async_state_root_pipeline(AsyncStateRootConfig::default()) {
            internal_bug = Some(format!("sys_b enable_async_state_root_pipeline: {e}"));
        }
    }
    if internal_bug.is_none() {
        for block in &blocks {
            let h = block.index();
            if let Err(e) =
                sys_a.persist_block_with_execution_mode(block.clone(), ExecutionMode::Canonical)
            {
                internal_bug = Some(format!("sys_a persist block {h}: {e}"));
                break;
            }
        }
    }
    if internal_bug.is_none() {
        if mode_sel == 0 {
            for (idx, block) in blocks.iter().enumerate() {
                let h = block.index();
                if defer_until > 0
                    && idx == 0
                    && let Some(handlers) = sys_b.state_commit_handlers()
                {
                    handlers.set_catchup_defer_mpt(true);
                }
                if let Err(e) =
                    sys_b.persist_block_with_execution_mode(block.clone(), ExecutionMode::Auto)
                {
                    internal_bug = Some(format!("sys_b persist block {h}: {e}"));
                    break;
                }
                if defer_until > 0
                    && idx + 1 == defer_until
                    && let Some(handlers) = sys_b.state_commit_handlers()
                {
                    let _ = handlers.rebuild_deferred_mpt_at_tip(&sys_b.store(), None, h);
                }
            }
        } else {
            sys_b.set_block_stm_execution(true);
            if let Err(e) = sys_b.persist_block_batch(blocks.clone()) {
                internal_bug = Some(format!("sys_b persist_block_batch (mode={mode_sel}): {e}"));
            } else if mode_sel == 2
                && let Err(e) =
                    sys_b.wait_until_state_root_height(tip, std::time::Duration::from_secs(30))
            {
                internal_bug = Some(format!("sys_b wait_until_state_root_height({tip}): {e}"));
            }
        }
    }

    if internal_bug.is_none() {
        let cache_a = sys_a.store_cache();
        let cache_b = sys_b.store_cache();
        let root_a = read_state_root_record(&cache_a, tip)
            .ok()
            .flatten()
            .map(|r| r.root_hash);
        let root_b = read_state_root_record(&cache_b, tip)
            .ok()
            .flatten()
            .map(|r| r.root_hash);
        if root_a.is_none() || root_a != root_b {
            internal_bug = Some(format!(
                "4-way StateRoot mismatch at tip {tip} (mode_sel={mode_sel}, defer_until={defer_until}): archive_canonical={root_a:?} vs pruned_mdbx_auto={root_b:?}"
            ));
        } else {
            // Compare all live non-StateService storage key/value pairs byte-for-byte.
            let state_ns = neo_system::state_service::record_schema::namespace_id();
            let kv_a: Vec<(Vec<u8>, Vec<u8>)> = cache_a
                .find(None, SeekDirection::Forward)
                .filter(|(k, _)| k.id != state_ns)
                .map(|(k, v)| (k.to_array(), v.value_bytes().into_owned()))
                .collect();
            let kv_b: Vec<(Vec<u8>, Vec<u8>)> = cache_b
                .find(None, SeekDirection::Forward)
                .filter(|(k, _)| k.id != state_ns)
                .map(|(k, v)| (k.to_array(), v.value_bytes().into_owned()))
                .collect();
            if kv_a != kv_b {
                internal_bug = Some(format!(
                    "4-way final storage mismatch at tip {tip} (mode_sel={mode_sel}): len {} vs {}",
                    kv_a.len(),
                    kv_b.len()
                ));
            } else if let Some(root) = root_a {
                new_cov |= bitmap.record_edge(0x910, u64::from(root.to_array()[0]), 1);
                new_cov |= bitmap.record_edge(0x911, kv_a.len() as u64, 1);
            }
        }
    }

    let _ = rt.block_on(sys_a.shutdown());
    let _ = rt.block_on(sys_b.shutdown());

    FuzzExecOutcome {
        new_coverage: new_cov,
        internal_bug,
        oracle_req: None,
    }
}

fn build_wave3_receiver_deploy_tx(bft: &UInt160, nonce: u32) -> (Vec<u8>, UInt160) {
    let temp_hash = NativeContract::hash(&TemporaryStorage::new());

    // Method 0: `onNEP17Payment(from, amount, data)` — increments key 0x20 by 1.
    let mut pay_code = ScriptBuilder::new();
    pay_code.emit_opcode(OpCode::INITSLOT);
    pay_code.emit_raw(&[0, 3]);
    pay_code.emit_push_byte_array(&[0x20]);
    let _ = pay_code.emit_syscall("System.Storage.Local.Get");
    pay_code.emit_opcode(OpCode::DUP);
    let jmp_init = pay_code.len();
    pay_code.emit_opcode(OpCode::ISNULL);
    pay_code.emit_opcode(OpCode::JMPIFNOT);
    let jmp_init_off = pay_code.len();
    pay_code.emit_raw(&[0]);
    pay_code.emit_opcode(OpCode::DROP);
    pay_code.emit_push_int(0);
    let after_init = pay_code.len();
    pay_code.emit_opcode(OpCode::INC);
    pay_code.emit_push_byte_array(&[0x20]);
    let _ = pay_code.emit_syscall("System.Storage.Local.Put");
    pay_code.emit_opcode(OpCode::RET);
    let mut pay_bytes = pay_code.to_array();
    pay_bytes[jmp_init_off] = (after_init - (jmp_init + 1)) as u8;

    // Method 1: `tempPut(key, val, lifetime)` — writes ephemeral entry via TemporaryStorage.put.
    let mut temp_code = ScriptBuilder::new();
    temp_code.emit_opcode(OpCode::INITSLOT);
    temp_code.emit_raw(&[0, 3]);
    temp_code.emit_opcode(OpCode::LDARG2);
    temp_code.emit_opcode(OpCode::LDARG1);
    temp_code.emit_opcode(OpCode::LDARG0);
    temp_code.emit_push_int(3);
    temp_code.emit_opcode(OpCode::PACK);
    temp_code.emit_push_int(i64::from(CallFlags::ALL.bits()));
    temp_code.emit_push_byte_array(b"put");
    temp_code.emit_push_byte_array(&temp_hash.to_bytes());
    let _ = temp_code.emit_syscall("System.Contract.Call");
    temp_code.emit_opcode(OpCode::RET);
    let temp_bytes = temp_code.to_array();

    // Method 2: `putGet(key, val)` — Local.Put then Local.Get.
    let mut pg_code = ScriptBuilder::new();
    pg_code.emit_opcode(OpCode::INITSLOT);
    pg_code.emit_raw(&[0, 2]);
    pg_code.emit_opcode(OpCode::LDARG1);
    pg_code.emit_opcode(OpCode::LDARG0);
    let _ = pg_code.emit_syscall("System.Storage.Local.Put");
    pg_code.emit_opcode(OpCode::LDARG0);
    let _ = pg_code.emit_syscall("System.Storage.Local.Get");
    pg_code.emit_opcode(OpCode::RET);
    let pg_bytes = pg_code.to_array();

    let temp_offset = pay_bytes.len();
    let pg_offset = temp_offset + temp_bytes.len();
    let mut code = pay_bytes;
    code.extend_from_slice(&temp_bytes);
    code.extend_from_slice(&pg_bytes);

    let nef = NefFile::new("parity-wave3".to_string(), code);
    let mut nef_w = BinaryWriter::new();
    let _ = nef.serialize(&mut nef_w);
    let nef_bytes = nef_w.into_bytes();

    let manifest = json!({
        "name": "Wave3Receiver",
        "groups": [],
        "features": {},
        "supportedstandards": [],
        "abi": {
            "methods": [
                {
                    "name": "onNEP17Payment",
                    "parameters": [
                        { "name": "from", "type": "Hash160" },
                        { "name": "amount", "type": "Integer" },
                        { "name": "data", "type": "Any" }
                    ],
                    "returntype": "Void",
                    "offset": 0,
                    "safe": false
                },
                {
                    "name": "tempPut",
                    "parameters": [
                        { "name": "key", "type": "ByteArray" },
                        { "name": "value", "type": "ByteArray" },
                        { "name": "lifetime", "type": "Integer" }
                    ],
                    "returntype": "Void",
                    "offset": temp_offset,
                    "safe": false
                },
                {
                    "name": "putGet",
                    "parameters": [
                        { "name": "key", "type": "ByteArray" },
                        { "name": "value", "type": "ByteArray" }
                    ],
                    "returntype": "Any",
                    "offset": pg_offset,
                    "safe": false
                }
            ],
            "events": []
        },
        "permissions": [{ "contract": "*", "methods": "*" }],
        "trusts": [],
        "extra": Value::Null
    });
    let manifest_bytes = serde_json::to_vec(&manifest).expect("manifest json");
    let contract_hash = ContractState::calculate_hash(bft, nef.checksum, "Wave3Receiver");
    let cm_hash = ContractManagement::contract_hash();
    let mut sb = ScriptBuilder::new();
    sb.emit_push_byte_array(&manifest_bytes);
    sb.emit_push_byte_array(&nef_bytes);
    sb.emit_push_int(2);
    sb.emit_opcode(OpCode::PACK);
    sb.emit_push_int(i64::from(CallFlags::ALL.bits()));
    sb.emit_push_byte_array(b"deploy");
    sb.emit_push_byte_array(&cm_hash.to_bytes());
    let _ = sb.emit_syscall("System.Contract.Call");
    sb.emit_opcode(OpCode::RET);
    let tx = build_pusht_tx(
        nonce,
        1_500_000_000,
        500_000,
        200,
        &[(*bft, WitnessScope::CALLED_BY_ENTRY)],
        &[],
        &sb.to_array(),
    );
    (tx, contract_hash)
}

/// Builds a `GasToken.transfer` script exercising `RelaxedTransferParams` / `TransferTail`.
fn build_relaxed_gas_transfer_script(
    from: &UInt160,
    to: &UInt160,
    amount: i64,
    data_kind: u8,
    tail_kind: u8,
) -> Vec<u8> {
    let gas_hash = GasToken::contract_hash();
    let mut sb = ScriptBuilder::new();
    match data_kind {
        0 => {
            sb.emit_opcode(OpCode::PUSHNULL);
        }
        1 => {
            sb.emit_opcode(OpCode::PUSHM1);
        }
        2 => {
            sb.emit_push_int(0);
        }
        3 => {
            sb.emit_push_int(7);
        }
        4 => {
            sb.emit_push_int(16);
        }
        _ => {
            // Empty PUSHDATA1 (`0x0c 0x00`).
            sb.emit_opcode(OpCode::PUSHDATA1);
            sb.emit_raw(&[0x00]);
        }
    }
    sb.emit_push_int(amount);
    sb.emit_push_byte_array(&to.to_bytes());
    sb.emit_push_byte_array(&from.to_bytes());
    sb.emit_push_int(4);
    sb.emit_opcode(OpCode::PACK);
    sb.emit_push_int(i64::from(CallFlags::ALL.bits()));
    sb.emit_push_byte_array(b"transfer");
    sb.emit_push_byte_array(&gas_hash.to_bytes());
    let _ = sb.emit_syscall("System.Contract.Call");
    match tail_kind {
        0 => {} // bare syscall
        1 => {
            sb.emit_opcode(OpCode::RET);
        }
        2 => {
            sb.emit_opcode(OpCode::ASSERT);
        }
        _ => {
            sb.emit_opcode(OpCode::ASSERT);
            sb.emit_opcode(OpCode::RET);
        }
    }
    sb.to_array()
}

fn build_wave3_tx_matrix(u: &mut Unstructured<'_>, bitmap: &CoverageBitmap) -> (Vec<Vec<Vec<u8>>>, bool) {
    let bft = oracle_bft_account();
    let gas_hash = GasToken::contract_hash();
    let neo_hash = NeoToken::contract_hash();
    let users = [
        UInt160::from_bytes(&[0xC1; 20]).expect("u0"),
        UInt160::from_bytes(&[0xC2; 20]).expect("u1"),
        UInt160::from_bytes(&[0xC3; 20]).expect("u2"),
    ];
    let mut nonce = u.int_in_range(1u32..=100_000).unwrap_or(1);
    let mut out_blocks: Vec<Vec<Vec<u8>>> = Vec::new();
    let mut new_cov = false;

    // Block 1: deploy Wave3Receiver and fund users[0] (GAS + NEO) and users[1] (GAS for negative CheckWitness fee burn).
    let (deploy_tx, recv_hash) = build_wave3_receiver_deploy_tx(&bft, nonce);
    nonce = nonce.wrapping_add(1);
    let fund_gas = build_transfer_script(&gas_hash, &bft, &users[0], 50_000_000_000);
    let fund_gas_tx = build_pusht_tx(
        nonce,
        100_000_000,
        500_000,
        200,
        &[(bft, WitnessScope::CALLED_BY_ENTRY)],
        &[],
        &fund_gas,
    );
    nonce = nonce.wrapping_add(1);
    let fund_gas_u1 = build_transfer_script(&gas_hash, &bft, &users[1], 10_000_000_000);
    let fund_gas_u1_tx = build_pusht_tx(
        nonce,
        100_000_000,
        500_000,
        200,
        &[(bft, WitnessScope::CALLED_BY_ENTRY)],
        &[],
        &fund_gas_u1,
    );
    nonce = nonce.wrapping_add(1);
    let fund_neo = build_transfer_script(&neo_hash, &bft, &users[0], 100);
    let fund_neo_tx = build_pusht_tx(
        nonce,
        100_000_000,
        500_000,
        200,
        &[(bft, WitnessScope::CALLED_BY_ENTRY)],
        &[],
        &fund_neo,
    );
    nonce = nonce.wrapping_add(1);
    out_blocks.push(vec![deploy_tx, fund_gas_tx, fund_gas_u1_tx, fund_neo_tx]);

    let extra_blocks = u.int_in_range(4usize..=9).unwrap_or(6);
    for b_idx in 0..extra_blocks {
        let block_kind = u.int_in_range(0u8..=4).unwrap_or(1);
        new_cov |= bitmap.record_edge(0xA00 + b_idx as u64, u64::from(block_kind), 1);
        match block_kind {
            0 => {
                // Empty block -> exercises `EmptyBatchFastState` in mixed batches.
                out_blocks.push(Vec::new());
            }
            1 | 2 => {
                // Pure SimpleTx block of 1..=6 relaxed plain-account GasToken transfers.
                let n = u.int_in_range(1usize..=6).unwrap_or(3);
                let mut txs = Vec::with_capacity(n);
                for _ in 0..n {
                    let from_sel = u.int_in_range(0u8..=3).unwrap_or(0);
                    let from = if from_sel == 0 { &bft } else { &users[0] };
                    let to_sel = u.int_in_range(0u8..=3).unwrap_or(1);
                    let to = if to_sel == 3 {
                        from // self-transfer
                    } else {
                        &users[usize::from(to_sel)]
                    };
                    let amt = match u.int_in_range(0u8..=5).unwrap_or(0) {
                        0 => 0,
                        1 => 1,
                        2 => 100_000,
                        3 => -1,                      // invalid negative amount
                        4 => 999_999_999_999_999i64,  // over-balance -> FAULT/false
                        _ => i64::from(u.int_in_range(1u32..=500_000).unwrap_or(1000)),
                    };
                    let data_kind = u.int_in_range(0u8..=5).unwrap_or(0);
                    let tail_kind = u.int_in_range(0u8..=3).unwrap_or(3);
                    new_cov |= bitmap.record_edge(0xA20, u64::from(data_kind * 4 + tail_kind), 1);
                    let script = build_relaxed_gas_transfer_script(from, to, amt, data_kind, tail_kind);
                    let signer = if u.int_in_range(0u8..=15).unwrap_or(1) == 0 {
                        // Wrong signer -> CheckWitness failure inside fast-path!
                        users[1]
                    } else {
                        *from
                    };
                    txs.push(build_pusht_tx(
                        nonce,
                        100_000_000,
                        200_000,
                        200,
                        &[(signer, WitnessScope::CALLED_BY_ENTRY)],
                        &[],
                        &script,
                    ));
                    nonce = nonce.wrapping_add(1);
                }
                out_blocks.push(txs);
            }
            _ => {
                // Hybrid block: relaxed transfers + onNEP17Payment contract call + TemporaryStorage + NEO + putGet.
                let n = u.int_in_range(1usize..=5).unwrap_or(3);
                let mut txs = Vec::with_capacity(n);
                for _ in 0..n {
                    let op = u.int_in_range(0u8..=4).unwrap_or(0);
                    new_cov |= bitmap.record_edge(0xA40, u64::from(op), 1);
                    let tx = match op {
                        0 => {
                            // Relaxed GasToken.transfer between plain accounts (hybrid_fast_op).
                            let data_kind = u.int_in_range(0u8..=5).unwrap_or(0);
                            let tail_kind = u.int_in_range(0u8..=3).unwrap_or(3);
                            let to = &users[u.int_in_range(0usize..=2).unwrap_or(1)];
                            let script = build_relaxed_gas_transfer_script(
                                &users[0], to, 1_000, data_kind, tail_kind,
                            );
                            build_pusht_tx(
                                nonce,
                                100_000_000,
                                200_000,
                                200,
                                &[(users[0], WitnessScope::CALLED_BY_ENTRY)],
                                &[],
                                &script,
                            )
                        }
                        1 => {
                            // Transfer TO Wave3Receiver contract -> MUST run onNEP17Payment!
                            let data_kind = u.int_in_range(0u8..=5).unwrap_or(0);
                            let tail_kind = u.int_in_range(0u8..=3).unwrap_or(3);
                            let script = build_relaxed_gas_transfer_script(
                                &users[0], &recv_hash, 100, data_kind, tail_kind,
                            );
                            build_pusht_tx(
                                nonce,
                                100_000_000,
                                200_000,
                                200,
                                &[(users[0], WitnessScope::CALLED_BY_ENTRY)],
                                &[],
                                &script,
                            )
                        }
                        2 => {
                            // TemporaryStorage.put with short TTL (1..=3 blocks) to toggle EMPTY_TEMP_STORAGE_EPOCH.
                            let k = [0x30, u.int_in_range(0u8..=3).unwrap_or(0)];
                            let v = [u.arbitrary::<u8>().unwrap_or(0x77); 4];
                            let life = i64::from(u.int_in_range(1u8..=3).unwrap_or(1));
                            let mut sb = ScriptBuilder::new();
                            sb.emit_push_int(life);
                            sb.emit_push_byte_array(&v);
                            sb.emit_push_byte_array(&k);
                            sb.emit_push_int(3);
                            sb.emit_opcode(OpCode::PACK);
                            sb.emit_push_int(i64::from(CallFlags::ALL.bits()));
                            sb.emit_push_byte_array(b"tempPut");
                            sb.emit_push_byte_array(&recv_hash.to_bytes());
                            let _ = sb.emit_syscall("System.Contract.Call");
                            sb.emit_opcode(OpCode::RET);
                            build_pusht_tx(
                                nonce,
                                100_000_000,
                                200_000,
                                200,
                                &[(bft, WitnessScope::CALLED_BY_ENTRY)],
                                &[],
                                &sb.to_array(),
                            )
                        }
                        3 => {
                            // NEO transfer triggering GAS reward distribution.
                            let to = &users[u.int_in_range(0usize..=2).unwrap_or(1)];
                            let amt = i64::from(u.int_in_range(1u8..=3).unwrap_or(1));
                            let script = build_transfer_script(&neo_hash, &users[0], to, amt);
                            build_pusht_tx(
                                nonce,
                                100_000_000,
                                200_000,
                                200,
                                &[(users[0], WitnessScope::CALLED_BY_ENTRY)],
                                &[],
                                &script,
                            )
                        }
                        _ => {
                            // Wave3Receiver.putGet.
                            let k = [0x40, u.int_in_range(0u8..=3).unwrap_or(0)];
                            let v = [u.arbitrary::<u8>().unwrap_or(0x55); 3];
                            let mut sb = ScriptBuilder::new();
                            sb.emit_push_byte_array(&v);
                            sb.emit_push_byte_array(&k);
                            sb.emit_push_int(2);
                            sb.emit_opcode(OpCode::PACK);
                            sb.emit_push_int(i64::from(CallFlags::ALL.bits()));
                            sb.emit_push_byte_array(b"putGet");
                            sb.emit_push_byte_array(&recv_hash.to_bytes());
                            let _ = sb.emit_syscall("System.Contract.Call");
                            sb.emit_opcode(OpCode::RET);
                            build_pusht_tx(
                                nonce,
                                100_000_000,
                                200_000,
                                200,
                                &[(bft, WitnessScope::CALLED_BY_ENTRY)],
                                &[],
                                &sb.to_array(),
                            )
                        }
                    };
                    nonce = nonce.wrapping_add(1);
                    txs.push(tx);
                }
                out_blocks.push(txs);
            }
        }
    }
    (out_blocks, new_cov)
}

fn build_settings_huyao_oracle() -> ProtocolSettings {
    let standby_committee = MAINNET_COMMITTEE_HEX
        .iter()
        .map(|h| {
            let bytes = hex::decode(h).expect("hex");
            ECPoint::from_bytes_with_curve(ECCurve::secp256r1(), &bytes).expect("ecpoint")
        })
        .collect();
    let mut settings = ProtocolSettings::default_settings();
    settings.network = 860_833_102;
    settings.address_version = 0x35;
    settings.standby_committee = standby_committee;
    settings.validators_count = 7;
    settings.milliseconds_per_block = 15_000;
    settings.max_transactions_per_block = 512;
    settings.max_valid_until_block_increment = 5_760;
    settings.memory_pool_max_transactions = 50_000;
    settings.hardforks.clear();
    for hf in [
        Hardfork::HfAspidochelone,
        Hardfork::HfBasilisk,
        Hardfork::HfCockatrice,
        Hardfork::HfDomovoi,
        Hardfork::HfEchidna,
        Hardfork::HfFaun,
        Hardfork::HfGorgon,
        Hardfork::HfHuyao,
    ] {
        settings.hardforks.insert(hf, 0);
    }
    settings
}

/// Deep Probe 3 (`wave3_fastpath_and_governance`):
/// Cross-checks **3 internal `neo-rs` execution/storage pipelines**
/// (`Canonical + MemoryStore + Archive HashTrie` vs `Auto + Block-STM + persist_block_batch + MDBX`
/// vs `Auto + Block-STM + persist_block_batch + MDBX + AsyncStateRootPipeline`)
/// AND emits the exact same chain as an `exec_blocks` request for 3-way
/// `neo-cli (C# v3.11.3) vs neo-go (v0.124.0) vs neo-rs` verification.
pub(crate) fn target_wave3_fastpath_and_governance(
    u: &mut Unstructured<'_>,
    bitmap: &CoverageBitmap,
) -> FuzzExecOutcome {
    let (raw_blocks, mut new_cov) = build_wave3_tx_matrix(u, bitmap);
    let settings = build_settings_huyao_oracle();

    let mut internal_bug = None;
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(e) => {
            return FuzzExecOutcome {
                new_coverage: new_cov,
                internal_bug: Some(format!("wave3 runtime init: {e}")),
                oracle_req: None,
            };
        }
    };
    let _guard = rt.enter();

    let open_stack = |archive: bool, use_mdbx: bool, use_async: bool| -> Result<(Arc<NeoSystem>, Option<tempfile::TempDir>), String> {
        let state_cfg = StateServiceSettings {
            full_state: archive,
            path: String::new(),
            network: settings.network,
            auto_verify: false,
            max_find_result_items: 100,
            exception_policy: UnhandledExceptionPolicy::StopPlugin,
        };
        let (sys, tmp) = if use_mdbx {
            let dir = tempfile::tempdir().map_err(|e| format!("tempdir: {e}"))?;
            let db_path = dir.path().join("chain");
            let db_path_str = db_path.to_string_lossy().into_owned();
            let cfg = MdbxConfig::from_storage_config(StorageConfig {
                path: db_path,
                ..StorageConfig::default()
            })
            .with_max_map_size(64 * 1024 * 1024)
            .with_tiering(TieringPolicy::HybridDefault {
                inline_threshold_bytes: 32,
                cold_ledger_min_bytes: 32,
            });
            let provider: Arc<dyn StoreProvider> = Arc::new(MdbxStoreProvider::new(cfg));
            let s = NeoSystem::new_with_state_service(
                settings.clone(),
                Some(provider),
                Some(db_path_str),
                Some(state_cfg),
            )
            .map_err(|e| format!("mdbx NeoSystem init: {e}"))?;
            (s, Some(dir))
        } else {
            let s = NeoSystem::new_with_state_service(settings.clone(), None, None, Some(state_cfg))
                .map_err(|e| format!("mem NeoSystem init: {e}"))?;
            (s, None)
        };
        if use_async {
            sys.set_block_stm_execution(true);
            sys.enable_async_state_root_pipeline(AsyncStateRootConfig::default())
                .map_err(|e| format!("enable_async_state_root_pipeline: {e}"))?;
        }
        Ok((sys, tmp))
    };

    if let (Ok((sys_a, _)), Ok((sys_b, _tmp_b)), Ok((sys_c, _tmp_c))) = (
        open_stack(true, false, false),
        open_stack(false, true, false),
        open_stack(false, true, true),
    ) {
        let genesis_hash = sys_a.genesis_block().hash();
        match build_blocks(&raw_blocks, genesis_hash, &settings) {
            Ok(blocks) => {
                let tip = blocks.len() as u32;
                for block in &blocks {
                    if let Err(e) = sys_a.persist_block_with_execution_mode(
                        block.clone(),
                        ExecutionMode::Canonical,
                    ) {
                        internal_bug = Some(format!("wave3 sys_a block {}: {e}", block.index()));
                        break;
                    }
                }
                if internal_bug.is_none() {
                    sys_b.set_block_stm_execution(true);
                    if let Err(e) = sys_b.persist_block_batch(blocks.clone()) {
                        internal_bug = Some(format!("wave3 sys_b batch: {e}"));
                    }
                }
                if internal_bug.is_none() {
                    if let Err(e) = sys_c.persist_block_batch(blocks) {
                        internal_bug = Some(format!("wave3 sys_c async batch: {e}"));
                    } else if let Err(e) =
                        sys_c.wait_until_state_root_height(tip, std::time::Duration::from_secs(30))
                    {
                        internal_bug = Some(format!("wave3 sys_c wait_until({tip}): {e}"));
                    }
                }
                if internal_bug.is_none() {
                    let cache_a = sys_a.store_cache();
                    let cache_b = sys_b.store_cache();
                    let cache_c = sys_c.store_cache();
                    let root_a = read_state_root_record(&cache_a, tip)
                        .ok()
                        .flatten()
                        .map(|r| r.root_hash);
                    let root_b = read_state_root_record(&cache_b, tip)
                        .ok()
                        .flatten()
                        .map(|r| r.root_hash);
                    let root_c = read_state_root_record(&cache_c, tip)
                        .ok()
                        .flatten()
                        .map(|r| r.root_hash);
                    if root_a.is_none() || root_a != root_b || root_a != root_c {
                        internal_bug = Some(format!(
                            "wave3 StateRoot mismatch at tip {tip}: canonical={root_a:?} batch_mdbx={root_b:?} async_mdbx={root_c:?}"
                        ));
                    } else {
                        let state_ns = neo_system::state_service::record_schema::namespace_id();
                        let collect_kv = |cache: &neo_storage::persistence::StoreCache| -> Vec<(Vec<u8>, Vec<u8>)> {
                            cache
                                .find(None, SeekDirection::Forward)
                                .filter(|(k, _)| k.id != state_ns)
                                .map(|(k, v)| (k.to_array(), v.value_bytes().into_owned()))
                                .collect()
                        };
                        let kv_a = collect_kv(&cache_a);
                        let kv_b = collect_kv(&cache_b);
                        let kv_c = collect_kv(&cache_c);
                        if kv_a != kv_b || kv_a != kv_c {
                            internal_bug = Some(format!(
                                "wave3 final storage mismatch at tip {tip}: canonical={} batch_mdbx={} async_mdbx={}",
                                kv_a.len(),
                                kv_b.len(),
                                kv_c.len()
                            ));
                        } else if let Some(root) = root_a {
                            new_cov |= bitmap.record_edge(0xA80, u64::from(root.to_array()[0]), 1);
                            new_cov |= bitmap.record_edge(0xA81, kv_a.len() as u64, 1);
                        }
                    }
                }
            }
            Err(e) => {
                internal_bug = Some(format!("wave3 build_blocks: {e}"));
            }
        }
        let _ = rt.block_on(sys_a.shutdown());
        let _ = rt.block_on(sys_b.shutdown());
        let _ = rt.block_on(sys_c.shutdown());
    } else {
        internal_bug = Some("wave3 failed to open one of the 3 comparison stacks".to_string());
    }

    let mut oracle_blocks = Vec::with_capacity(raw_blocks.len());
    for (idx, txs) in raw_blocks.iter().enumerate() {
        let block_index = (idx + 1) as u32;
        let hex_txs: Vec<String> = txs.iter().map(hex::encode).collect();
        oracle_blocks.push(json!({
            "block_index": block_index,
            "timestamp": DEFAULT_TIMESTAMP_MS + u64::from(block_index) * 15_000,
            "primary_index": idx % 7,
            "txs": hex_txs,
        }));
    }

    FuzzExecOutcome {
        new_coverage: new_cov,
        internal_bug,
        oracle_req: Some(json!({
            "op": "exec_blocks",
            "hardfork": "huyao",
            "include_mpt": true,
            "mode": "single",
            "blocks": oracle_blocks,
        })),
    }
}
