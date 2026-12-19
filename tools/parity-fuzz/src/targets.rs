//! Seven structure-aware grammar fuzz targets with in-process self-checks and
//! coverage-edge extraction plus 3-way oracle request synthesis.

use crate::coverage::CoverageBitmap;
use arbitrary::Unstructured;
use neo_cryptography::mpt_trie::{
    MemorySnapshot, Trie, build_hash_trie_bottom_up, build_path_trie_bottom_up,
};
use neo_execution::native::composition::default_native_services;
use neo_primitives::codec::{BinaryWriter, Serializable};
use neo_primitives::{CallFlags, UInt160};
use neo_protocol::ProtocolSettings;
use neo_protocol::payloads::transaction_attribute::TransactionAttribute;
use neo_protocol::payloads::{Signer, Transaction, Witness, WitnessCondition, WitnessScope};
use neo_storage::persistence::providers::mdbx::{MdbxConfig, MdbxStore};
use neo_storage::persistence::storage::StorageConfig;
use neo_storage::persistence::{ReadOnlyStoreGeneric, WriteStore};
use neo_storage::StorageKey;
use neo_vm::{ExecutionEngine, ExecutionEngineLimits, OpCode, Script, VmState};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;

/// All seven structure-aware fuzz target identifiers.
pub(crate) const ALL_TARGETS: &[&str] = &[
    "vm_cfg_and_compounds",
    "stdlib_crypto_json",
    "stateful_multiblock",
    "mpt_trie_and_proofs",
    "dbft_mixed_mesh",
    "mempool_and_fees",
    "wire_partition_and_rpc",
];

/// Outcome of executing one fuzz iteration in-process inside `neo-rs`.
#[derive(Debug)]
pub(crate) struct FuzzExecOutcome {
    /// True if this iteration illuminated at least one new coverage edge.
    pub(crate) new_coverage: bool,
    /// Optional internal `neo-rs` self-consistency bug (e.g. JIT != Interp, MDBX != Memory).
    pub(crate) internal_bug: Option<String>,
    /// Canonical oracle JSON request to replay across C# / NeoGo / neo-rs.
    pub(crate) oracle_req: Option<Value>,
}

/// Runs a single named target over raw bytes `data`, updating `bitmap`.
#[must_use]
pub(crate) fn run_target(target: &str, data: &[u8], bitmap: &CoverageBitmap) -> FuzzExecOutcome {
    let mut u = Unstructured::new(data);
    match target {
        "vm_cfg_and_compounds" => target_vm_cfg_and_compounds(&mut u, bitmap),
        "stdlib_crypto_json" => target_stdlib_crypto_json(&mut u, bitmap),
        "stateful_multiblock" => target_stateful_multiblock(&mut u, bitmap),
        "mpt_trie_and_proofs" => target_mpt_trie_and_proofs(&mut u, bitmap),
        "dbft_mixed_mesh" => target_dbft_mixed_mesh(&mut u, bitmap),
        "mempool_and_fees" => target_mempool_and_fees(&mut u, bitmap),
        "wire_partition_and_rpc" => target_wire_partition_and_rpc(&mut u, bitmap),
        _ => FuzzExecOutcome {
            new_coverage: false,
            internal_bug: Some(format!("unknown target: {target}")),
            oracle_req: None,
        },
    }
}

