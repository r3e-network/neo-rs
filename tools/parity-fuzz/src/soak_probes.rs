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

fn build_wave3_tx_matrix(
    u: &mut Unstructured<'_>,
    bitmap: &CoverageBitmap,
) -> (Vec<Vec<Vec<u8>>>, bool) {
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
                        3 => -1,                     // invalid negative amount
                        4 => 999_999_999_999_999i64, // over-balance -> FAULT/false
                        _ => i64::from(u.int_in_range(1u32..=500_000).unwrap_or(1000)),
                    };
                    let data_kind = u.int_in_range(0u8..=5).unwrap_or(0);
                    let tail_kind = u.int_in_range(0u8..=3).unwrap_or(3);
                    new_cov |= bitmap.record_edge(0xA20, u64::from(data_kind * 4 + tail_kind), 1);
                    let script =
                        build_relaxed_gas_transfer_script(from, to, amt, data_kind, tail_kind);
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

    let open_stack = |archive: bool,
                      use_mdbx: bool,
                      use_async: bool|
     -> Result<(Arc<NeoSystem>, Option<tempfile::TempDir>), String> {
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
            let s =
                NeoSystem::new_with_state_service(settings.clone(), None, None, Some(state_cfg))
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
                    if let Err(e) = sys_a
                        .persist_block_with_execution_mode(block.clone(), ExecutionMode::Canonical)
                    {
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

fn build_settings_from_schedule(sched: &[(Hardfork, u32)]) -> ProtocolSettings {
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
        settings.hardforks.insert(hf, u32::MAX);
    }
    for &(hf, h) in sched {
        settings.hardforks.insert(hf, h);
    }
    settings
}

/// Deep Probe 4 (`midchain_hardfork_and_committee_turnover`):
/// Exercises dynamic mid-chain `hardfork_schedule` (`echidna -> faun -> gorgon -> huyao`)
/// crossing a `% 21 == 0` committee refresh with pre- and post-turnover `GasToken.transfer`s,
/// verifying 4-way in-process `neo-rs` equivalence (`Canonical` vs `Auto+MDBX+batch` vs
/// `persist_ncsp_mixed_batch(fold=false)` vs `persist_ncsp_mixed_batch(fold=true)`) AND
/// emitting the exact same scheduled chain to `CS` × `GO` × `RS`.
pub(crate) fn target_midchain_hardfork_and_committee_turnover(
    u: &mut Unstructured<'_>,
    bitmap: &CoverageBitmap,
) -> FuzzExecOutcome {
    let bft = oracle_bft_account();
    let gas_hash = GasToken::contract_hash();
    let neo_hash = NeoToken::contract_hash();
    let recipient = UInt160::from_bytes(&[0x77; 20]).expect("recipient");
    let mut nonce = u.int_in_range(1u32..=50_000).unwrap_or(1);

    let faun_h = u.int_in_range(2u32..=5).unwrap_or(3);
    let gorgon_h = faun_h + u.int_in_range(1u32..=5).unwrap_or(3);
    let huyao_h = gorgon_h + u.int_in_range(1u32..=6).unwrap_or(4);
    let sched_vec = vec![
        (Hardfork::HfAspidochelone, 0),
        (Hardfork::HfBasilisk, 0),
        (Hardfork::HfCockatrice, 0),
        (Hardfork::HfDomovoi, 0),
        (Hardfork::HfEchidna, 0),
        (Hardfork::HfFaun, faun_h),
        (Hardfork::HfGorgon, gorgon_h),
        (Hardfork::HfHuyao, huyao_h),
    ];
    let sched_json = json!({
        "aspidochelone": 0,
        "basilisk": 0,
        "cockatrice": 0,
        "domovoi": 0,
        "echidna": 0,
        "faun": faun_h,
        "gorgon": gorgon_h,
        "huyao": huyao_h,
    });
    let activation_heights: std::collections::BTreeSet<u32> =
        [faun_h, gorgon_h, huyao_h].into_iter().collect();
    let settings = build_settings_from_schedule(&sched_vec);

    let total_blocks = 26u32;
    let mut raw_blocks: Vec<Vec<Vec<u8>>> = Vec::with_capacity(total_blocks as usize);
    let mut new_cov = bitmap.record_edge(0xB00, u64::from(faun_h), 1);
    new_cov |= bitmap.record_edge(0xB01, u64::from(gorgon_h), 1);
    new_cov |= bitmap.record_edge(0xB02, u64::from(huyao_h), 1);

    let mut gas_before_turn = 18u32;
    if activation_heights.contains(&gas_before_turn) {
        gas_before_turn = 19;
    }
    for h in 1..=total_blocks {
        if h == 1 {
            // Seed a plain GasToken transfer (and optional NEO transfer).
            let mut txs = vec![build_pusht_tx(
                nonce,
                100_000_000,
                300_000,
                200,
                &[(bft, WitnessScope::CALLED_BY_ENTRY)],
                &[],
                &build_transfer_script(&gas_hash, &bft, &recipient, 10_000),
            )];
            nonce = nonce.wrapping_add(1);
            if u.arbitrary::<bool>().unwrap_or(false) {
                txs.push(build_pusht_tx(
                    nonce,
                    100_000_000,
                    300_000,
                    200,
                    &[(bft, WitnessScope::CALLED_BY_ENTRY)],
                    &[],
                    &build_transfer_script(&neo_hash, &bft, &recipient, 1),
                ));
                nonce = nonce.wrapping_add(1);
            }
            raw_blocks.push(txs);
        } else if h == gas_before_turn || h == 23 || h == 26 {
            let amt = i64::from(u.int_in_range(1u32..=5_000).unwrap_or(500));
            let net_fee = i64::from(u.int_in_range(200_000u32..=900_000).unwrap_or(350_000));
            let tx = build_pusht_tx(
                nonce,
                100_000_000,
                net_fee,
                200,
                &[(bft, WitnessScope::CALLED_BY_ENTRY)],
                &[],
                &build_transfer_script(&gas_hash, &bft, &recipient, amt),
            );
            nonce = nonce.wrapping_add(1);
            raw_blocks.push(vec![tx]);
        } else {
            raw_blocks.push(Vec::new());
        }
    }

    let mut internal_bug = None;
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(e) => {
            return FuzzExecOutcome {
                new_coverage: new_cov,
                internal_bug: Some(format!("turnover runtime init: {e}")),
                oracle_req: None,
            };
        }
    };
    let _guard = rt.enter();

    let open_stack = |archive: bool,
                      use_mdbx: bool|
     -> Result<(Arc<NeoSystem>, Option<tempfile::TempDir>), String> {
        let state_cfg = StateServiceSettings {
            full_state: archive,
            path: String::new(),
            network: settings.network,
            auto_verify: false,
            max_find_result_items: 100,
            exception_policy: UnhandledExceptionPolicy::StopPlugin,
        };
        if use_mdbx {
            let dir = tempfile::tempdir().map_err(|e| format!("tempdir: {e}"))?;
            let db_path = dir.path().join("chain");
            let db_path_str = db_path.to_string_lossy().into_owned();
            let cfg = MdbxConfig::from_storage_config(StorageConfig {
                path: db_path,
                ..StorageConfig::default()
            })
            .with_max_map_size(64 * 1024 * 1024);
            let provider: Arc<dyn StoreProvider> = Arc::new(MdbxStoreProvider::new(cfg));
            let s = NeoSystem::new_with_state_service(
                settings.clone(),
                Some(provider),
                Some(db_path_str),
                Some(state_cfg),
            )
            .map_err(|e| format!("mdbx init: {e}"))?;
            Ok((s, Some(dir)))
        } else {
            let s =
                NeoSystem::new_with_state_service(settings.clone(), None, None, Some(state_cfg))
                    .map_err(|e| format!("mem init: {e}"))?;
            Ok((s, None))
        }
    };

    if let (Ok((sys_a, _)), Ok((sys_b, _tb)), Ok((sys_c, _tc)), Ok((sys_d, _td))) = (
        open_stack(true, false),
        open_stack(false, true),
        open_stack(false, true),
        open_stack(false, true),
    ) {
        let genesis_hash = sys_a.genesis_block().hash();
        match build_blocks(&raw_blocks, genesis_hash, &settings) {
            Ok(blocks) => {
                // Build NCSP mixed batch splitting empty spans at hardfork activation heights.
                let mut mixed_items: Vec<neo_system::NcspBatchItem> = Vec::new();
                let mut idx = 0usize;
                while idx < blocks.len() {
                    let h = blocks[idx].index();
                    if blocks[idx].transactions.is_empty() && !activation_heights.contains(&h) {
                        let start_idx = idx;
                        let start_h = h;
                        let mut end_hash = blocks[idx].hash();
                        idx += 1;
                        while idx < blocks.len()
                            && blocks[idx].transactions.is_empty()
                            && !activation_heights.contains(&blocks[idx].index())
                        {
                            end_hash = blocks[idx].hash();
                            idx += 1;
                        }
                        let hdrs: Vec<(Header, UInt256)> = blocks[start_idx..idx]
                            .iter()
                            .map(|b| (b.header.clone(), b.hash()))
                            .collect();
                        mixed_items.push(neo_system::NcspBatchItem::EmptySpan {
                            start_height: start_h,
                            count: (idx - start_idx) as u32,
                            end_block_hash: end_hash,
                            traceable_headers: Some(hdrs),
                        });
                    } else {
                        mixed_items.push(neo_system::NcspBatchItem::Block(Arc::new(
                            blocks[idx].clone(),
                        )));
                        idx += 1;
                    }
                }

                for block in &blocks {
                    if let Err(e) = sys_a
                        .persist_block_with_execution_mode(block.clone(), ExecutionMode::Canonical)
                    {
                        internal_bug = Some(format!("turnover sys_a block {}: {e}", block.index()));
                        break;
                    }
                }
                if internal_bug.is_none()
                    && let Err(e) = sys_b.persist_block_batch(blocks)
                {
                    internal_bug = Some(format!("turnover sys_b batch: {e}"));
                }
                if internal_bug.is_none()
                    && let Err(e) = sys_c.persist_ncsp_mixed_batch(mixed_items.clone(), false)
                {
                    internal_bug = Some(format!("turnover sys_c ncsp(fold=false): {e}"));
                }
                if internal_bug.is_none()
                    && let Err(e) = sys_d.persist_ncsp_mixed_batch(mixed_items, true)
                {
                    internal_bug = Some(format!("turnover sys_d ncsp(fold=true): {e}"));
                }
                if internal_bug.is_none() {
                    let ra = read_state_root_record(&sys_a.store_cache(), total_blocks)
                        .ok()
                        .flatten()
                        .map(|r| r.root_hash);
                    let rb = read_state_root_record(&sys_b.store_cache(), total_blocks)
                        .ok()
                        .flatten()
                        .map(|r| r.root_hash);
                    let rc = read_state_root_record(&sys_c.store_cache(), total_blocks)
                        .ok()
                        .flatten()
                        .map(|r| r.root_hash);
                    let rd = read_state_root_record(&sys_d.store_cache(), total_blocks)
                        .ok()
                        .flatten()
                        .map(|r| r.root_hash);
                    if ra.is_none() || ra != rb || ra != rc || ra != rd {
                        internal_bug = Some(format!(
                            "turnover 4-way StateRoot mismatch at {total_blocks}: canon={ra:?} batch={rb:?} ncsp_nofold={rc:?} ncsp_fold={rd:?}"
                        ));
                    } else if let Some(root) = ra {
                        new_cov |= bitmap.record_edge(0xB10, u64::from(root.to_array()[0]), 1);
                    }
                }
            }
            Err(e) => {
                internal_bug = Some(format!("turnover build_blocks: {e}"));
            }
        }
        let _ = rt.block_on(sys_a.shutdown());
        let _ = rt.block_on(sys_b.shutdown());
        let _ = rt.block_on(sys_c.shutdown());
        let _ = rt.block_on(sys_d.shutdown());
    } else {
        internal_bug = Some("turnover failed to open 4 comparison stacks".to_string());
    }

    let mut oracle_blocks = Vec::with_capacity(raw_blocks.len());
    for (idx, txs) in raw_blocks.iter().enumerate() {
        let block_index = (idx + 1) as u32;
        oracle_blocks.push(json!({
            "block_index": block_index,
            "timestamp": DEFAULT_TIMESTAMP_MS + u64::from(block_index) * 15_000,
            "primary_index": idx % 7,
            "txs": txs.iter().map(hex::encode).collect::<Vec<_>>(),
        }));
    }

    FuzzExecOutcome {
        new_coverage: new_cov,
        internal_bug,
        oracle_req: Some(json!({
            "op": "exec_blocks",
            "hardfork": "huyao",
            "hardfork_schedule": sched_json,
            "include_mpt": true,
            "mode": "single",
            "blocks": oracle_blocks,
        })),
    }
}

