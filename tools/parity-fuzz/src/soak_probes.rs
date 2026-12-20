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
use neo_execution::native::NativeHelpers;
use neo_execution::{ContractManagement, GasToken, NeoToken};
use neo_primitives::codec::{BinaryWriter, MemoryReader, Serializable};
use neo_primitives::{CallFlags, UInt160, UInt256, WitnessScope};
use neo_protocol::payloads::{Block, Header, Transaction, Witness};
use neo_protocol::{Hardfork, ProtocolSettings};
use neo_storage::SeekDirection;
use neo_storage::persistence::StoreProvider;
use neo_storage::persistence::providers::mdbx::{MdbxConfig, MdbxStoreProvider, TieringPolicy};
use neo_storage::persistence::storage::StorageConfig;
use neo_system::state_service::commit_handlers::read_state_root_record;
use neo_system::state_service::{StateServiceSettings, UnhandledExceptionPolicy};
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
///   with random `catchup_defer_mpt` gap + atomic rebuild mid-chain.
pub(crate) fn target_internal_4way_self_diff(
    u: &mut Unstructured<'_>,
    bitmap: &CoverageBitmap,
) -> FuzzExecOutcome {
    let raw_blocks = build_lifecycle_tx_matrix(u);
    let defer_until = u
        .int_in_range(0usize..=(raw_blocks.len().saturating_sub(2)))
        .unwrap_or(0);
    let settings = build_settings_dynamic_hardforks();
    let mut new_cov = bitmap.record_edge(0x900, raw_blocks.len() as u64, 1);
    new_cov |= bitmap.record_edge(0x901, defer_until as u64, 1);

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
    for (idx, block) in blocks.iter().enumerate() {
        let h = block.index();
        if let Err(e) =
            sys_a.persist_block_with_execution_mode(block.clone(), ExecutionMode::Canonical)
        {
            internal_bug = Some(format!("sys_a persist block {h}: {e}"));
            break;
        }
        if defer_until > 0
            && idx == 0
            && let Some(handlers) = sys_b.state_commit_handlers()
        {
            handlers.set_catchup_defer_mpt(true);
        }
        if let Err(e) = sys_b.persist_block_with_execution_mode(block.clone(), ExecutionMode::Auto)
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
                "4-way StateRoot mismatch at tip {tip} (defer_until={defer_until}): archive_canonical={root_a:?} vs pruned_mdbx_auto={root_b:?}"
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
                    "4-way final storage mismatch at tip {tip}: len {} vs {}",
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