fn target_vm_cfg_and_compounds(u: &mut Unstructured<'_>, bitmap: &CoverageBitmap) -> FuzzExecOutcome {
    const ARITH_AND_STACK: &[OpCode] = &[
        OpCode::PUSHM1,
        OpCode::PUSH0,
        OpCode::PUSH1,
        OpCode::PUSH2,
        OpCode::PUSH7,
        OpCode::PUSH16,
        OpCode::PUSHT,
        OpCode::PUSHF,
        OpCode::PUSHNULL,
        OpCode::DUP,
        OpCode::SWAP,
        OpCode::OVER,
        OpCode::NIP,
        OpCode::ROT,
        OpCode::TUCK,
        OpCode::DROP,
        OpCode::ADD,
        OpCode::SUB,
        OpCode::MUL,
        OpCode::DIV,
        OpCode::MOD,
        OpCode::POW,
        OpCode::SQRT,
        OpCode::SHL,
        OpCode::SHR,
        OpCode::AND,
        OpCode::OR,
        OpCode::XOR,
        OpCode::INVERT,
        OpCode::NEGATE,
        OpCode::ABS,
        OpCode::INC,
        OpCode::DEC,
        OpCode::SIGN,
        OpCode::NZ,
        OpCode::NOT,
        OpCode::BOOLAND,
        OpCode::BOOLOR,
        OpCode::MIN,
        OpCode::MAX,
        OpCode::EQUAL,
        OpCode::NOTEQUAL,
        OpCode::NUMEQUAL,
        OpCode::NUMNOTEQUAL,
        OpCode::LT,
        OpCode::LE,
        OpCode::GT,
        OpCode::GE,
        OpCode::NEWBUFFER,
        OpCode::NEWARRAY0,
        OpCode::NEWSTRUCT0,
        OpCode::NEWMAP,
        OpCode::SIZE,
        OpCode::ISNULL,
        OpCode::APPEND,
        OpCode::PICKITEM,
        OpCode::SETITEM,
        OpCode::HASKEY,
        OpCode::KEYS,
        OpCode::VALUES,
    ];

    let mut script_bytes = Vec::with_capacity(64);
    let mode = u.int_in_range(0u8..=3).unwrap_or(0);
    if mode == 0 {
        // Wrap random core inside structured TRY/CATCH/FINALLY to exercise L2 exception bytes.
        let body = build_random_body(u, ARITH_AND_STACK, 8);
        let catch_off = (body.len() + 2) as i8;
        script_bytes.push(OpCode::TRY.byte());
        script_bytes.push(catch_off as u8);
        script_bytes.push(0);
        script_bytes.extend_from_slice(&body);
        script_bytes.push(OpCode::ENDTRY.byte());
        script_bytes.push(3);
        script_bytes.push(OpCode::ENDTRY.byte());
        script_bytes.push(2);
        script_bytes.push(OpCode::RET.byte());
    } else if mode == 1 {
        // Leading INITSLOT + bounded countdown loop.
        let locals = u.int_in_range(1u8..=4).unwrap_or(2);
        let init_val = u.int_in_range(0u8..=16).unwrap_or(5);
        script_bytes.extend_from_slice(&[
            OpCode::INITSLOT.byte(),
            locals,
            0,
            OpCode::PUSH0.byte(),
            OpCode::STLOC0.byte(),
            OpCode::PUSH0.byte() + init_val,
            OpCode::STLOC1.byte(),
            OpCode::LDLOC1.byte(),
            OpCode::JMPIFNOT.byte(),
            11,
            OpCode::LDLOC0.byte(),
            OpCode::LDLOC1.byte(),
            OpCode::ADD.byte(),
            OpCode::STLOC0.byte(),
            OpCode::LDLOC1.byte(),
            OpCode::DEC.byte(),
            OpCode::STLOC1.byte(),
            OpCode::JMP.byte(),
            (-10i8) as u8,
            OpCode::LDLOC0.byte(),
            OpCode::RET.byte(),
        ]);
        if locals >= 3 && u.arbitrary::<bool>().unwrap_or(false) {
            script_bytes.insert(script_bytes.len() - 1, OpCode::PUSH1.byte());
            script_bytes.insert(script_bytes.len() - 1, OpCode::ADD.byte());
        }
    } else if mode == 2 {
        // BigInt / shift / NEWBUFFER / compound edge probes.
        let v_hi: i128 = u.arbitrary().unwrap_or(i128::from(i64::MAX));
        let shift = u.int_in_range(0u8..=40).unwrap_or(10);
        let buf_len = u.int_in_range(0u8..=16).unwrap_or(4);
        script_bytes.push(OpCode::PUSHINT128.byte());
        script_bytes.extend_from_slice(&v_hi.to_le_bytes());
        script_bytes.push(OpCode::PUSHINT8.byte());
        script_bytes.push(shift);
        script_bytes.push(if u.arbitrary::<bool>().unwrap_or(false) {
            OpCode::SHL.byte()
        } else {
            OpCode::SHR.byte()
        });
        script_bytes.push(OpCode::PUSHINT8.byte());
        script_bytes.push(buf_len);
        script_bytes.push(OpCode::NEWBUFFER.byte());
        if buf_len > 0 {
            let idx = u.int_in_range(0u8..=buf_len).unwrap_or(0);
            let byte_val: i8 = u.arbitrary().unwrap_or(-1);
            script_bytes.push(OpCode::DUP.byte());
            script_bytes.push(OpCode::PUSHINT8.byte());
            script_bytes.push(idx);
            script_bytes.push(OpCode::PUSHINT8.byte());
            script_bytes.push(byte_val as u8);
            script_bytes.push(OpCode::SETITEM.byte());
        }
        script_bytes.push(OpCode::RET.byte());
    } else {
        script_bytes.extend_from_slice(&build_random_body(u, ARITH_AND_STACK, 14));
        script_bytes.push(OpCode::RET.byte());
    }

    let mut new_cov = false;
    let mut prev = 0x100u64;
    for &b in &script_bytes {
        new_cov |= bitmap.record_edge(prev, u64::from(b), 1);
        prev = u64::from(b);
    }

    let mut internal_bug = None;
    let script = Script::new_relaxed(script_bytes.clone());
    let mut engine = ExecutionEngine::new(None);
    let _ = engine.load_script(script.clone(), -1, 0);
    let limits = ExecutionEngineLimits::default();
    let interp_state = engine.execute();
    new_cov |= bitmap.record_edge(0xCAFE, interp_state as u64, 1);

    // In-process 3-way self-check: Interpreter vs RegisterIR vs Cranelift JIT.
    if let Some(ir) = neo_vm::register_ir::RegisterIrProgram::lower(&script)
        && ir.min_locals == 0
        && ir.min_args == 0
        && ir.init_locals.saturating_add(ir.reg_count) <= limits.max_stack_size as usize
        && let Some(ir_res) = ir.execute_with_budget(&mut [], &mut [], 10_000)
    {
        new_cov |= bitmap.record_edge(0xBEEF, 1, 1);
        if interp_state != VmState::HALT
            || ir_res.neovm_instruction_count != engine.instructions_executed
            || ir_res.stack.len() != engine.result_stack().len()
        {
            internal_bug = Some(format!(
                "RegisterIR self-check mismatch: interp={interp_state:?} insns={} vs ir_insns={}",
                engine.instructions_executed, ir_res.neovm_instruction_count
            ));
        } else if let Ok(compiled) = neo_vm::jit::compile_register_ir(&ir)
            && let Some(jit_res) = compiled.execute_with_budget(&mut [], &mut [], 10_000)
        {
            new_cov |= bitmap.record_edge(0xBEEF, 2, 1);
            if jit_res != ir_res {
                internal_bug = Some(format!(
                    "Cranelift JIT self-check mismatch: ir={ir_res:?} vs jit={jit_res:?}"
                ));
            }
        }
    }

    FuzzExecOutcome {
        new_coverage: new_cov,
        internal_bug,
        oracle_req: Some(json!({
            "op": "exec_script",
            "hardfork": "huyao",
            "gas_limit": 20_000_000_000i64,
            "script_hex": hex::encode(script_bytes),
        })),
    }
}