fn build_reentrancy_pair_deploy_txs(
    bft: &UInt160,
    nonce: &mut u32,
) -> (Vec<u8>, UInt160, Vec<u8>, UInt160) {
    // CalleeB: `checkAndStore(signer, flag, key, val)` -> CheckWitness + Local.Put + Notify.
    let mut b_code = ScriptBuilder::new();
    b_code.emit_opcode(OpCode::INITSLOT);
    b_code.emit_raw(&[0, 3]); // signer, key, val
    b_code.emit_opcode(OpCode::LDARG2);
    b_code.emit_opcode(OpCode::LDARG1);
    let _ = b_code.emit_syscall("System.Storage.Local.Put");
    b_code.emit_opcode(OpCode::LDARG0);
    let _ = b_code.emit_syscall("System.Runtime.CheckWitness");
    b_code.emit_opcode(OpCode::RET);
    let b_bytes = b_code.to_array();
    let b_nef = NefFile::new("parity-callee-b".to_string(), b_bytes);
    let mut bw = BinaryWriter::new();
    let _ = b_nef.serialize(&mut bw);
    let b_nef_bytes = bw.into_bytes();
    let b_manifest = serde_json::to_vec(&json!({
        "name": "CalleeB",
        "groups": [],
        "features": {},
        "supportedstandards": [],
        "abi": {
            "methods": [{
                "name": "checkAndStore",
                "parameters": [
                    { "name": "signer", "type": "Hash160" },
                    { "name": "key", "type": "ByteArray" },
                    { "name": "val", "type": "ByteArray" }
                ],
                "returntype": "Boolean",
                "offset": 0,
                "safe": false
            }],
            "events": []
        },
        "permissions": [{ "contract": "*", "methods": "*" }],
        "trusts": [],
        "extra": Value::Null
    }))
    .expect("b manifest");
    let b_hash = ContractState::calculate_hash(bft, b_nef.checksum, "CalleeB");

    // CallerA: `relay(target, signer, flags, key, val)` -> calls target.checkAndStore with `flags`.
    let mut a_code = ScriptBuilder::new();
    a_code.emit_opcode(OpCode::INITSLOT);
    a_code.emit_raw(&[0, 5]);
    a_code.emit_opcode(OpCode::LDARG4);
    a_code.emit_opcode(OpCode::LDARG3);
    a_code.emit_opcode(OpCode::LDARG1);
    a_code.emit_push_int(3);
    a_code.emit_opcode(OpCode::PACK);
    a_code.emit_opcode(OpCode::LDARG2); // flags
    a_code.emit_push_byte_array(b"checkAndStore");
    a_code.emit_opcode(OpCode::LDARG0); // target
    let _ = a_code.emit_syscall("System.Contract.Call");
    a_code.emit_opcode(OpCode::RET);
    let a_bytes = a_code.to_array();
    let a_nef = NefFile::new("parity-caller-a".to_string(), a_bytes);
    let mut aw = BinaryWriter::new();
    let _ = a_nef.serialize(&mut aw);
    let a_nef_bytes = aw.into_bytes();
    let a_manifest = serde_json::to_vec(&json!({
        "name": "CallerA",
        "groups": [],
        "features": {},
        "supportedstandards": [],
        "abi": {
            "methods": [{
                "name": "relay",
                "parameters": [
                    { "name": "target", "type": "Hash160" },
                    { "name": "signer", "type": "Hash160" },
                    { "name": "flags", "type": "Integer" },
                    { "name": "key", "type": "ByteArray" },
                    { "name": "val", "type": "ByteArray" }
                ],
                "returntype": "Any",
                "offset": 0,
                "safe": false
            }],
            "events": []
        },
        "permissions": [{ "contract": "*", "methods": "*" }],
        "trusts": [],
        "extra": Value::Null
    }))
    .expect("a manifest");
    let a_hash = ContractState::calculate_hash(bft, a_nef.checksum, "CallerA");

    let cm_hash = ContractManagement::contract_hash();
    let make_deploy = |manifest: &[u8], nef_b: &[u8], n: u32| -> Vec<u8> {
        let mut sb = ScriptBuilder::new();
        sb.emit_push_byte_array(manifest);
        sb.emit_push_byte_array(nef_b);
        sb.emit_push_int(2);
        sb.emit_opcode(OpCode::PACK);
        sb.emit_push_int(i64::from(CallFlags::ALL.bits()));
        sb.emit_push_byte_array(b"deploy");
        sb.emit_push_byte_array(&cm_hash.to_bytes());
        let _ = sb.emit_syscall("System.Contract.Call");
        sb.emit_opcode(OpCode::RET);
        build_pusht_tx(
            n,
            1_200_000_000,
            500_000,
            200,
            &[(*bft, WitnessScope::CALLED_BY_ENTRY)],
            &[],
            &sb.to_array(),
        )
    };
    let tx_b = make_deploy(&b_manifest, &b_nef_bytes, *nonce);
    *nonce = nonce.wrapping_add(1);
    let tx_a = make_deploy(&a_manifest, &a_nef_bytes, *nonce);
    *nonce = nonce.wrapping_add(1);
    (tx_a, a_hash, tx_b, b_hash)
}