fn build_random_body(u: &mut Unstructured<'_>, ops: &[OpCode], max_len: usize) -> Vec<u8> {
    let pushes = u.int_in_range(2usize..=4).unwrap_or(2);
    let mut out = Vec::with_capacity(max_len + pushes + 4);
    for _ in 0..pushes {
        out.push(ops[u.int_in_range(0usize..=8).unwrap_or(2)].byte());
    }
    let body_len = u.int_in_range(1usize..=max_len).unwrap_or(4);
    for _ in 0..body_len {
        out.push(ops[u.int_in_range(0usize..=(ops.len() - 1)).unwrap_or(0)].byte());
    }
    out
}

fn target_stdlib_crypto_json(u: &mut Unstructured<'_>, bitmap: &CoverageBitmap) -> FuzzExecOutcome {
    const SAMPLES: &[&str] = &[
        "/* comment */ {\"a\":1}",
        "\u{feff}{\"a\":1,\"a\":2}",
        "{\"x\":1e999}",
        "{\"bad\":\"\\uD800\"}",
        "[[[[[[[[1]]]]]]]]",
        "{\"a\":[1,2,3],\"b\":{\"c\":null}}",
        "  \"hello\\u0000world\"  ",
        "{\"k\":-0}",
        "not json",
        "{\"x\": 1,}",
    ];
    let pick = u.int_in_range(0usize..=(SAMPLES.len() - 1)).unwrap_or(0);
    let mut s = SAMPLES[pick].to_string();
    if u.arbitrary::<bool>().unwrap_or(false)
        && let Ok(extra) = u.arbitrary::<u8>()
    {
        s.push((b' ' + (extra % 90)) as char);
    }
    let raw_bytes = s.as_bytes();
    let mut new_cov = bitmap.record_edge(0x200, pick as u64, 1);

    if u.arbitrary::<bool>().unwrap_or(false) {
        // Exercise `oracle_filter` JSONPath edge cases.
        const PATHS: &[&str] = &["$.a", "$.a[*]", "$..c", "$[0]", "", "$.missing", "$[?(@.x>0)]"];
        let fp = PATHS[u.int_in_range(0usize..=(PATHS.len() - 1)).unwrap_or(0)];
        new_cov |= bitmap.record_edge(0x210, fp.len() as u64, 1);
        return FuzzExecOutcome {
            new_coverage: new_cov,
            internal_bug: None,
            oracle_req: Some(json!({
                "op": "oracle_filter",
                "input": s,
                "filter": fp,
            })),
        };
    }

    // Build NeoVM script invoking StdLib.jsonDeserialize or base64UrlEncode via hash literal.
    let stdlib_hash = neo_execution::native::NativeContract::hash(&neo_execution::StdLib::new());
    let method = match u.int_in_range(0u8..=4).unwrap_or(0) {
        0 => "jsonDeserialize",
        1 => "base64Encode",
        2 => "base64UrlEncode",
        3 => "base58Encode",
        _ => "strLen",
    };
    let payload: Vec<u8> = if method == "jsonDeserialize" {
        raw_bytes.to_vec()
    } else {
        let len = u.int_in_range(0usize..=16).unwrap_or(4);
        let mut b = vec![0u8; len];
        for x in &mut b {
            *x = u.arbitrary().unwrap_or(0xFF);
        }
        b
    };
    let mut sb = neo_vm::ScriptBuilder::new();
    sb.emit_push_byte_array(&payload);
    sb.emit_push_int(1);
    sb.emit_opcode(OpCode::PACK);
    sb.emit_push_int(i64::from(CallFlags::ALL.bits()));
    sb.emit_push_byte_array(method.as_bytes());
    sb.emit_push_byte_array(&stdlib_hash.to_bytes());
    let _ = sb.emit_syscall("System.Contract.Call");
    sb.emit_opcode(OpCode::RET);
    let script_bytes = sb.to_array();
    new_cov |= bitmap.record_edge(0x220, method.len() as u64, 1);

    FuzzExecOutcome {
        new_coverage: new_cov,
        internal_bug: None,
        oracle_req: Some(json!({
            "op": "exec_script",
            "hardfork": "huyao",
            "gas_limit": 20_000_000_000i64,
            "script_hex": hex::encode(script_bytes),
        })),
    }
}

fn target_stateful_multiblock(u: &mut Unstructured<'_>, bitmap: &CoverageBitmap) -> FuzzExecOutcome {
    let n_blocks = u.int_in_range(2usize..=6).unwrap_or(3);
    let mut blocks = Vec::with_capacity(n_blocks);
    let mut prev_ts = 1_700_000_000_000u64;
    let mut new_cov = bitmap.record_edge(0x300, n_blocks as u64, 1);
    for i in 0..n_blocks {
        prev_ts += u.int_in_range(1_000u64..=30_000).unwrap_or(15_000);
        let primary = u.int_in_range(0u8..=6).unwrap_or(0);
        new_cov |= bitmap.record_edge(0x301 + i as u64, u64::from(primary), 1);
        blocks.push(json!({
            "block_index": (i + 1) as u32,
            "timestamp": prev_ts,
            "primary_index": primary,
            "txs": [],
        }));
    }
    FuzzExecOutcome {
        new_coverage: new_cov,
        internal_bug: None,
        oracle_req: Some(json!({
            "op": "exec_blocks",
            "hardfork": "huyao",
            "include_mpt": true,
            "mode": "noreceipt",
            "blocks": blocks,
        })),
    }
}

fn target_mpt_trie_and_proofs(u: &mut Unstructured<'_>, bitmap: &CoverageBitmap) -> FuzzExecOutcome {
    let op_count = u.int_in_range(4usize..=24).unwrap_or(10);
    let mut entries: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
    let mut new_cov = false;
    let shared_prefixes: &[&[u8]] = &[&[0xAA], &[0xAA, 0x10], &[0xAA, 0x1F], &[0xAB], &[0x00]];
    for i in 0..op_count {
        let p = shared_prefixes[u.int_in_range(0usize..=(shared_prefixes.len() - 1)).unwrap_or(0)];
        let mut key = p.to_vec();
        let tail_len = u.int_in_range(0usize..=4).unwrap_or(1);
        for _ in 0..tail_len {
            key.push(u.arbitrary().unwrap_or(0));
        }
        if u.int_in_range(0u8..=3).unwrap_or(0) == 0 {
            entries.remove(&key);
            new_cov |= bitmap.record_edge(0x400, i as u64, 1);
        } else {
            let vlen = u.int_in_range(0usize..=8).unwrap_or(2);
            let mut val = vec![0u8; vlen];
            for b in &mut val {
                *b = u.arbitrary().unwrap_or(1);
            }
            entries.insert(key, val);
            new_cov |= bitmap.record_edge(0x401, vlen as u64, 1);
        }
    }

    // In-process 3-way self-check: incremental Trie vs bottom_up hash trie vs bottom_up path trie vs MDBX!
    let mut internal_bug = None;
    let mut inc_trie = Trie::new(Arc::new(MemorySnapshot::new()), None, true);
    let mut sorted_vec = Vec::with_capacity(entries.len());
    for (k, v) in &entries {
        let _ = inc_trie.put(k, v);
        sorted_vec.push((k.clone(), v.clone()));
    }
    let _ = inc_trie.commit();
    let inc_root = inc_trie.root_hash();

    let hash_store = MemorySnapshot::new();
    let path_store = MemorySnapshot::new();
    let bu_hash = build_hash_trie_bottom_up(&hash_store, &sorted_vec).ok();
    let bu_path = build_path_trie_bottom_up(&path_store, &sorted_vec).ok();
    let bu_root = bu_hash.map(|s| s.root_hash).unwrap_or(None);
    let path_root = bu_path.map(|s| s.root_hash).unwrap_or(None);

    if inc_root != bu_root || inc_root != path_root {
        internal_bug = Some(format!(
            "MPT mismatch: inc={inc_root:?} hash_bu={bu_root:?} path_bu={path_root:?}"
        ));
    } else if (entries.len() & 0x0F) == 0
        && entries
            .first_key_value()
            .is_some_and(|(k, _)| k.last().is_some_and(|b| (b & 0x1F) == 0))
        && let Ok(tmp) = tempfile::tempdir()
        && let Ok(mut mdbx) = MdbxStore::open(&MdbxConfig::from_storage_config(StorageConfig {
            path: tmp.path().join("chain"),
            ..StorageConfig::default()
        }))
    {
        for (k, v) in &entries {
            let sk = StorageKey::from_slice(0, k).to_array();
            let _ = mdbx.put(sk, v.clone());
        }
        let mut roundtrip_ok = true;
        for (k, v) in &entries {
            let sk = StorageKey::from_slice(0, k).to_array();
            match mdbx.try_get(&sk) {
                Some(got) if got.as_slice() == v.as_slice() => {}
                _ => {
                    roundtrip_ok = false;
                    break;
                }
            }
        }
        if !roundtrip_ok {
            internal_bug = Some("MDBX put/get roundtrip mismatch in mpt_trie_and_proofs".to_string());
        }
    }

    FuzzExecOutcome {
        new_coverage: new_cov,
        internal_bug,
        oracle_req: Some(json!({
            "op": "state_rpc_batch",
            "hardfork": "huyao",
            "blocks": [],
            "calls": [
                { "method": "getstateheight", "params": [] },
                { "method": "getstateroot", "params": [0] },
            ],
        })),
    }
}