/// Deep Probe 5 (`witness_scopes_reentrancy_and_conflicts`):
/// Exercises cross-contract `CallerA -> CalleeB` calls with varied `CallFlags`
/// (`ALL`, `STATES`, `READ_STATES`, `NONE` inside `TRY/CATCH`) and `WitnessScope`
/// (`None`, `CalledByEntry`, `Global`).
pub(crate) fn target_witness_scopes_reentrancy_and_conflicts(
    u: &mut Unstructured<'_>,
    bitmap: &CoverageBitmap,
) -> FuzzExecOutcome {
    let bft = oracle_bft_account();
    let mut nonce = u.int_in_range(1u32..=50_000).unwrap_or(1);
    let (tx_a, a_hash, tx_b, b_hash) = build_reentrancy_pair_deploy_txs(&bft, &mut nonce);

    const CALL_FLAGS_MATRIX: &[u8] = &[0x0F, 0x03, 0x01, 0x00];
    const SCOPES_MATRIX: &[WitnessScope] = &[
        WitnessScope::NONE,
        WitnessScope::CALLED_BY_ENTRY,
        WitnessScope::GLOBAL,
    ];
    let flag_sel = u
        .int_in_range(0usize..=(CALL_FLAGS_MATRIX.len() - 1))
        .unwrap_or(0);
    let scope_sel = u
        .int_in_range(0usize..=(SCOPES_MATRIX.len() - 1))
        .unwrap_or(1);
    let flags = i64::from(CALL_FLAGS_MATRIX[flag_sel]);
    let scope = SCOPES_MATRIX[scope_sel];
    let mut new_cov = bitmap.record_edge(0xC00, u64::from(CALL_FLAGS_MATRIX[flag_sel]), 1);
    new_cov |= bitmap.record_edge(0xC01, u64::from(scope.bits()), 1);

    let key = [0x61u8, u.arbitrary().unwrap_or(0x01)];
    let val = [u.arbitrary().unwrap_or(0x09); 4];
    let mut call_sb = ScriptBuilder::new();
    call_sb.emit_opcode(OpCode::TRY);
    let catch_patch = call_sb.len();
    call_sb.emit_raw(&[0, 0]);
    call_sb.emit_push_byte_array(&val);
    call_sb.emit_push_byte_array(&key);
    call_sb.emit_push_int(flags);
    call_sb.emit_push_byte_array(&bft.to_bytes());
    call_sb.emit_push_byte_array(&b_hash.to_bytes());
    call_sb.emit_push_int(5);
    call_sb.emit_opcode(OpCode::PACK);
    call_sb.emit_push_int(i64::from(CallFlags::ALL.bits()));
    call_sb.emit_push_byte_array(b"relay");
    call_sb.emit_push_byte_array(&a_hash.to_bytes());
    let _ = call_sb.emit_syscall("System.Contract.Call");
    let end_pos = call_sb.len();
    call_sb.emit_opcode(OpCode::ENDTRY);
    call_sb.emit_raw(&[3]);
    let catch_pos = call_sb.len();
    call_sb.emit_opcode(OpCode::DROP);
    call_sb.emit_push_int(-1);
    let exit_pos = call_sb.len();
    call_sb.emit_opcode(OpCode::RET);
    let mut arr = call_sb.to_array();
    arr[catch_patch] = (catch_pos - (catch_patch - 1)) as u8;
    arr[end_pos + 1] = (exit_pos - end_pos) as u8;

    let tx_call = build_pusht_tx(nonce, 300_000_000, 300_000, 200, &[(bft, scope)], &[], &arr);
    nonce = nonce.wrapping_add(1);

    let mut b2_txs = vec![tx_call];
    if u.arbitrary::<bool>().unwrap_or(false) {
        let mut s2 = ScriptBuilder::new();
        s2.emit_push_byte_array(&[0x62]);
        s2.emit_push_byte_array(&bft.to_bytes());
        s2.emit_push_int(2);
        s2.emit_opcode(OpCode::PACK);
        let _ = s2.emit_syscall("System.Runtime.CheckWitness");
        s2.emit_opcode(OpCode::RET);
        b2_txs.push(build_pusht_tx(
            nonce,
            100_000_000,
            200_000,
            200,
            &[(bft, WitnessScope::CALLED_BY_ENTRY)],
            &[],
            &s2.to_array(),
        ));
    }

    FuzzExecOutcome {
        new_coverage: new_cov,
        internal_bug: None,
        oracle_req: Some(json!({
            "op": "exec_blocks",
            "hardfork": "huyao",
            "include_mpt": true,
            "mode": "single",
            "blocks": [
                {
                    "block_index": 1u32,
                    "timestamp": DEFAULT_TIMESTAMP_MS + 15_000,
                    "primary_index": 0,
                    "txs": [hex::encode(tx_b), hex::encode(tx_a)],
                },
                {
                    "block_index": 2u32,
                    "timestamp": DEFAULT_TIMESTAMP_MS + 30_000,
                    "primary_index": 1,
                    "txs": b2_txs.iter().map(hex::encode).collect::<Vec<_>>(),
                }
            ],
        })),
    }
}

/// Deep Probe 6 (`plugins_indexer_and_session_rpc`):
/// Alternates between session-iterator RPC (`invokefunction` -> `traverseiterator` ->
/// `terminatesession`) and multi-block `GAS`/`NEO` transfers queried through `rpc_batch`.
pub(crate) fn target_plugins_indexer_and_session_rpc(
    u: &mut Unstructured<'_>,
    bitmap: &CoverageBitmap,
) -> FuzzExecOutcome {
    let bft = oracle_bft_account();
    let gas_hash = GasToken::contract_hash();
    let recipient = UInt160::from_bytes(&[0xD1; 20]).expect("recipient");
    let sub = u.int_in_range(0u8..=1).unwrap_or(0);
    let mut new_cov = bitmap.record_edge(0xD00, u64::from(sub), 1);

    if sub == 0 {
        // Session iterator flow: invoke `ContractManagement.getContractHashes` (returns iterator)
        // -> traverseiterator via `$SESSION:0` & `$ITER:0` -> terminatesession.
        let cm_display = ContractManagement::contract_hash().to_string();
        let count = u.int_in_range(1usize..=8).unwrap_or(4);
        new_cov |= bitmap.record_edge(0xD01, count as u64, 1);
        FuzzExecOutcome {
            new_coverage: new_cov,
            internal_bug: None,
            oracle_req: Some(json!({
                "op": "rpc_batch",
                "hardfork": "huyao",
                "blocks": [],
                "calls": [
                    { "method": "invokefunction", "params": [cm_display, "getContractHashes", []] },
                    { "method": "traverseiterator", "params": ["$SESSION:0", "$ITER:0", count] },
                    { "method": "terminatesession", "params": ["$SESSION:0"] },
                ],
            })),
        }
    } else {
        // Multi-block GAS transfer + rpc_batch `getblockcount` / `getbestblockhash` / `getblockheader`.
        let nonce = u.int_in_range(1u32..=50_000).unwrap_or(1);
        let amt = i64::from(u.int_in_range(0u32..=50_000).unwrap_or(1_000));
        let tx = build_pusht_tx(
            nonce,
            100_000_000,
            250_000,
            200,
            &[(bft, WitnessScope::CALLED_BY_ENTRY)],
            &[],
            &build_transfer_script(&gas_hash, &bft, &recipient, amt),
        );
        FuzzExecOutcome {
            new_coverage: new_cov,
            internal_bug: None,
            oracle_req: Some(json!({
                "op": "rpc_batch",
                "hardfork": "huyao",
                "blocks": [{
                    "block_index": 1u32,
                    "timestamp": DEFAULT_TIMESTAMP_MS + 15_000,
                    "primary_index": 0,
                    "txs": [hex::encode(tx)],
                }],
                "calls": [
                    { "method": "getblockcount", "params": [] },
                    { "method": "getbestblockhash", "params": [] },
                    { "method": "getblockheader", "params": [1, 1] },
                    { "method": "getnativecontracts", "params": [] },
                ],
            })),
        }
    }
}

fn build_contract_call_script(
    contract: &UInt160,
    method: &str,
    push_args: impl FnOnce(&mut ScriptBuilder),
    arg_count: i64,
) -> Vec<u8> {
    let mut sb = ScriptBuilder::new();
    push_args(&mut sb);
    sb.emit_push_int(arg_count);
    sb.emit_opcode(OpCode::PACK);
    sb.emit_push_int(i64::from(CallFlags::ALL.bits()));
    sb.emit_push_byte_array(method.as_bytes());
    sb.emit_push_byte_array(&contract.to_bytes());
    let _ = sb.emit_syscall("System.Contract.Call");
    sb.emit_opcode(OpCode::RET);
    sb.to_array()
}