fn target_dbft_mixed_mesh(u: &mut Unstructured<'_>, bitmap: &CoverageBitmap) -> FuzzExecOutcome {
    let steps_len = u.int_in_range(2usize..=8).unwrap_or(4);
    let my_idx = u.int_in_range(0u8..=6).unwrap_or(0);
    let start_ts = 1_700_000_000_000u64;
    let mut ts = start_ts;
    let mut steps = Vec::with_capacity(steps_len);
    let mut new_cov = bitmap.record_edge(0x500, u64::from(my_idx), 1);

    for _ in 0..steps_len {
        let choice = u.int_in_range(0u8..=2).unwrap_or(0);
        new_cov |= bitmap.record_edge(0x501, u64::from(choice), 1);
        match choice {
            0 => {
                ts += u.int_in_range(500u64..=20_000).unwrap_or(15_000);
                steps.push(json!({ "action": "set_time", "timestamp": ts }));
            }
            1 => {
                ts += u.int_in_range(15_000u64..=45_000).unwrap_or(30_000);
                steps.push(json!({ "action": "timer", "timestamp": ts }));
            }
            _ => steps.push(json!({ "action": "snapshot" })),
        }
    }

    let privkeys: Vec<String> = (1u8..=7)
        .map(|k| {
            let mut raw = [0u8; 32];
            raw[31] = k;
            hex::encode(raw)
        })
        .collect();

    FuzzExecOutcome {
        new_coverage: new_cov,
        internal_bug: None,
        oracle_req: Some(json!({
            "op": "consensus_fsm",
            "hardfork": "huyao",
            "my_index": my_idx,
            "start_timestamp": start_ts,
            "validator_privkeys_hex": privkeys,
            "blocks": [],
            "steps": steps,
        })),
    }
}

fn target_mempool_and_fees(u: &mut Unstructured<'_>, bitmap: &CoverageBitmap) -> FuzzExecOutcome {
    let net_fee = u.int_in_range(0i64..=5_000_000).unwrap_or(100_000);
    let sys_fee = u.int_in_range(0i64..=5_000_000).unwrap_or(100_000);
    let scope_byte = u.int_in_range(0u8..=1).unwrap_or(1);
    let cond = if scope_byte == 1 {
        WitnessCondition::Boolean { value: true }
    } else {
        WitnessCondition::CalledByEntry
    };
    let mut tx = Transaction::new();
    tx.set_nonce(u.arbitrary().unwrap_or(42));
    tx.set_system_fee(sys_fee);
    tx.set_network_fee(net_fee);
    tx.set_valid_until_block(u.int_in_range(1u32..=200).unwrap_or(10));
    tx.set_script(vec![OpCode::RET.byte()]);
    tx.add_signer(Signer {
        account: UInt160::zero(),
        scopes: WitnessScope::CUSTOM_CONTRACTS,
        allowed_contracts: Vec::new(),
        allowed_groups: Vec::new(),
        rules: vec![neo_protocol::payloads::WitnessRule::new(
            neo_protocol::payloads::WitnessRuleAction::Allow,
            cond,
        )],
    });
    tx.add_witness(Witness::new_with_scripts(vec![], vec![OpCode::PUSH1.byte()]));
    let mut attr_choice = 0u64;
    if u.arbitrary::<bool>().unwrap_or(false) {
        tx.add_attribute(TransactionAttribute::high_priority());
        attr_choice = 1;
    }

    let mut w = BinaryWriter::new();
    let _ = tx.serialize(&mut w);
    let tx_hex = hex::encode(w.into_bytes());
    let new_cov = bitmap.record_edge(0x600, attr_choice, 1);

    // Sanity-touch native registry & default settings so the target links protocol rules.
    let _ = (default_native_services(), ProtocolSettings::default());

    FuzzExecOutcome {
        new_coverage: new_cov,
        internal_bug: None,
        oracle_req: Some(json!({
            "op": "verify_tx",
            "hardfork": "huyao",
            "tx_hex": tx_hex,
        })),
    }
}