/// Deep Probe 7 (`block_stm_high_contention_and_policy`):
/// Constructs blocks with `14..=20` transactions across multiple disjoint DAG
/// components (`>= 12` dynamic contract/policy/callback calls) so
/// `BlockStmTransactionLoop` genuinely activates parallel Rayon `MvMemory`
/// speculation and `prewarm_block_snapshot`. Cross-checks `Canonical` +
/// `MemoryStore` against `Auto` + `Block-STM` + `MdbxStore` on `StateRoot`,
/// full KV storage, AND per-block `ApplicationExecuted` receipts (`vm_state`,
/// `gas_consumed`, `notifications.len()`), while emitting `exec_blocks` to
/// `C# v3.11.3` × `NeoGo v0.124.0` × `neo-rs`.
pub(crate) fn target_block_stm_high_contention_and_policy(
    u: &mut Unstructured<'_>,
    bitmap: &CoverageBitmap,
) -> FuzzExecOutcome {
    let bft = oracle_bft_account();
    let comm = crate::targets::oracle_committee_account();
    let gas_hash = GasToken::contract_hash();
    let neo_hash = NeoToken::contract_hash();
    let policy_hash = neo_execution::PolicyContract::new().hash();
    let users = [
        UInt160::from_bytes(&[0xE1; 20]).expect("u0"),
        UInt160::from_bytes(&[0xE2; 20]).expect("u1"),
        UInt160::from_bytes(&[0xE3; 20]).expect("u2"),
        UInt160::from_bytes(&[0xE4; 20]).expect("u3"),
    ];
    let mut nonce = u.int_in_range(1u32..=100_000).unwrap_or(1);
    let mut new_cov = false;

    // Block 1: deploy Wave3Receiver + FuzzProbe and fund u0..u3 with GAS and u0/u1 with NEO.
    let (dep_recv, recv_hash) = build_wave3_receiver_deploy_tx(&bft, nonce);
    nonce = nonce.wrapping_add(1);
    let (dep_probe, probe_hash) = crate::targets::build_probe_contract_deploy_tx(&bft, nonce);
    nonce = nonce.wrapping_add(1);
    let mut b1 = vec![dep_recv, dep_probe];
    for acct in &users {
        b1.push(build_pusht_tx(
            nonce,
            100_000_000,
            300_000,
            200,
            &[(bft, WitnessScope::CALLED_BY_ENTRY)],
            &[],
            &build_transfer_script(&gas_hash, &bft, acct, 20_000_000_000),
        ));
        nonce = nonce.wrapping_add(1);
    }
    for acct in &users[..2] {
        b1.push(build_pusht_tx(
            nonce,
            100_000_000,
            300_000,
            200,
            &[(bft, WitnessScope::CALLED_BY_ENTRY)],
            &[],
            &build_transfer_script(&neo_hash, &bft, acct, 20),
        ));
        nonce = nonce.wrapping_add(1);
    }

    let mut raw_blocks = vec![b1];
    let n_heavy_blocks = u.int_in_range(2usize..=3).unwrap_or(2);
    for b_i in 0..n_heavy_blocks {
        let mut txs = Vec::with_capacity(18);
        // 12 dynamic non-fast contract calls across distinct accounts/keys to force Block-STM wakeup.
        for j in 0..12usize {
            let sender = users[j % users.len()];
            let kind = u.int_in_range(0u8..=4).unwrap_or(0);
            new_cov |= bitmap.record_edge(0xE00 + b_i as u64, u64::from(kind), 1);
            let tx = match kind {
                0 => {
                    let k = [0x90, u.int_in_range(0u8..=3).unwrap_or(j as u8 % 4)];
                    let dk = [0x90, u.int_in_range(0u8..=3).unwrap_or((j + 1) as u8 % 4)];
                    let v = [u.arbitrary::<u8>().unwrap_or(0x33); 4];
                    let script = build_contract_call_script(
                        &probe_hash,
                        "mutate",
                        |sb| {
                            sb.emit_push_byte_array(&dk);
                            sb.emit_push_byte_array(&v);
                            sb.emit_push_byte_array(&k);
                        },
                        3,
                    );
                    build_pusht_tx(
                        nonce,
                        200_000_000,
                        300_000,
                        200,
                        &[(sender, WitnessScope::CALLED_BY_ENTRY)],
                        &[],
                        &script,
                    )
                }
                1 => {
                    let k = [0xA0, u.int_in_range(0u8..=3).unwrap_or(j as u8 % 4)];
                    let v = [u.arbitrary::<u8>().unwrap_or(0x55); 3];
                    let script = build_contract_call_script(
                        &recv_hash,
                        "putGet",
                        |sb| {
                            sb.emit_push_byte_array(&v);
                            sb.emit_push_byte_array(&k);
                        },
                        2,
                    );
                    build_pusht_tx(
                        nonce,
                        200_000_000,
                        300_000,
                        200,
                        &[(sender, WitnessScope::CALLED_BY_ENTRY)],
                        &[],
                        &script,
                    )
                }
                2 => {
                    let k = [0xB0, u.int_in_range(0u8..=3).unwrap_or(0)];
                    let v = [u.arbitrary::<u8>().unwrap_or(0x66); 4];
                    let life = i64::from(u.int_in_range(1u8..=2).unwrap_or(1));
                    let script = build_contract_call_script(
                        &recv_hash,
                        "tempPut",
                        |sb| {
                            sb.emit_push_int(life);
                            sb.emit_push_byte_array(&v);
                            sb.emit_push_byte_array(&k);
                        },
                        3,
                    );
                    build_pusht_tx(
                        nonce,
                        200_000_000,
                        300_000,
                        200,
                        &[(sender, WitnessScope::CALLED_BY_ENTRY)],
                        &[],
                        &script,
                    )
                }
                3 => {
                    // Transfer GAS into Wave3Receiver triggering onNEP17Payment.
                    let script = build_transfer_script(&gas_hash, &sender, &recv_hash, 500);
                    build_pusht_tx(
                        nonce,
                        200_000_000,
                        300_000,
                        200,
                        &[(sender, WitnessScope::CALLED_BY_ENTRY)],
                        &[],
                        &script,
                    )
                }
                _ => {
                    // TRY/CATCH around putGet or intentional fault.
                    let mut sb = ScriptBuilder::new();
                    sb.emit_opcode(OpCode::TRY);
                    let catch_patch = sb.len();
                    sb.emit_raw(&[0, 0]);
                    sb.emit_push_byte_array(&[0x77, j as u8]);
                    sb.emit_push_byte_array(&[0xC0, (j % 3) as u8]);
                    sb.emit_push_int(2);
                    sb.emit_opcode(OpCode::PACK);
                    sb.emit_push_int(i64::from(CallFlags::ALL.bits()));
                    sb.emit_push_byte_array(b"putGet");
                    sb.emit_push_byte_array(&recv_hash.to_bytes());
                    let _ = sb.emit_syscall("System.Contract.Call");
                    if u.arbitrary::<bool>().unwrap_or(false) {
                        sb.emit_push_byte_array(b"abort");
                        sb.emit_opcode(OpCode::THROW);
                    }
                    let end_pos = sb.len();
                    sb.emit_opcode(OpCode::ENDTRY);
                    sb.emit_raw(&[3]);
                    let catch_pos = sb.len();
                    sb.emit_opcode(OpCode::DROP);
                    sb.emit_push_int(-1);
                    let exit_pos = sb.len();
                    sb.emit_opcode(OpCode::RET);
                    let mut arr = sb.to_array();
                    arr[catch_patch] = (catch_pos - (catch_patch - 1)) as u8;
                    arr[end_pos + 1] = (exit_pos - end_pos) as u8;
                    build_pusht_tx(
                        nonce,
                        200_000_000,
                        300_000,
                        200,
                        &[(sender, WitnessScope::CALLED_BY_ENTRY)],
                        &[],
                        &arr,
                    )
                }
            };
            nonce = nonce.wrapping_add(1);
            txs.push(tx);
        }

        // Mid-block PolicyContract mutation signed by 4-of-7 committee account!
        let pol_kind = u.int_in_range(0u8..=3).unwrap_or(0);
        new_cov |= bitmap.record_edge(0xE20, u64::from(pol_kind), 1);
        let pol_script = match pol_kind {
            0 => {
                // Under Faun/Huyao, execFeeFactor is pico-scaled (1..=100 * 10_000).
                let factor = i64::from(u.int_in_range(20u32..=60).unwrap_or(30)) * 10_000;
                build_contract_call_script(
                    &policy_hash,
                    "setExecFeeFactor",
                    |sb| {
                        sb.emit_push_int(factor);
                    },
                    1,
                )
            }
            1 => {
                let price = i64::from(u.int_in_range(50_000u32..=150_000).unwrap_or(100_000));
                build_contract_call_script(
                    &policy_hash,
                    "setStoragePrice",
                    |sb| {
                        sb.emit_push_int(price);
                    },
                    1,
                )
            }
            2 => build_contract_call_script(
                &policy_hash,
                if b_i == 0 {
                    "blockAccount"
                } else {
                    "unblockAccount"
                },
                |sb| {
                    sb.emit_push_byte_array(&users[2].to_bytes());
                },
                1,
            ),
            _ => build_contract_call_script(
                &policy_hash,
                "setWhitelistFeeContract",
                |sb| {
                    sb.emit_push_int(50_000);
                    sb.emit_push_int(2);
                    sb.emit_push_byte_array(b"putGet");
                    sb.emit_push_byte_array(&recv_hash.to_bytes());
                },
                4,
            ),
        };
        let insert_at = u.int_in_range(2usize..=(txs.len() - 2)).unwrap_or(6);
        txs.insert(
            insert_at,
            build_pusht_tx(
                nonce,
                300_000_000,
                400_000,
                200,
                &[
                    (bft, WitnessScope::CALLED_BY_ENTRY),
                    (comm, WitnessScope::GLOBAL),
                ],
                &[],
                &pol_script,
            ),
        );
        nonce = nonce.wrapping_add(1);

        // Plain GAS / NEO transfers interleaved with policy mutation (touching u2 before & after!).
        for acct_idx in [2usize, 0, 1] {
            let from = users[acct_idx];
            let to = users[(acct_idx + 1) % users.len()];
            let asset = if acct_idx == 0 && u.arbitrary::<bool>().unwrap_or(false) {
                &neo_hash
            } else {
                &gas_hash
            };
            let amt = if asset == &neo_hash { 1 } else { 10_000 };
            let tx = build_pusht_tx(
                nonce,
                150_000_000,
                300_000,
                200,
                &[(from, WitnessScope::CALLED_BY_ENTRY)],
                &[],
                &build_transfer_script(asset, &from, &to, amt),
            );
            nonce = nonce.wrapping_add(1);
            txs.push(tx);
        }

        raw_blocks.push(txs);
    }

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
                internal_bug: Some(format!("stm runtime init: {e}")),
                oracle_req: None,
            };
        }
    };
    let _guard = rt.enter();

    let open_stack =
        |use_mdbx: bool| -> Result<(Arc<NeoSystem>, Option<tempfile::TempDir>), String> {
            let state_cfg = StateServiceSettings {
                full_state: !use_mdbx,
                path: String::new(),
                network: settings.network,
                auto_verify: false,
                max_find_result_items: 100,
                exception_policy: UnhandledExceptionPolicy::StopPlugin,
            };
            if use_mdbx {
                let dir = tempfile::tempdir().map_err(|e| format!("tempdir: {e}"))?;
                let db_path = dir.path().join("chain");
                let db_path_str = db_path.to_string_lossy().into_owned();
                let cfg = MdbxConfig::from_storage_config(StorageConfig {
                    path: db_path,
                    ..StorageConfig::default()
                })
                .with_max_map_size(64 * 1024 * 1024);
                let provider: Arc<dyn StoreProvider> = Arc::new(MdbxStoreProvider::new(cfg));
                let s = NeoSystem::new_with_state_service(
                    settings.clone(),
                    Some(provider),
                    Some(db_path_str),
                    Some(state_cfg),
                )
                .map_err(|e| format!("stm mdbx init: {e}"))?;
                Ok((s, Some(dir)))
            } else {
                let s = NeoSystem::new_with_state_service(
                    settings.clone(),
                    None,
                    None,
                    Some(state_cfg),
                )
                .map_err(|e| format!("stm mem init: {e}"))?;
                Ok((s, None))
            }
        };

    if let (Ok((sys_a, _)), Ok((sys_b, _tmp_b))) = (open_stack(false), open_stack(true)) {
        sys_b.set_block_stm_execution(true);
        let genesis_hash = sys_a.genesis_block().hash();
        match build_blocks(&raw_blocks, genesis_hash, &settings) {
            Ok(blocks) => {
                let tip = blocks.len() as u32;
                for block in &blocks {
                    let h = block.index();
                    let ra = sys_a.persist_block_with_receipts_and_execution_mode(
                        block.clone(),
                        ExecutionMode::Canonical,
                    );
                    let rb = sys_b.persist_block_with_receipts(block.clone());
                    match (ra, rb) {
                        (Ok(ea), Ok(eb)) => {
                            if ea.len() != eb.len() {
                                internal_bug = Some(format!(
                                    "stm block {h} receipt count mismatch: canon={} stm={}",
                                    ea.len(),
                                    eb.len()
                                ));
                                break;
                            }
                            for (ri, (a, b)) in ea.iter().zip(eb.iter()).enumerate() {
                                if a.vm_state != b.vm_state
                                    || a.gas_consumed != b.gas_consumed
                                    || a.notifications.len() != b.notifications.len()
                                {
                                    internal_bug = Some(format!(
                                        "stm block {h} receipt[{ri}] mismatch: canon=({:?}, gas={}, notif={}) stm=({:?}, gas={}, notif={})",
                                        a.vm_state,
                                        a.gas_consumed,
                                        a.notifications.len(),
                                        b.vm_state,
                                        b.gas_consumed,
                                        b.notifications.len()
                                    ));
                                    break;
                                }
                            }
                            if internal_bug.is_some() {
                                break;
                            }
                        }
                        (Err(e), _) => {
                            internal_bug = Some(format!("stm canon block {h}: {e}"));
                            break;
                        }
                        (_, Err(e)) => {
                            internal_bug = Some(format!("stm parallel block {h}: {e}"));
                            break;
                        }
                    }
                }
                if internal_bug.is_none() {
                    let ps = sys_b.execution_stats().parallel_snapshot();
                    new_cov |= bitmap.record_edge(0xE40, ps.speculative_blocks, 1);
                    new_cov |= bitmap.record_edge(0xE41, ps.conflicts, 1);
                    new_cov |= bitmap.record_edge(0xE42, ps.reexecutions, 1);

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
                            "stm StateRoot mismatch at tip {tip}: canon={root_a:?} stm={root_b:?}"
                        ));
                    } else {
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
                                "stm final storage mismatch at tip {tip}: canon={} stm={}",
                                kv_a.len(),
                                kv_b.len()
                            ));
                        }
                    }
                }
            }
            Err(e) => {
                internal_bug = Some(format!("stm build_blocks: {e}"));
            }
        }
        let _ = rt.block_on(sys_a.shutdown());
        let _ = rt.block_on(sys_b.shutdown());
    } else {
        internal_bug = Some("stm failed to open comparison stacks".to_string());
    }

    let mut oracle_blocks = Vec::with_capacity(raw_blocks.len());
    for (idx, txs) in raw_blocks.iter().enumerate() {
        let block_index = (idx + 1) as u32;
        oracle_blocks.push(json!({
            "block_index": block_index,
            "timestamp": DEFAULT_TIMESTAMP_MS + u64::from(block_index) * 15_000,
            "primary_index": idx % 7,
            "txs": txs.iter().map(hex::encode).collect::<Vec<_>>(),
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

/// Deep Probe 8 (`governance_election_and_fastpath_turnover`):
/// Exercises `NeoToken.registerCandidate`, `vote`, `setGasPerBlock`, `unclaimedGas`,
/// and `Huyao` `PolicyContract.blockAccount` (redirecting blocked voter unclaimed GAS
/// to `Treasury`) across dynamic hardfork activations (`faun -> gorgon -> huyao`)
/// and a `% 21 == 0` committee turnover boundary combined with `EmptySpan` +
/// `SimpleTxFastState` 4-way in-process checks and 3-way external verification.
pub(crate) fn target_governance_election_and_fastpath_turnover(
    u: &mut Unstructured<'_>,
    bitmap: &CoverageBitmap,
) -> FuzzExecOutcome {
    let bft = oracle_bft_account();
    let comm = crate::targets::oracle_committee_account();
    let gas_hash = GasToken::contract_hash();
    let neo_hash = NeoToken::contract_hash();
    let policy_hash = neo_execution::PolicyContract::new().hash();

    let (pub_c1, _, acct_c1) = crate::targets::account_from_priv(&[0x41u8; 32]);
    let (_, _, voter) = crate::targets::account_from_priv(&[0x42u8; 32]);
    let recipient = UInt160::from_bytes(&[0x43; 20]).expect("recipient");
    let mut nonce = u.int_in_range(1u32..=50_000).unwrap_or(1);

    let sched_vec = vec![
        (Hardfork::HfAspidochelone, 0),
        (Hardfork::HfBasilisk, 0),
        (Hardfork::HfCockatrice, 0),
        (Hardfork::HfDomovoi, 0),
        (Hardfork::HfEchidna, 0),
        (Hardfork::HfFaun, 2),
        (Hardfork::HfGorgon, 4),
        (Hardfork::HfHuyao, 6),
    ];
    let sched_json = json!({
        "aspidochelone": 0,
        "basilisk": 0,
        "cockatrice": 0,
        "domovoi": 0,
        "echidna": 0,
        "faun": 2,
        "gorgon": 4,
        "huyao": 6,
    });
    let activation_heights: std::collections::BTreeSet<u32> = [2, 4, 6].into_iter().collect();
    let settings = build_settings_from_schedule(&sched_vec);

    let block_voter = u.arbitrary::<bool>().unwrap_or(true);
    let change_gas_per_block = u.arbitrary::<bool>().unwrap_or(true);
    let new_gpb = i64::from(u.int_in_range(3u32..=8).unwrap_or(6)) * 1_0000_0000;
    let mut new_cov = bitmap.record_edge(0xF00, u64::from(block_voter), 1);
    new_cov |= bitmap.record_edge(0xF01, u64::from(change_gas_per_block), 1);

    let total_blocks = 24u32;
    let mut raw_blocks: Vec<Vec<Vec<u8>>> = Vec::with_capacity(total_blocks as usize);
    for h in 1..=total_blocks {
        match h {
            1 => {
                let mut txs = vec![
                    build_pusht_tx(
                        nonce,
                        100_000_000,
                        300_000,
                        200,
                        &[(bft, WitnessScope::CALLED_BY_ENTRY)],
                        &[],
                        &build_transfer_script(&gas_hash, &bft, &acct_c1, 200_000_000_000),
                    ),
                    build_pusht_tx(
                        nonce.wrapping_add(1),
                        100_000_000,
                        300_000,
                        200,
                        &[(bft, WitnessScope::CALLED_BY_ENTRY)],
                        &[],
                        &build_transfer_script(&gas_hash, &bft, &voter, 50_000_000_000),
                    ),
                    build_pusht_tx(
                        nonce.wrapping_add(2),
                        100_000_000,
                        300_000,
                        200,
                        &[(bft, WitnessScope::CALLED_BY_ENTRY)],
                        &[],
                        &build_transfer_script(&neo_hash, &bft, &voter, 250),
                    ),
                ];
                nonce = nonce.wrapping_add(3);
                if change_gas_per_block {
                    let s = build_contract_call_script(
                        &neo_hash,
                        "setGasPerBlock",
                        |sb| {
                            sb.emit_push_int(new_gpb);
                        },
                        1,
                    );
                    txs.push(build_pusht_tx(
                        nonce,
                        200_000_000,
                        300_000,
                        200,
                        &[
                            (bft, WitnessScope::CALLED_BY_ENTRY),
                            (comm, WitnessScope::GLOBAL),
                        ],
                        &[],
                        &s,
                    ));
                    nonce = nonce.wrapping_add(1);
                }
                raw_blocks.push(txs);
            }
            3 => {
                // Register candidate & cast vote (post-Echidna CandidateStateChanged event).
                let reg_s = build_contract_call_script(
                    &neo_hash,
                    "registerCandidate",
                    |sb| {
                        sb.emit_push_byte_array(&pub_c1);
                    },
                    1,
                );
                let vote_s = build_contract_call_script(
                    &neo_hash,
                    "vote",
                    |sb| {
                        sb.emit_push_byte_array(&pub_c1);
                        sb.emit_push_byte_array(&voter.to_bytes());
                    },
                    2,
                );
                let txs = vec![
                    build_pusht_tx(
                        nonce,
                        150_000_000_000,
                        300_000,
                        200,
                        &[(acct_c1, WitnessScope::CALLED_BY_ENTRY)],
                        &[],
                        &reg_s,
                    ),
                    build_pusht_tx(
                        nonce.wrapping_add(1),
                        200_000_000,
                        300_000,
                        200,
                        &[(voter, WitnessScope::CALLED_BY_ENTRY)],
                        &[],
                        &vote_s,
                    ),
                ];
                nonce = nonce.wrapping_add(2);
                raw_blocks.push(txs);
            }
            7 => {
                // Post-Huyao: blockAccount(voter) redirects accrued unclaimed GAS to Treasury!
                let mut txs = Vec::new();
                if block_voter {
                    let s = build_contract_call_script(
                        &policy_hash,
                        "blockAccount",
                        |sb| {
                            sb.emit_push_byte_array(&voter.to_bytes());
                        },
                        1,
                    );
                    txs.push(build_pusht_tx(
                        nonce,
                        200_000_000,
                        300_000,
                        200,
                        &[
                            (bft, WitnessScope::CALLED_BY_ENTRY),
                            (comm, WitnessScope::GLOBAL),
                        ],
                        &[],
                        &s,
                    ));
                    nonce = nonce.wrapping_add(1);
                } else {
                    let s = build_contract_call_script(
                        &neo_hash,
                        "unclaimedGas",
                        |sb| {
                            sb.emit_push_int(i64::from(h));
                            sb.emit_push_byte_array(&voter.to_bytes());
                        },
                        2,
                    );
                    txs.push(build_pusht_tx(
                        nonce,
                        200_000_000,
                        300_000,
                        200,
                        &[(voter, WitnessScope::CALLED_BY_ENTRY)],
                        &[],
                        &s,
                    ));
                    nonce = nonce.wrapping_add(1);
                }
                raw_blocks.push(txs);
            }
            15 | 23 => {
                // Pure SimpleTxFastState GasToken transfer before & after % 21 committee refresh.
                let amt = i64::from(u.int_in_range(1u32..=10_000).unwrap_or(777));
                let tx = build_pusht_tx(
                    nonce,
                    100_000_000,
                    250_000,
                    200,
                    &[(bft, WitnessScope::CALLED_BY_ENTRY)],
                    &[],
                    &build_transfer_script(&gas_hash, &bft, &recipient, amt),
                );
                nonce = nonce.wrapping_add(1);
                raw_blocks.push(vec![tx]);
            }
            _ => raw_blocks.push(Vec::new()),
        }
    }

    let mut internal_bug = None;
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(e) => {
            return FuzzExecOutcome {
                new_coverage: new_cov,
                internal_bug: Some(format!("gov runtime init: {e}")),
                oracle_req: None,
            };
        }
    };
    let _guard = rt.enter();

    let open_stack = |archive: bool,
                      use_mdbx: bool|
     -> Result<(Arc<NeoSystem>, Option<tempfile::TempDir>), String> {
        let state_cfg = StateServiceSettings {
            full_state: archive,
            path: String::new(),
            network: settings.network,
            auto_verify: false,
            max_find_result_items: 100,
            exception_policy: UnhandledExceptionPolicy::StopPlugin,
        };
        if use_mdbx {
            let dir = tempfile::tempdir().map_err(|e| format!("tempdir: {e}"))?;
            let db_path = dir.path().join("chain");
            let db_path_str = db_path.to_string_lossy().into_owned();
            let cfg = MdbxConfig::from_storage_config(StorageConfig {
                path: db_path,
                ..StorageConfig::default()
            })
            .with_max_map_size(64 * 1024 * 1024);
            let provider: Arc<dyn StoreProvider> = Arc::new(MdbxStoreProvider::new(cfg));
            let s = NeoSystem::new_with_state_service(
                settings.clone(),
                Some(provider),
                Some(db_path_str),
                Some(state_cfg),
            )
            .map_err(|e| format!("gov mdbx init: {e}"))?;
            Ok((s, Some(dir)))
        } else {
            let s =
                NeoSystem::new_with_state_service(settings.clone(), None, None, Some(state_cfg))
                    .map_err(|e| format!("gov mem init: {e}"))?;
            Ok((s, None))
        }
    };

    if let (Ok((sys_a, _)), Ok((sys_b, _tb)), Ok((sys_c, _tc))) = (
        open_stack(true, false),
        open_stack(false, true),
        open_stack(false, true),
    ) {
        let genesis_hash = sys_a.genesis_block().hash();
        match build_blocks(&raw_blocks, genesis_hash, &settings) {
            Ok(blocks) => {
                let mut mixed_items = Vec::new();
                let mut idx = 0usize;
                while idx < blocks.len() {
                    let h = blocks[idx].index();
                    if blocks[idx].transactions.is_empty() && !activation_heights.contains(&h) {
                        let start_idx = idx;
                        let start_h = h;
                        let mut end_hash = blocks[idx].hash();
                        idx += 1;
                        while idx < blocks.len()
                            && blocks[idx].transactions.is_empty()
                            && !activation_heights.contains(&blocks[idx].index())
                        {
                            end_hash = blocks[idx].hash();
                            idx += 1;
                        }
                        let hdrs: Vec<(Header, UInt256)> = blocks[start_idx..idx]
                            .iter()
                            .map(|b| (b.header.clone(), b.hash()))
                            .collect();
                        mixed_items.push(neo_system::NcspBatchItem::EmptySpan {
                            start_height: start_h,
                            count: (idx - start_idx) as u32,
                            end_block_hash: end_hash,
                            traceable_headers: Some(hdrs),
                        });
                    } else {
                        mixed_items.push(neo_system::NcspBatchItem::Block(Arc::new(
                            blocks[idx].clone(),
                        )));
                        idx += 1;
                    }
                }
                for block in &blocks {
                    if let Err(e) = sys_a
                        .persist_block_with_execution_mode(block.clone(), ExecutionMode::Canonical)
                    {
                        internal_bug = Some(format!("gov sys_a block {}: {e}", block.index()));
                        break;
                    }
                }
                if internal_bug.is_none()
                    && let Err(e) = sys_b.persist_block_batch(blocks)
                {
                    internal_bug = Some(format!("gov sys_b batch: {e}"));
                }
                if internal_bug.is_none()
                    && let Err(e) = sys_c.persist_ncsp_mixed_batch(mixed_items, true)
                {
                    internal_bug = Some(format!("gov sys_c ncsp(fold=true): {e}"));
                }
                if internal_bug.is_none() {
                    let ra = read_state_root_record(&sys_a.store_cache(), total_blocks)
                        .ok()
                        .flatten()
                        .map(|r| r.root_hash);
                    let rb = read_state_root_record(&sys_b.store_cache(), total_blocks)
                        .ok()
                        .flatten()
                        .map(|r| r.root_hash);
                    let rc = read_state_root_record(&sys_c.store_cache(), total_blocks)
                        .ok()
                        .flatten()
                        .map(|r| r.root_hash);
                    if ra.is_none() || ra != rb || ra != rc {
                        internal_bug = Some(format!(
                            "gov 3-way StateRoot mismatch at {total_blocks}: canon={ra:?} batch={rb:?} ncsp={rc:?}"
                        ));
                    } else if let Some(root) = ra {
                        new_cov |= bitmap.record_edge(0xF10, u64::from(root.to_array()[0]), 1);
                    }
                }
            }
            Err(e) => {
                internal_bug = Some(format!("gov build_blocks: {e}"));
            }
        }
        let _ = rt.block_on(sys_a.shutdown());
        let _ = rt.block_on(sys_b.shutdown());
        let _ = rt.block_on(sys_c.shutdown());
    } else {
        internal_bug = Some("gov failed to open 3 comparison stacks".to_string());
    }

    let mut oracle_blocks = Vec::with_capacity(raw_blocks.len());
    for (idx, txs) in raw_blocks.iter().enumerate() {
        let block_index = (idx + 1) as u32;
        oracle_blocks.push(json!({
            "block_index": block_index,
            "timestamp": DEFAULT_TIMESTAMP_MS + u64::from(block_index) * 15_000,
            "primary_index": idx % 7,
            "txs": txs.iter().map(hex::encode).collect::<Vec<_>>(),
        }));
    }

    FuzzExecOutcome {
        new_coverage: new_cov,
        internal_bug,
        oracle_req: Some(json!({
            "op": "exec_blocks",
            "hardfork": "huyao",
            "hardfork_schedule": sched_json,
            "include_mpt": true,
            "mode": "single",
            "blocks": oracle_blocks,
        })),
    }
}

fn build_callback_vault_deploy_tx(bft: &UInt160, nonce: u32) -> (Vec<u8>, UInt160) {
    let gas_hash = GasToken::contract_hash();
    // `onNEP17Payment(from, amount, data)`:
    // - writes amount to key 0x31
    // - if data == 1 (Integer), calls GasToken.transfer(self, from, amount/2, 0) (reentrant callback!)
    // - if data == 2 (Integer), THROWs (rollback inside TRY/CATCH or outer fault!)
    // - checks CheckWitness(from) and writes boolean result to key 0x32
    let mut code = ScriptBuilder::new();
    code.emit_opcode(OpCode::INITSLOT);
    code.emit_raw(&[0, 3]); // from, amount, data
    code.emit_opcode(OpCode::LDARG1);
    code.emit_push_byte_array(&[0x31]);
    let _ = code.emit_syscall("System.Storage.Local.Put");
    code.emit_opcode(OpCode::LDARG0);
    let _ = code.emit_syscall("System.Runtime.CheckWitness");
    code.emit_push_byte_array(&[0x32]);
    let _ = code.emit_syscall("System.Storage.Local.Put");
    // if data == 2 -> THROW
    code.emit_opcode(OpCode::LDARG2);
    code.emit_push_int(2);
    code.emit_opcode(OpCode::NUMEQUAL);
    let jmp_not_throw = code.len();
    code.emit_opcode(OpCode::JMPIFNOT);
    code.emit_raw(&[0]);
    code.emit_push_byte_array(b"cb_throw");
    code.emit_opcode(OpCode::THROW);
    let after_throw = code.len();
    // if data == 1 -> GasToken.transfer(ExecutingScriptHash, from, amount / 2, 0)
    code.emit_opcode(OpCode::LDARG2);
    code.emit_push_int(1);
    code.emit_opcode(OpCode::NUMEQUAL);
    let jmp_ret = code.len();
    code.emit_opcode(OpCode::JMPIFNOT);
    code.emit_raw(&[0]);
    code.emit_push_int(0);
    code.emit_opcode(OpCode::LDARG1);
    code.emit_push_int(2);
    code.emit_opcode(OpCode::DIV);
    code.emit_opcode(OpCode::LDARG0);
    let _ = code.emit_syscall("System.Runtime.GetExecutingScriptHash");
    code.emit_push_int(4);
    code.emit_opcode(OpCode::PACK);
    code.emit_push_int(i64::from(CallFlags::ALL.bits()));
    code.emit_push_byte_array(b"transfer");
    code.emit_push_byte_array(&gas_hash.to_bytes());
    let _ = code.emit_syscall("System.Contract.Call");
    code.emit_opcode(OpCode::DROP);
    let ret_pos = code.len();
    code.emit_opcode(OpCode::RET);

    let mut code_bytes = code.to_array();
    code_bytes[jmp_not_throw + 1] = (after_throw - jmp_not_throw) as u8;
    code_bytes[jmp_ret + 1] = (ret_pos - jmp_ret) as u8;

    let nef = NefFile::new("parity-cb-vault".to_string(), code_bytes);
    let mut w = BinaryWriter::new();
    let _ = nef.serialize(&mut w);
    let nef_bytes = w.into_bytes();
    let manifest = serde_json::to_vec(&json!({
        "name": "CallbackVault",
        "groups": [],
        "features": {},
        "supportedstandards": [],
        "abi": {
            "methods": [{
                "name": "onNEP17Payment",
                "parameters": [
                    { "name": "from", "type": "Hash160" },
                    { "name": "amount", "type": "Integer" },
                    { "name": "data", "type": "Any" }
                ],
                "returntype": "Void",
                "offset": 0,
                "safe": false
            }],
            "events": []
        },
        "permissions": [{ "contract": "*", "methods": "*" }],
        "trusts": [],
        "extra": Value::Null
    }))
    .expect("vault manifest");
    let vault_hash = ContractState::calculate_hash(bft, nef.checksum, "CallbackVault");
    let cm_hash = ContractManagement::contract_hash();
    let script = build_contract_call_script(
        &cm_hash,
        "deploy",
        |sb| {
            sb.emit_push_byte_array(&manifest);
            sb.emit_push_byte_array(&nef_bytes);
        },
        2,
    );
    let tx = build_pusht_tx(
        nonce,
        1_500_000_000,
        400_000,
        200,
        &[(*bft, WitnessScope::CALLED_BY_ENTRY)],
        &[],
        &script,
    );
    (tx, vault_hash)
}

/// Deep Probe 9 (`witness_rules_and_nep_callbacks`):
/// Tests nested boolean `WitnessScope::WITNESS_RULES` (`And`, `Or`, `Not`,
/// `CalledByEntry`, `ScriptHash`, `CalledByContract`, `Boolean` up to nesting
/// depth 2) combined with `CUSTOM_CONTRACTS`, cross-contract relays, and
/// reentrant `onNEP17Payment` callbacks (including rollback on `THROW` inside
/// `TRY/CATCH`), alternating between `exec_blocks` and `plugins_rpc_batch`.
pub(crate) fn target_witness_rules_and_nep_callbacks(
    u: &mut Unstructured<'_>,
    bitmap: &CoverageBitmap,
) -> FuzzExecOutcome {
    use neo_primitives::{WitnessCondition, WitnessRule, WitnessRuleAction};
    use neo_protocol::payloads::Signer;

    let bft = oracle_bft_account();
    let gas_hash = GasToken::contract_hash();
    let mut nonce = u.int_in_range(1u32..=50_000).unwrap_or(1);

    let (dep_vault, vault_hash) = build_callback_vault_deploy_tx(&bft, nonce);
    nonce = nonce.wrapping_add(1);
    let (dep_a, a_hash, dep_b, b_hash) = build_reentrancy_pair_deploy_txs(&bft, &mut nonce);

    let rule_kind = u.int_in_range(0u8..=5).unwrap_or(0);
    let action = if u.arbitrary::<bool>().unwrap_or(false) {
        WitnessRuleAction::Deny
    } else {
        WitnessRuleAction::Allow
    };
    let cond = match rule_kind {
        0 => WitnessCondition::And {
            conditions: vec![
                WitnessCondition::CalledByEntry,
                WitnessCondition::Not {
                    condition: Box::new(WitnessCondition::ScriptHash { hash: b_hash }),
                },
            ],
        },
        1 => WitnessCondition::Or {
            conditions: vec![
                WitnessCondition::CalledByContract { hash: a_hash },
                WitnessCondition::ScriptHash { hash: gas_hash },
            ],
        },
        2 => WitnessCondition::Not {
            condition: Box::new(WitnessCondition::And {
                conditions: vec![
                    WitnessCondition::Boolean { value: true },
                    WitnessCondition::CalledByContract { hash: vault_hash },
                ],
            }),
        },
        3 => WitnessCondition::ScriptHash { hash: vault_hash },
        4 => WitnessCondition::CalledByContract { hash: a_hash },
        _ => WitnessCondition::Boolean { value: true },
    };
    let mut signer = Signer::new(bft, WitnessScope::WITNESS_RULES);
    signer.rules = vec![WitnessRule::new(action, cond)];
    if u.arbitrary::<bool>().unwrap_or(false) {
        signer.scopes |= WitnessScope::CUSTOM_CONTRACTS;
        signer.allowed_contracts = vec![gas_hash];
    }

    let cb_data = i64::from(u.int_in_range(0u8..=2).unwrap_or(0));
    let mut new_cov = bitmap.record_edge(0xFA0, u64::from(rule_kind), 1);
    new_cov |= bitmap.record_edge(0xFA1, u64::from(cb_data as u8), 1);

    let b2_kind = u.int_in_range(0u8..=1).unwrap_or(0);
    let tx_b2 = if b2_kind == 0 {
        // GasToken.transfer(bft, vault, 10_000, cb_data) wrapped in TRY/CATCH.
        let mut sb = ScriptBuilder::new();
        sb.emit_opcode(OpCode::TRY);
        let catch_patch = sb.len();
        sb.emit_raw(&[0, 0]);
        sb.emit_push_int(cb_data);
        sb.emit_push_int(10_000);
        sb.emit_push_byte_array(&vault_hash.to_bytes());
        sb.emit_push_byte_array(&bft.to_bytes());
        sb.emit_push_int(4);
        sb.emit_opcode(OpCode::PACK);
        sb.emit_push_int(i64::from(CallFlags::ALL.bits()));
        sb.emit_push_byte_array(b"transfer");
        sb.emit_push_byte_array(&gas_hash.to_bytes());
        let _ = sb.emit_syscall("System.Contract.Call");
        let end_pos = sb.len();
        sb.emit_opcode(OpCode::ENDTRY);
        sb.emit_raw(&[3]);
        let catch_pos = sb.len();
        sb.emit_opcode(OpCode::DROP);
        sb.emit_push_int(-1);
        let exit_pos = sb.len();
        sb.emit_opcode(OpCode::RET);
        let mut arr = sb.to_array();
        arr[catch_patch] = (catch_pos - (catch_patch - 1)) as u8;
        arr[end_pos + 1] = (exit_pos - end_pos) as u8;
        crate::targets::build_pusht_tx_with_signers(
            nonce,
            400_000_000,
            400_000,
            200,
            &[signer],
            &[],
            &arr,
        )
    } else {
        // CallerA.relay(CalleeB, bft, CallFlags::ALL, key, val) under complex WitnessRule!
        let script = build_contract_call_script(
            &a_hash,
            "relay",
            |sb| {
                sb.emit_push_byte_array(&[0xDE, 0xAD]);
                sb.emit_push_byte_array(&[0x71, rule_kind]);
                sb.emit_push_int(i64::from(CallFlags::ALL.bits()));
                sb.emit_push_byte_array(&bft.to_bytes());
                sb.emit_push_byte_array(&b_hash.to_bytes());
            },
            5,
        );
        crate::targets::build_pusht_tx_with_signers(
            nonce,
            400_000_000,
            400_000,
            200,
            &[signer],
            &[],
            &script,
        )
    };

    let blocks = json!([
        {
            "block_index": 1u32,
            "timestamp": DEFAULT_TIMESTAMP_MS + 15_000,
            "primary_index": 0,
            "txs": [hex::encode(dep_vault), hex::encode(dep_b), hex::encode(dep_a)],
        },
        {
            "block_index": 2u32,
            "timestamp": DEFAULT_TIMESTAMP_MS + 30_000,
            "primary_index": 1,
            "txs": [hex::encode(tx_b2)],
        }
    ]);

    FuzzExecOutcome {
        new_coverage: new_cov,
        internal_bug: None,
        oracle_req: Some(json!({
            "op": "exec_blocks",
            "hardfork": "huyao",
            "include_mpt": true,
            "mode": "single",
            "blocks": blocks,
        })),
    }
}

/// Deep Probe 10 (`plugins_logs_tokens_3way`):
/// Synthesizes multi-block `GAS`/`NEO` transfers and optional contract calls,
/// then cross-checks `ApplicationLogs` (`getapplicationlog`) and `TokensTracker`
/// (`getnep17balances`, `getnep17transfers`, `getnep11balances`) across
/// `C# v3.11.3` × `NeoGo v0.124.0` × `neo-rs`.
pub(crate) fn target_plugins_logs_tokens_3way(
    u: &mut Unstructured<'_>,
    bitmap: &CoverageBitmap,
) -> FuzzExecOutcome {
    let bft = oracle_bft_account();
    let gas_hash = GasToken::contract_hash();
    let neo_hash = NeoToken::contract_hash();
    let recipient_seed = u.int_in_range(0xA0u8..=0xAF).unwrap_or(0xA1);
    let recipient = UInt160::from_bytes(&[recipient_seed; 20]).expect("recipient");
    let use_neo = u.arbitrary::<bool>().unwrap_or(false);
    let include_second_block = u.arbitrary::<bool>().unwrap_or(true);
    let gas_amt = i64::from(u.int_in_range(1u32..=25_000).unwrap_or(1_000));
    let neo_amt = i64::from(u.int_in_range(1u32..=10).unwrap_or(1));
    let nonce = u.int_in_range(1u32..=100_000).unwrap_or(1);
    let mut new_cov = bitmap.record_edge(
        0xF10,
        (u64::from(use_neo) << 1) | u64::from(include_second_block),
        1,
    );
    new_cov |= bitmap.record_edge(0xF11, u64::from(recipient_seed), 1);

    let tx1_bytes = build_pusht_tx(
        nonce,
        100_000_000,
        250_000,
        200,
        &[(bft, WitnessScope::CALLED_BY_ENTRY)],
        &[],
        &build_transfer_script(&gas_hash, &bft, &recipient, gas_amt),
    );
    let tx1_hash = {
        let mut r = MemoryReader::new(&tx1_bytes);
        <Transaction as Serializable>::deserialize(&mut r).map_or_default(|t| t.hash().to_string())
    };

    let mut blocks = vec![json!({
        "block_index": 1u32,
        "timestamp": DEFAULT_TIMESTAMP_MS + 15_000,
        "primary_index": 0,
        "txs": [hex::encode(tx1_bytes)],
    })];

    let mut calls = vec![
        json!({ "method": "getapplicationlog", "params": [tx1_hash] }),
        json!({ "method": "getnep17balances", "params": [recipient.to_string()] }),
        json!({
            "method": "getnep17transfers",
            "params": [recipient.to_string(), 1, DEFAULT_TIMESTAMP_MS + 60_000]
        }),
        json!({ "method": "getnep11balances", "params": [recipient.to_string()] }),
    ];

    if include_second_block {
        let token = if use_neo { &neo_hash } else { &gas_hash };
        let amt = if use_neo { neo_amt } else { gas_amt / 2 + 1 };
        let tx2_bytes = build_pusht_tx(
            nonce.wrapping_add(1),
            100_000_000,
            250_000,
            200,
            &[(bft, WitnessScope::CALLED_BY_ENTRY)],
            &[],
            &build_transfer_script(token, &bft, &recipient, amt),
        );
        let tx2_hash = {
            let mut r = MemoryReader::new(&tx2_bytes);
            <Transaction as Serializable>::deserialize(&mut r)
                .map_or_default(|t| t.hash().to_string())
        };
        blocks.push(json!({
            "block_index": 2u32,
            "timestamp": DEFAULT_TIMESTAMP_MS + 30_000,
            "primary_index": 1,
            "txs": [hex::encode(tx2_bytes)],
        }));
        calls.push(json!({ "method": "getapplicationlog", "params": [tx2_hash] }));
        calls.push(json!({ "method": "getnep17balances", "params": [bft.to_string()] }));
    }

    FuzzExecOutcome {
        new_coverage: new_cov,
        internal_bug: None,
        oracle_req: Some(json!({
            "op": "plugins_rpc_batch",
            "hardfork": "huyao",
            "blocks": blocks,
            "calls": calls,
        })),
    }
}

/// Deep Probe 11 (`mdbx_multiblock_reopen_recovery`):
/// Persists a randomized multi-block chain (empty blocks, GAS transfers, and
/// stateful contract deploy/writes) onto a real on-disk `MdbxStoreProvider`
/// (covering both archive `HashTrie` and pruned `PathTrie`), shuts down and
/// completely reopens the database mid-chain, continues persisting additional
/// blocks, and asserts byte-for-byte identical `StateRoot` and full live KV
/// storage against an uninterrupted canonical `MemoryStore` run.
pub(crate) fn target_mdbx_multiblock_reopen_recovery(
    u: &mut Unstructured<'_>,
    bitmap: &CoverageBitmap,
) -> FuzzExecOutcome {
    let bft = oracle_bft_account();
    let gas_hash = GasToken::contract_hash();
    let archive = u.arbitrary::<bool>().unwrap_or(false);
    let pre_blocks = u.int_in_range(2u32..=4).unwrap_or(2);
    let post_blocks = u.int_in_range(1u32..=3).unwrap_or(2);
    let write_count = i64::from(u.int_in_range(1u8..=8).unwrap_or(3));
    let recipient_seed = u.int_in_range(0xB0u8..=0xBF).unwrap_or(0xB2);
    let recipient = UInt160::from_bytes(&[recipient_seed; 20]).expect("recipient");
    let mode_tag =
        (u64::from(archive) << 4) | (u64::from(pre_blocks) << 2) | u64::from(post_blocks);
    let new_cov = bitmap.record_edge(0xF20, mode_tag, 1);

    let settings = build_settings_dynamic_hardforks();
    let (dep_tx, contract_hash) = build_lifecycle_contract_deploy_tx(&bft, 9_001);
    let total_blocks = pre_blocks + post_blocks;

    // Build raw tx lists once (chained by real previous block hash via `build_blocks`).
    let mut raw_blocks: Vec<Vec<Vec<u8>>> = Vec::with_capacity(total_blocks as usize);
    for h in 1..=total_blocks {
        let mut txs = Vec::new();
        if h == 1 {
            txs.push(dep_tx.clone());
        } else if h == pre_blocks + 1 {
            // Post-reopen contract mutation (`bulkPut`).
            let script = build_contract_call_script(
                &contract_hash,
                "bulkPut",
                |sb| {
                    sb.emit_push_int(write_count);
                },
                1,
            );
            txs.push(build_pusht_tx(
                9_000 + h,
                200_000_000,
                300_000,
                200,
                &[(bft, WitnessScope::CALLED_BY_ENTRY)],
                &[],
                &script,
            ));
        } else if h % 2 == 0 {
            let amt = i64::from(100 + h * 17);
            txs.push(build_pusht_tx(
                9_000 + h,
                100_000_000,
                250_000,
                200,
                &[(bft, WitnessScope::CALLED_BY_ENTRY)],
                &[],
                &build_transfer_script(&gas_hash, &bft, &recipient, amt),
            ));
        }
        // Remaining heights are intentionally empty blocks to exercise gap/empty persistence.
        raw_blocks.push(txs);
    }

    let make_state_cfg = || StateServiceSettings {
        full_state: archive,
        path: String::new(),
        network: settings.network,
        auto_verify: false,
        max_find_result_items: 100,
        exception_policy: UnhandledExceptionPolicy::StopPlugin,
    };

    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(e) => {
            return FuzzExecOutcome {
                new_coverage: new_cov,
                internal_bug: Some(format!("mdbx_reopen tokio rt: {e}")),
                oracle_req: None,
            };
        }
    };
    let _guard = rt.enter();

    // 1. Canonical uninterrupted MemoryStore run.
    let mem_sys = match NeoSystem::new_with_state_service(
        settings.clone(),
        None,
        None,
        Some(make_state_cfg()),
    ) {
        Ok(s) => s,
        Err(e) => {
            return FuzzExecOutcome {
                new_coverage: new_cov,
                internal_bug: Some(format!("mdbx_reopen mem init: {e}")),
                oracle_req: None,
            };
        }
    };
    let blocks = match build_blocks(&raw_blocks, mem_sys.genesis_block().hash(), &settings) {
        Ok(b) => b,
        Err(e) => {
            let _ = rt.block_on(mem_sys.shutdown());
            return FuzzExecOutcome {
                new_coverage: new_cov,
                internal_bug: Some(format!("mdbx_reopen build_blocks: {e}")),
                oracle_req: None,
            };
        }
    };
    for blk in &blocks {
        if let Err(e) =
            mem_sys.persist_block_with_execution_mode(blk.clone(), ExecutionMode::Canonical)
        {
            let _ = rt.block_on(mem_sys.shutdown());
            return FuzzExecOutcome {
                new_coverage: new_cov,
                internal_bug: Some(format!("mdbx_reopen mem persist {}: {e}", blk.index())),
                oracle_req: None,
            };
        }
    }
    let mem_cache = mem_sys.store_cache();
    let expected_root = read_state_root_record(&mem_cache, total_blocks)
        .ok()
        .flatten()
        .map(|r| r.root_hash);
    let state_ns = neo_system::state_service::record_schema::namespace_id();
    let expected_kv: Vec<(Vec<u8>, Vec<u8>)> = mem_cache
        .find(None, SeekDirection::Forward)
        .filter(|(k, _)| k.id != state_ns)
        .map(|(k, v)| (k.to_array(), v.value_bytes().into_owned()))
        .collect();
    let _ = rt.block_on(mem_sys.shutdown());

    // 2. Real on-disk MdbxStoreProvider run with full shutdown + drop + reopen mid-chain.
    let dir = match tempfile::tempdir() {
        Ok(d) => d,
        Err(e) => {
            return FuzzExecOutcome {
                new_coverage: new_cov,
                internal_bug: Some(format!("mdbx_reopen tempdir: {e}")),
                oracle_req: None,
            };
        }
    };
    let db_path = dir.path().join("chain");
    let db_path_str = db_path.to_string_lossy().into_owned();
    let open_mdbx = || {
        let cfg = MdbxConfig::from_storage_config(StorageConfig {
            path: db_path.clone(),
            ..StorageConfig::default()
        })
        .with_max_map_size(64 * 1024 * 1024);
        let provider: Arc<dyn StoreProvider> = Arc::new(MdbxStoreProvider::new(cfg));
        NeoSystem::new_with_state_service(
            settings.clone(),
            Some(provider),
            Some(db_path_str.clone()),
            Some(make_state_cfg()),
        )
    };

    let mut bug = None;
    {
        match open_mdbx() {
            Ok(sys1) => {
                for blk in blocks.iter().take(pre_blocks as usize) {
                    if let Err(e) =
                        sys1.persist_block_with_execution_mode(blk.clone(), ExecutionMode::Auto)
                    {
                        bug = Some(format!("mdbx_reopen phase1 persist {}: {e}", blk.index()));
                        break;
                    }
                }
                if let Err(e) = rt.block_on(sys1.shutdown()) {
                    bug.get_or_insert_with(|| format!("mdbx_reopen phase1 shutdown: {e}"));
                }
            }
            Err(e) => bug = Some(format!("mdbx_reopen phase1 open: {e}")),
        }
    }

    if bug.is_none() {
        match open_mdbx() {
            Ok(sys2) => {
                for blk in blocks.iter().skip(pre_blocks as usize) {
                    if let Err(e) =
                        sys2.persist_block_with_execution_mode(blk.clone(), ExecutionMode::Auto)
                    {
                        bug = Some(format!("mdbx_reopen phase2 persist {}: {e}", blk.index()));
                        break;
                    }
                }
                if bug.is_none() {
                    let mdbx_cache = sys2.store_cache();
                    let actual_root = read_state_root_record(&mdbx_cache, total_blocks)
                        .ok()
                        .flatten()
                        .map(|r| r.root_hash);
                    if expected_root.is_none() || expected_root != actual_root {
                        bug = Some(format!(
                            "mdbx_reopen StateRoot mismatch (archive={archive}, pre={pre_blocks}, post={post_blocks}): mem={expected_root:?} vs mdbx={actual_root:?}"
                        ));
                    } else {
                        let actual_kv: Vec<(Vec<u8>, Vec<u8>)> = mdbx_cache
                            .find(None, SeekDirection::Forward)
                            .filter(|(k, _)| k.id != state_ns)
                            .map(|(k, v)| (k.to_array(), v.value_bytes().into_owned()))
                            .collect();
                        if expected_kv != actual_kv {
                            bug = Some(format!(
                                "mdbx_reopen KV mismatch (archive={archive}, pre={pre_blocks}, post={post_blocks}): mem={} vs mdbx={}",
                                expected_kv.len(),
                                actual_kv.len()
                            ));
                        }
                    }
                }
                if let Err(e) = rt.block_on(sys2.shutdown()) {
                    bug.get_or_insert_with(|| format!("mdbx_reopen phase2 shutdown: {e}"));
                }
            }
            Err(e) => bug = Some(format!("mdbx_reopen phase2 open: {e}")),
        }
    }

    FuzzExecOutcome {
        new_coverage: new_cov,
        internal_bug: bug,
        oracle_req: None,
    }
}