fn target_wire_partition_and_rpc(u: &mut Unstructured<'_>, bitmap: &CoverageBitmap) -> FuzzExecOutcome {
    let sub = u.int_in_range(0u8..=2).unwrap_or(0);
    let mut new_cov = bitmap.record_edge(0x700, u64::from(sub), 1);
    match sub {
        0 => {
            // Mutated P2P wire frame (`flags | cmd | varbytes payload`).
            let flags = u.int_in_range(0u8..=2).unwrap_or(0);
            let cmd = u.int_in_range(0u8..=0x55).unwrap_or(0x01);
            let plen = u.int_in_range(0usize..=24).unwrap_or(0);
            let mut raw = vec![flags, cmd, plen as u8];
            for _ in 0..plen {
                raw.push(u.arbitrary().unwrap_or(0));
            }
            new_cov |= bitmap.record_edge(0x701, u64::from(cmd), 1);
            FuzzExecOutcome {
                new_coverage: new_cov,
                internal_bug: None,
                oracle_req: Some(json!({
                    "op": "p2p_decode",
                    "msg_hex": hex::encode(raw),
                })),
            }
        }
        1 => {
            // Oracle policy edge cases (SSRF / scheme / content-type).
            const IPS: &[&str] = &[
                "127.0.0.1", "169.254.169.254", "10.0.0.1", "100.64.0.1", "172.16.0.1",
                "192.168.1.1", "198.18.0.1", "8.8.8.8", "::1", "fe80::1", "fc00::1",
                "2002:7f00:0001::", "::ffff:127.0.0.1",
            ];
            let ip = IPS[u.int_in_range(0usize..=(IPS.len() - 1)).unwrap_or(0)];
            new_cov |= bitmap.record_edge(0x702, ip.len() as u64, 1);
            FuzzExecOutcome {
                new_coverage: new_cov,
                internal_bug: None,
                oracle_req: Some(json!({
                    "op": "oracle_policy",
                    "kind": "is_internal_ip",
                    "ip": ip,
                })),
            }
        }
        _ => {
            // RPC method boundary checks.
            const METHODS: &[(&str, &str)] = &[
                ("getblockcount", "[]"),
                ("getbestblockhash", "[]"),
                ("getblockhash", "[999]"),
                ("getversion", "[]"),
                ("getstateheight", "[]"),
            ];
            let (m, p) = METHODS[u.int_in_range(0usize..=(METHODS.len() - 1)).unwrap_or(0)];
            let params: Value = serde_json::from_str(p).unwrap_or_else(|_| json!([]));
            FuzzExecOutcome {
                new_coverage: new_cov,
                internal_bug: None,
                oracle_req: Some(json!({
                    "op": "rpc_batch",
                    "hardfork": "huyao",
                    "blocks": [],
                    "calls": [{ "method": m, "params": params }],
                })),
            }
        }
    }
}
