//! Seven structure-aware grammar fuzz targets with in-process self-checks and
//! coverage-edge extraction plus 3-way oracle request synthesis.

use crate::coverage::CoverageBitmap;
use arbitrary::Unstructured;
use neo_cryptography::{Crypto, ECCurve, ECPoint, Secp256k1Crypto, Secp256r1Crypto};
use neo_execution::contract_state::NefFile;
use neo_execution::genesis::create_genesis_block;
use neo_execution::native::{NativeContract, NativeHelpers};
use neo_execution::{ContractManagement, CryptoLib, GasToken, NeoToken, StdLib};
use neo_mpt::{MemorySnapshot, Trie, build_hash_trie_bottom_up, build_path_trie_bottom_up};
use neo_primitives::codec::{BinaryWriter, Serializable};
use neo_primitives::{CallFlags, UInt160, UInt256};
use neo_protocol::payloads::transaction_attribute::TransactionAttribute;
use neo_protocol::payloads::{Conflicts, WitnessScope};
use neo_protocol::{Hardfork, ProtocolSettings};
use neo_storage::StorageKey;
use neo_storage::persistence::providers::mdbx::{MdbxConfig, MdbxStore};
use neo_storage::persistence::storage::StorageConfig;
use neo_storage::persistence::{ReadOnlyStoreGeneric, WriteStore};
use neo_vm::{ExecutionEngine, OpCode, Script, ScriptBuilder};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

const ORACLE_NETWORK_MAGIC: u32 = 860_833_102;
pub(crate) const DEFAULT_TIMESTAMP_MS: u64 = 1_700_000_000_000;

/// Nine hardforks supported identically across C# v3.11.3, NeoGo v0.124.0, and neo-rs.
const COMMON_HARDFORKS: &[&str] = &[
    "pre_aspidochelone",
    "aspidochelone",
    "basilisk",
    "cockatrice",
    "domovoi",
    "echidna",
    "faun",
    "gorgon",
    "huyao",
];

const MAINNET_COMMITTEE_HEX: [&str; 7] = [
    "03b209fd4f53a7170ea4444e0cb0a6bb6a53c2bd016926989cf85f9b0fba17a70c",
    "02df48f60e8f3e01c48ff40b9b7f1310d7a8b2a193188befe1c2e3df740e895093",
    "03b8d9d5771d8f513aa0869b9cc8d50986403b78c6da36890638c3d46a5adce04a",
    "02ca0e27697b9c248f6f16e085fd0061e26f44da85b58ee835c110caa5ec3ba554",
    "024c7b7fb6c310fccf1ba33b082519d82964ea93868d676662d4a59ad548df0e7d",
    "02aaec38470f6aad0042c6e877cfd8087d2676b0f516fddd362801b9bd3936399e",
    "02486fd15702c4490a26703112a5cc1d0923fd697a33406bd5a1c00e0013b09a70",
];

/// All 18 burst-mode and soak targets.
pub(crate) const ALL_TARGETS: &[&str] = &[
    "vm_cfg_and_compounds",
    "stdlib_crypto_json",
    "stateful_multiblock",
    "mpt_trie_and_proofs",
    "dbft_mixed_mesh",
    "mempool_and_fees",
    "wire_partition_and_rpc",
    "lifecycle_hardfork_crossing",
    "internal_4way_self_diff",
    "wave3_fastpath_and_governance",
    "midchain_hardfork_and_committee_turnover",
    "witness_scopes_reentrancy_and_conflicts",
    "plugins_indexer_and_session_rpc",
    "block_stm_high_contention_and_policy",
    "governance_election_and_fastpath_turnover",
    "witness_rules_and_nep_callbacks",
    "plugins_logs_tokens_3way",
    "mdbx_multiblock_reopen_recovery",
];

/// Full 16-target set used by continuous `soak` runs.
pub(crate) const SOAK_TARGETS: &[&str] = ALL_TARGETS;

/// Outcome of executing one fuzz iteration in-process inside `neo-rs`.
#[derive(Debug)]
pub(crate) struct FuzzExecOutcome {
    /// True if this iteration illuminated at least one new coverage edge.
    pub(crate) new_coverage: bool,
    /// Optional internal `neo-rs` self-consistency bug (e.g. MDBX != Memory, PathTrie != HashTrie).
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
        "lifecycle_hardfork_crossing" => {
            crate::soak_probes::target_lifecycle_hardfork_crossing(&mut u, bitmap)
        }
        "internal_4way_self_diff" => {
            crate::soak_probes::target_internal_4way_self_diff(&mut u, bitmap)
        }
        "wave3_fastpath_and_governance" => {
            crate::soak_probes::target_wave3_fastpath_and_governance(&mut u, bitmap)
        }
        "midchain_hardfork_and_committee_turnover" => {
            crate::soak_probes::target_midchain_hardfork_and_committee_turnover(&mut u, bitmap)
        }
        "witness_scopes_reentrancy_and_conflicts" => {
            crate::soak_probes::target_witness_scopes_reentrancy_and_conflicts(&mut u, bitmap)
        }
        "plugins_indexer_and_session_rpc" => {
            crate::soak_probes::target_plugins_indexer_and_session_rpc(&mut u, bitmap)
        }
        "block_stm_high_contention_and_policy" => {
            crate::soak_probes::target_block_stm_high_contention_and_policy(&mut u, bitmap)
        }
        "governance_election_and_fastpath_turnover" => {
            crate::soak_probes::target_governance_election_and_fastpath_turnover(&mut u, bitmap)
        }
        "witness_rules_and_nep_callbacks" => {
            crate::soak_probes::target_witness_rules_and_nep_callbacks(&mut u, bitmap)
        }
        "plugins_logs_tokens_3way" => {
            crate::soak_probes::target_plugins_logs_tokens_3way(&mut u, bitmap)
        }
        "mdbx_multiblock_reopen_recovery" => {
            crate::soak_probes::target_mdbx_multiblock_reopen_recovery(&mut u, bitmap)
        }
        _ => FuzzExecOutcome {
            new_coverage: false,
            internal_bug: Some(format!("unknown target: {target}")),
            oracle_req: None,
        },
    }
}

fn pick_hardfork(u: &mut Unstructured<'_>) -> &'static str {
    COMMON_HARDFORKS[u
        .int_in_range(0usize..=(COMMON_HARDFORKS.len() - 1))
        .unwrap_or(8)]
}

pub(crate) fn oracle_bft_account() -> UInt160 {
    static BFT: OnceLock<UInt160> = OnceLock::new();
    *BFT.get_or_init(|| {
        let points: Vec<ECPoint> = MAINNET_COMMITTEE_HEX
            .iter()
            .map(|h| {
                let bytes = hex::decode(h).expect("committee hex");
                ECPoint::from_bytes_with_curve(ECCurve::secp256r1(), &bytes).expect("ecpoint")
            })
            .collect();
        NativeHelpers::get_bft_address(&points[..7])
    })
}

pub(crate) fn oracle_committee_account() -> UInt160 {
    static COMM: OnceLock<UInt160> = OnceLock::new();
    *COMM.get_or_init(|| {
        let mut points: Vec<ECPoint> = MAINNET_COMMITTEE_HEX
            .iter()
            .map(|h| {
                let bytes = hex::decode(h).expect("committee hex");
                ECPoint::from_bytes_with_curve(ECCurve::secp256r1(), &bytes).expect("ecpoint")
            })
            .collect();
        points.sort_by(|a, b| {
            let ab = a.as_bytes();
            let bb = b.as_bytes();
            ab[1..].cmp(&bb[1..]).then_with(|| ab[0].cmp(&bb[0]))
        });
        let n = points.len();
        let m = n - (n - 1) / 2;
        let mut sb = ScriptBuilder::new();
        sb.emit_push_int(m as i64);
        for p in &points {
            sb.emit_push_byte_array(p.as_bytes());
        }
        sb.emit_push_int(n as i64);
        let _ = sb.emit_syscall("System.Crypto.CheckMultisig");
        UInt160::from_bytes(&Crypto::hash160(&sb.to_array())).expect("committee hash160")
    })
}

fn checksig_verification_script(pubkey: &[u8]) -> Vec<u8> {
    let mut sb = ScriptBuilder::new();
    sb.emit_push_byte_array(pubkey);
    let _ = sb.emit_syscall("System.Crypto.CheckSig");
    sb.to_array()
}

pub(crate) fn account_from_priv(priv_key: &[u8; 32]) -> (Vec<u8>, Vec<u8>, UInt160) {
    let pub_key = Secp256r1Crypto::derive_public_key(priv_key).expect("derive pubkey");
    let ver = checksig_verification_script(&pub_key);
    let acct = UInt160::from_bytes(&Crypto::hash160(&ver)).expect("hash160");
    (pub_key, ver, acct)
}

fn serialize_unsigned_tx(
    nonce: u32,
    sys_fee: i64,
    net_fee: i64,
    valid_until: u32,
    signers: &[(UInt160, WitnessScope)],
    attrs: &[TransactionAttribute],
    script: &[u8],
) -> (Vec<u8>, [u8; 32]) {
    let mut w = BinaryWriter::new();
    let _ = w.write_u8(0);
    let _ = w.write_u32(nonce);
    let _ = w.write_i64(sys_fee);
    let _ = w.write_i64(net_fee);
    let _ = w.write_u32(valid_until);
    let _ = w.write_var_int(signers.len() as u64);
    for (acct, scope) in signers {
        let _ = w.write_bytes(&acct.to_bytes());
        let _ = w.write_u8(scope.bits());
    }
    let _ = w.write_var_int(attrs.len() as u64);
    for attr in attrs {
        let _ = attr.serialize(&mut w);
    }
    let _ = w.write_var_bytes(script);
    let unsigned = w.into_bytes();
    let hash_le = Crypto::sha256(&unsigned);
    (unsigned, hash_le)
}

pub(crate) fn build_pusht_tx(
    nonce: u32,
    sys_fee: i64,
    net_fee: i64,
    valid_until: u32,
    signers: &[(UInt160, WitnessScope)],
    attrs: &[TransactionAttribute],
    script: &[u8],
) -> Vec<u8> {
    let (mut buf, _) =
        serialize_unsigned_tx(nonce, sys_fee, net_fee, valid_until, signers, attrs, script);
    let mut w = BinaryWriter::new();
    let _ = w.write_var_int(signers.len() as u64);
    for _ in signers {
        let _ = w.write_var_bytes(&[]);
        let _ = w.write_var_bytes(&[OpCode::PUSHT.byte()]);
    }
    buf.extend_from_slice(&w.into_bytes());
    buf
}

pub(crate) fn build_pusht_tx_with_signers(
    nonce: u32,
    sys_fee: i64,
    net_fee: i64,
    valid_until: u32,
    signers: &[neo_protocol::payloads::Signer],
    attrs: &[TransactionAttribute],
    script: &[u8],
) -> Vec<u8> {
    let mut w = BinaryWriter::new();
    let _ = w.write_u8(0);
    let _ = w.write_u32(nonce);
    let _ = w.write_i64(sys_fee);
    let _ = w.write_i64(net_fee);
    let _ = w.write_u32(valid_until);
    let _ = w.write_var_int(signers.len() as u64);
    for signer in signers {
        let _ = signer.serialize(&mut w);
    }
    let _ = w.write_var_int(attrs.len() as u64);
    for attr in attrs {
        let _ = attr.serialize(&mut w);
    }
    let _ = w.write_var_bytes(script);
    let _ = w.write_var_int(signers.len() as u64);
    for _ in signers {
        let _ = w.write_var_bytes(&[]);
        let _ = w.write_var_bytes(&[OpCode::PUSHT.byte()]);
    }
    w.into_bytes()
}

fn build_signed_tx(
    priv_key: &[u8; 32],
    nonce: u32,
    sys_fee: i64,
    net_fee: i64,
    valid_until: u32,
    scope: WitnessScope,
    attrs: &[TransactionAttribute],
    script: &[u8],
) -> (Vec<u8>, UInt256) {
    let (_, ver, acct) = account_from_priv(priv_key);
    let (mut buf, hash_le) = serialize_unsigned_tx(
        nonce,
        sys_fee,
        net_fee,
        valid_until,
        &[(acct, scope)],
        attrs,
        script,
    );
    let mut sign_data = Vec::with_capacity(4 + 32);
    sign_data.extend_from_slice(&ORACLE_NETWORK_MAGIC.to_le_bytes());
    sign_data.extend_from_slice(&hash_le);
    let sig = Secp256r1Crypto::sign(&sign_data, priv_key).expect("sign tx");
    let mut inv_sb = ScriptBuilder::new();
    inv_sb.emit_push_byte_array(&sig);
    let inv = inv_sb.to_array();
    let mut w = BinaryWriter::new();
    let _ = w.write_var_int(1);
    let _ = w.write_var_bytes(&inv);
    let _ = w.write_var_bytes(&ver);
    buf.extend_from_slice(&w.into_bytes());
    (buf, UInt256::from_bytes(&hash_le).expect("tx hash"))
}

pub(crate) fn build_transfer_script(
    asset: &UInt160,
    from: &UInt160,
    to: &UInt160,
    amount: i64,
) -> Vec<u8> {
    let mut sb = ScriptBuilder::new();
    sb.emit_opcode(OpCode::PUSHNULL);
    sb.emit_push_int(amount);
    sb.emit_push_byte_array(&to.to_bytes());
    sb.emit_push_byte_array(&from.to_bytes());
    sb.emit_push_int(4);
    sb.emit_opcode(OpCode::PACK);
    sb.emit_push_int(i64::from(CallFlags::ALL.bits()));
    sb.emit_push_byte_array(b"transfer");
    sb.emit_push_byte_array(&asset.to_bytes());
    let _ = sb.emit_syscall("System.Contract.Call");
    sb.emit_opcode(OpCode::ASSERT);
    sb.emit_opcode(OpCode::RET);
    sb.to_array()
}

fn b64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    let mut i = 0usize;
    while i < input.len() {
        let b0 = input[i];
        let b1 = if i + 1 < input.len() { input[i + 1] } else { 0 };
        let b2 = if i + 2 < input.len() { input[i + 2] } else { 0 };
        let triple = (u32::from(b0) << 16) | (u32::from(b1) << 8) | u32::from(b2);
        out.push(TABLE[((triple >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3F) as usize] as char);
        if i + 1 < input.len() {
            out.push(TABLE[((triple >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if i + 2 < input.len() {
            out.push(TABLE[(triple & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        i += 3;
    }
    out
}

pub(crate) fn build_probe_contract_deploy_tx(bft: &UInt160, nonce: u32) -> (Vec<u8>, UInt160) {
    // Minimal contract exposing `mutate(key, val, del_key)` -> Put, Delete, FindWithStart.
    let mut code = ScriptBuilder::new();
    code.emit_opcode(OpCode::INITSLOT);
    code.emit_raw(&[0, 3]);
    code.emit_opcode(OpCode::LDARG1);
    code.emit_opcode(OpCode::LDARG0);
    let _ = code.emit_syscall("System.Storage.Local.Put");
    code.emit_opcode(OpCode::LDARG2);
    let _ = code.emit_syscall("System.Storage.Local.Delete");
    code.emit_push_int(0x04); // ValuesOnly
    code.emit_push_byte_array(b"");
    code.emit_opcode(OpCode::LDARG0);
    let _ = code.emit_syscall("System.Storage.Local.FindWithStart");
    code.emit_opcode(OpCode::DUP);
    let _ = code.emit_syscall("System.Iterator.Next");
    code.emit_opcode(OpCode::JMPIFNOT);
    code.emit_raw(&[8]);
    let _ = code.emit_syscall("System.Iterator.Value");
    code.emit_opcode(OpCode::RET);
    code.emit_opcode(OpCode::DROP);
    code.emit_opcode(OpCode::PUSHNULL);
    code.emit_opcode(OpCode::RET);
    let nef = NefFile::new("parity-fuzz".to_string(), code.to_array());
    let mut nef_w = BinaryWriter::new();
    let _ = nef.serialize(&mut nef_w);
    let nef_bytes = nef_w.into_bytes();

    let manifest = json!({
        "name": "FuzzProbe",
        "groups": [],
        "features": {},
        "supportedstandards": [],
        "abi": {
            "methods": [{
                "name": "mutate",
                "parameters": [
                    { "name": "key", "type": "ByteArray" },
                    { "name": "val", "type": "ByteArray" },
                    { "name": "delKey", "type": "ByteArray" }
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
    });
    let manifest_bytes = serde_json::to_vec(&manifest).expect("manifest json");
    let contract_hash = neo_execution::contract_state::ContractState::calculate_hash(
        bft,
        nef.checksum,
        "FuzzProbe",
    );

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
        1_200_000_000,
        500_000,
        100,
        &[(*bft, WitnessScope::CALLED_BY_ENTRY)],
        &[],
        &sb.to_array(),
    );
    (tx, contract_hash)
}

fn target_vm_cfg_and_compounds(
    u: &mut Unstructured<'_>,
    bitmap: &CoverageBitmap,
) -> FuzzExecOutcome {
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
        OpCode::REMOVE,
        OpCode::CLEARITEMS,
        OpCode::HASKEY,
        OpCode::KEYS,
        OpCode::VALUES,
        OpCode::PACK,
        OpCode::PACKSTRUCT,
        OpCode::PACKMAP,
        OpCode::CAT,
        OpCode::SUBSTR,
        OpCode::LEFT,
        OpCode::RIGHT,
        OpCode::MEMCPY,
        OpCode::ASSERT,
        OpCode::THROW,
    ];
    const STACK_TYPES: &[u8] = &[0x00, 0x20, 0x21, 0x28, 0x30, 0x40, 0x41, 0x48];

    let hardfork = pick_hardfork(u);
    let mut script_bytes = Vec::with_capacity(80);
    let mode = u.int_in_range(0u8..=5).unwrap_or(0);
    match mode {
        0 => {
            // Structured TRY/CATCH: CATCH returns the caught exception item directly
            // on `result_stack` so L2 exception text & catchability diffs escape `<FAULT>`.
            let body = build_random_body(u, ARITH_AND_STACK, 10, STACK_TYPES);
            let catch_off = (5 + body.len()) as u8;
            script_bytes.push(OpCode::TRY.byte());
            script_bytes.push(catch_off);
            script_bytes.push(0);
            script_bytes.extend_from_slice(&body);
            script_bytes.push(OpCode::ENDTRY.byte());
            script_bytes.push(3);
            script_bytes.push(OpCode::RET.byte()); // catch handler: leave exception on stack
            script_bytes.push(OpCode::RET.byte()); // normal exit
        }
        5 => {
            // Two-level nested TRY/CATCH/FINALLY where FINALLY mutates local0 or throws.
            let body = build_random_body(u, ARITH_AND_STACK, 6, STACK_TYPES);
            let throw_in_finally = u.arbitrary::<bool>().unwrap_or(false);
            let mut inner = Vec::with_capacity(body.len() + 14);
            inner.push(OpCode::TRY.byte());
            inner.push((5 + body.len()) as u8);
            inner.push((6 + body.len()) as u8);
            inner.extend_from_slice(&body);
            inner.push(OpCode::ENDTRY.byte());
            inner.push(3);
            inner.push(OpCode::ENDTRY.byte()); // catch: propagate via ENDTRY
            inner.push(2);
            if throw_in_finally {
                inner.push(OpCode::PUSH1.byte());
                inner.push(OpCode::THROW.byte());
            } else {
                inner.push(OpCode::PUSH7.byte());
                inner.push(OpCode::STLOC0.byte());
                inner.push(OpCode::ENDFINALLY.byte());
            }
            let outer_catch = (5 + inner.len()) as u8;
            script_bytes.extend_from_slice(&[
                OpCode::INITSLOT.byte(),
                1,
                0,
                OpCode::PUSH0.byte(),
                OpCode::STLOC0.byte(),
            ]);
            script_bytes.push(OpCode::TRY.byte());
            script_bytes.push(outer_catch);
            script_bytes.push(0);
            script_bytes.extend_from_slice(&inner);
            script_bytes.push(OpCode::ENDTRY.byte());
            script_bytes.push(3);
            script_bytes.push(OpCode::RET.byte()); // outer catch returns exception item
            script_bytes.push(OpCode::LDLOC0.byte());
            script_bytes.push(OpCode::RET.byte());
        }
        1 => {
            // Leading INITSLOT + bounded countdown loop.
            let locals = u.int_in_range(2u8..=4).unwrap_or(2);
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
        }
        2 => {
            // BigInt / shift / buffer slice & copy edge probes.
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
                let slice_op = match u.int_in_range(0u8..=3).unwrap_or(0) {
                    0 => OpCode::LEFT,
                    1 => OpCode::RIGHT,
                    _ => OpCode::CAT,
                };
                if slice_op == OpCode::CAT {
                    script_bytes.push(OpCode::DUP.byte());
                    script_bytes.push(OpCode::CAT.byte());
                } else {
                    script_bytes.push(OpCode::PUSHINT8.byte());
                    script_bytes.push(u.int_in_range(0u8..=buf_len).unwrap_or(1));
                    script_bytes.push(slice_op.byte());
                }
            }
            script_bytes.push(OpCode::RET.byte());
        }
        3 => {
            script_bytes.extend_from_slice(&build_random_body(u, ARITH_AND_STACK, 16, STACK_TYPES));
            script_bytes.push(OpCode::RET.byte());
        }
        _ => {
            // Static slots + CALL + INITSLOT(locals, args) + LDARG/STARG/LDSFLD/STSFLD.
            let s_val = u.int_in_range(0u8..=16).unwrap_or(3);
            let a_val = u.int_in_range(0u8..=16).unwrap_or(5);
            let locals = u.int_in_range(1u8..=3).unwrap_or(1);
            script_bytes.extend_from_slice(&[
                OpCode::INITSSLOT.byte(),
                1,
                OpCode::PUSH0.byte() + s_val,
                OpCode::STSFLD0.byte(),
                OpCode::PUSH0.byte() + a_val,
                OpCode::CALL.byte(),
                3, // jump to sub right after RET
                OpCode::RET.byte(),
                OpCode::INITSLOT.byte(),
                locals,
                1,
                OpCode::LDARG0.byte(),
                OpCode::LDSFLD0.byte(),
                OpCode::ADD.byte(),
                OpCode::STLOC0.byte(),
                OpCode::LDLOC0.byte(),
                OpCode::RET.byte(),
            ]);
        }
    }

    let mut new_cov = bitmap.record_edge(0x101, hardfork.len() as u64, 1);
    let mut prev = 0x100u64 ^ u64::from(mode);
    for &b in &script_bytes {
        new_cov |= bitmap.record_edge(prev, u64::from(b), 1);
        prev = u64::from(b);
    }

    let internal_bug = None;
    let script = Script::new_relaxed(script_bytes.clone());
    let mut engine = ExecutionEngine::new(None);
    let _ = engine.load_script(script, -1, 0);
    let interp_state = engine.execute();
    // Real state-machine transition edges: terminal state, instruction count bucket, result depth.
    new_cov |= bitmap.record_edge(0xCAFE, interp_state as u64, 1);
    new_cov |= bitmap.record_edge(0xCAFF, engine.instructions_executed.min(1024) / 8, 1);
    new_cov |= bitmap.record_edge(0xCB00, engine.result_stack().len() as u64, 1);

    FuzzExecOutcome {
        new_coverage: new_cov,
        internal_bug,
        oracle_req: Some(json!({
            "op": "exec_script",
            "hardfork": hardfork,
            "gas_limit": 20_000_000_000i64,
            "script_hex": hex::encode(script_bytes),
        })),
    }
}

fn build_random_body(
    u: &mut Unstructured<'_>,
    ops: &[OpCode],
    max_len: usize,
    stack_types: &[u8],
) -> Vec<u8> {
    let pushes = u.int_in_range(2usize..=4).unwrap_or(2);
    let mut out = Vec::with_capacity(max_len + pushes + 6);
    for _ in 0..pushes {
        out.push(ops[u.int_in_range(0usize..=8).unwrap_or(2)].byte());
    }
    let body_len = u.int_in_range(1usize..=max_len).unwrap_or(4);
    for _ in 0..body_len {
        let special = u.int_in_range(0u8..=15).unwrap_or(15);
        if special == 0 {
            out.push(OpCode::CONVERT.byte());
            out.push(
                stack_types[u
                    .int_in_range(0usize..=(stack_types.len() - 1))
                    .unwrap_or(0)],
            );
        } else if special == 1 {
            out.push(OpCode::ISTYPE.byte());
            out.push(
                stack_types[u
                    .int_in_range(0usize..=(stack_types.len() - 1))
                    .unwrap_or(0)],
            );
        } else {
            out.push(ops[u.int_in_range(0usize..=(ops.len() - 1)).unwrap_or(0)].byte());
        }
    }
    out
}

fn gen_json_ast(u: &mut Unstructured<'_>, depth: u8) -> String {
    if depth == 0 {
        return match u.int_in_range(0u8..=7).unwrap_or(0) {
            0 => "null".to_string(),
            1 => "true".to_string(),
            2 => "false".to_string(),
            3 => "-0".to_string(),
            4 => "1e999".to_string(),
            5 => u.arbitrary::<i64>().unwrap_or(42).to_string(),
            6 => "\"\\uD800\"".to_string(),
            _ => "\"hello\\u0000world\"".to_string(),
        };
    }
    match u.int_in_range(0u8..=4).unwrap_or(0) {
        0 => {
            let n = u.int_in_range(0usize..=3).unwrap_or(1);
            let mut items = Vec::with_capacity(n);
            for _ in 0..n {
                items.push(gen_json_ast(u, depth - 1));
            }
            format!("[{}]", items.join(","))
        }
        1 => {
            const KEYS: &[&str] = &["a", "b", "c", "x", "k", "a"];
            let n = u.int_in_range(0usize..=3).unwrap_or(1);
            let mut pairs = Vec::with_capacity(n);
            for _ in 0..n {
                let k = KEYS[u.int_in_range(0usize..=(KEYS.len() - 1)).unwrap_or(0)];
                pairs.push(format!("\"{k}\":{}", gen_json_ast(u, depth - 1)));
            }
            format!("{{{}}}", pairs.join(","))
        }
        2 => format!("/*c*/{}", gen_json_ast(u, depth - 1)),
        3 => format!("\u{feff}{}", gen_json_ast(u, depth - 1)),
        _ => gen_json_ast(u, 0),
    }
}

fn target_stdlib_crypto_json(u: &mut Unstructured<'_>, bitmap: &CoverageBitmap) -> FuzzExecOutcome {
    let depth = u.int_in_range(0u8..=3).unwrap_or(2);
    let mut s = gen_json_ast(u, depth);
    // Occasional syntax mutation (trailing comma / truncation / bad byte).
    let mut_kind = u.int_in_range(0u8..=4).unwrap_or(0);
    if mut_kind == 0 && s.len() > 2 {
        s.pop();
    } else if mut_kind == 1 {
        s.push(',');
    } else if mut_kind == 2 {
        s.push((b' ' + (u.arbitrary::<u8>().unwrap_or(0) % 90)) as char);
    }
    let mut new_cov = bitmap.record_edge(0x200, u64::from(mut_kind), 1);

    let sub = u.int_in_range(0u8..=2).unwrap_or(0);
    if sub == 0 {
        const PATHS: &[&str] = &[
            "$.a",
            "$.a[*]",
            "$..c",
            "$[0,1]",
            "$[-1:]",
            "$.*",
            "$.a.b",
            "$[?(@.x>0)]",
            "",
            "$.missing",
        ];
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

    let hardfork = pick_hardfork(u);
    let mut sb = ScriptBuilder::new();
    let rand_bytes = |u: &mut Unstructured<'_>, max: usize| -> Vec<u8> {
        let len = u.int_in_range(0usize..=max).unwrap_or(4);
        let mut b = vec![0u8; len];
        for x in &mut b {
            *x = u.arbitrary().unwrap_or(0xAB);
        }
        b
    };

    let (contract_hash, method, arg_count) = if sub == 1 {
        let stdlib_hash = NativeContract::hash(&StdLib::new());
        let choice = u.int_in_range(0u8..=13).unwrap_or(0);
        new_cov |= bitmap.record_edge(0x220, u64::from(choice), 1);
        match choice {
            0 => {
                sb.emit_push_byte_array(s.as_bytes());
                (stdlib_hash, "jsonDeserialize", 1)
            }
            1 => {
                let v = u.arbitrary::<i64>().unwrap_or(7);
                sb.emit_push_int(v);
                (stdlib_hash, "jsonSerialize", 1)
            }
            2 => {
                sb.emit_push_byte_array(&rand_bytes(u, 16));
                (stdlib_hash, "serialize", 1)
            }
            3 => {
                sb.emit_push_byte_array(&rand_bytes(u, 16));
                (stdlib_hash, "deserialize", 1)
            }
            4 => {
                let base = if u.arbitrary::<bool>().unwrap_or(false) {
                    16
                } else {
                    10
                };
                sb.emit_push_int(base);
                sb.emit_push_int(u.arbitrary::<i64>().unwrap_or(-42));
                (stdlib_hash, "itoa", 2)
            }
            5 => {
                let base = if u.arbitrary::<bool>().unwrap_or(false) {
                    16
                } else {
                    10
                };
                sb.emit_push_int(base);
                let num = if base == 16 { "7fff" } else { "-12345" };
                sb.emit_push_byte_array(num.as_bytes());
                (stdlib_hash, "atoi", 2)
            }
            6 => {
                sb.emit_push_byte_array(&rand_bytes(u, 16));
                (stdlib_hash, "base64Encode", 1)
            }
            7 => {
                sb.emit_push_byte_array(b"SGVsbG8td29ybGQ=");
                (stdlib_hash, "base64Decode", 1)
            }
            8 => {
                sb.emit_push_byte_array(&rand_bytes(u, 16));
                (stdlib_hash, "base64UrlEncode", 1)
            }
            9 => {
                sb.emit_push_byte_array(b"SGVsbG8td29ybGQ");
                (stdlib_hash, "base64UrlDecode", 1)
            }
            10 => {
                sb.emit_push_byte_array(&rand_bytes(u, 16));
                (stdlib_hash, "base58CheckEncode", 1)
            }
            11 => {
                let needle = rand_bytes(u, 3);
                let hay = rand_bytes(u, 12);
                sb.emit_push_int(0);
                sb.emit_push_byte_array(&needle);
                sb.emit_push_byte_array(&hay);
                (stdlib_hash, "memorySearch", 3)
            }
            12 => {
                sb.emit_push_byte_array(b",");
                sb.emit_push_byte_array(b"a,b,,c");
                (stdlib_hash, "stringSplit", 2)
            }
            _ => {
                sb.emit_push_byte_array(s.as_bytes());
                (stdlib_hash, "strLen", 1)
            }
        }
    } else {
        let crypto_hash = NativeContract::hash(&CryptoLib::new());
        let choice = u.int_in_range(0u8..=7).unwrap_or(0);
        new_cov |= bitmap.record_edge(0x230, u64::from(choice), 1);
        match choice {
            0 => {
                sb.emit_push_byte_array(&rand_bytes(u, 24));
                (crypto_hash, "sha256", 1)
            }
            1 => {
                sb.emit_push_byte_array(&rand_bytes(u, 24));
                (crypto_hash, "ripemd160", 1)
            }
            2 => {
                sb.emit_push_int(i64::from(u.arbitrary::<u32>().unwrap_or(0)));
                sb.emit_push_byte_array(&rand_bytes(u, 24));
                (crypto_hash, "murmur32", 2)
            }
            3 => {
                sb.emit_push_byte_array(&rand_bytes(u, 24));
                (crypto_hash, "keccak256", 1)
            }
            4 | 5 => {
                let msg = rand_bytes(u, 16);
                let priv_k = [0x33u8; 32];
                let (pub_k, mut sig, curve) = if choice == 4 {
                    let p = Secp256r1Crypto::derive_public_key(&priv_k).expect("r1 pub");
                    let sg = Secp256r1Crypto::sign(&msg, &priv_k)
                        .expect("r1 sig")
                        .to_vec();
                    (p, sg, 23i64)
                } else {
                    let p = Secp256k1Crypto::derive_public_key(&priv_k)
                        .expect("k1 pub")
                        .to_vec();
                    let sg = Secp256k1Crypto::sign(&msg, &priv_k)
                        .expect("k1 sig")
                        .to_vec();
                    (p, sg, 22i64)
                };
                if u.arbitrary::<bool>().unwrap_or(false) && !sig.is_empty() {
                    sig[0] ^= 0x01;
                }
                sb.emit_push_int(curve);
                sb.emit_push_byte_array(&sig);
                sb.emit_push_byte_array(&pub_k);
                sb.emit_push_byte_array(&msg);
                (crypto_hash, "verifyWithECDsa", 4)
            }
            6 => {
                let msg = rand_bytes(u, 32);
                let sig = rand_bytes(u, 65);
                sb.emit_push_byte_array(&sig);
                sb.emit_push_byte_array(&msg);
                (crypto_hash, "recoverSecp256K1", 2)
            }
            _ => {
                sb.emit_push_byte_array(&rand_bytes(u, 48));
                (crypto_hash, "bls12381Deserialize", 1)
            }
        }
    };

    sb.emit_push_int(arg_count);
    sb.emit_opcode(OpCode::PACK);
    sb.emit_push_int(i64::from(CallFlags::ALL.bits()));
    sb.emit_push_byte_array(method.as_bytes());
    sb.emit_push_byte_array(&contract_hash.to_bytes());
    let _ = sb.emit_syscall("System.Contract.Call");
    sb.emit_opcode(OpCode::RET);

    FuzzExecOutcome {
        new_coverage: new_cov,
        internal_bug: None,
        oracle_req: Some(json!({
            "op": "exec_script",
            "hardfork": hardfork,
            "gas_limit": 20_000_000_000i64,
            "script_hex": hex::encode(sb.to_array()),
        })),
    }
}

fn target_stateful_multiblock(
    u: &mut Unstructured<'_>,
    bitmap: &CoverageBitmap,
) -> FuzzExecOutcome {
    let bft = oracle_bft_account();
    let gas_hash = GasToken::contract_hash();
    let neo_hash = NeoToken::contract_hash();
    let users: [UInt160; 4] = [
        UInt160::from_bytes(&[0xA1; 20]).expect("u0"),
        UInt160::from_bytes(&[0xA2; 20]).expect("u1"),
        UInt160::from_bytes(&[0xA3; 20]).expect("u2"),
        UInt160::from_bytes(&[0xA4; 20]).expect("u3"),
    ];
    let n_blocks = u.int_in_range(2usize..=5).unwrap_or(3);
    let mut blocks = Vec::with_capacity(n_blocks);
    let mut prev_ts = DEFAULT_TIMESTAMP_MS;
    let mut nonce = u.int_in_range(1u32..=10_000).unwrap_or(1);
    let mut new_cov = bitmap.record_edge(0x300, n_blocks as u64, 1);

    // Block 1: deploy StorageProbe contract and fund user accounts.
    let (deploy_tx, probe_hash) = build_probe_contract_deploy_tx(&bft, nonce);
    nonce = nonce.wrapping_add(1);
    let fund_gas = build_transfer_script(&gas_hash, &bft, &users[0], 10_000_000_000);
    let fund_tx = build_pusht_tx(
        nonce,
        100_000_000,
        500_000,
        100,
        &[(bft, WitnessScope::CALLED_BY_ENTRY)],
        &[],
        &fund_gas,
    );
    nonce = nonce.wrapping_add(1);
    prev_ts += u.int_in_range(5_000u64..=20_000).unwrap_or(15_000);
    blocks.push(json!({
        "block_index": 1u32,
        "timestamp": prev_ts,
        "primary_index": u.int_in_range(0u8..=6).unwrap_or(0),
        "txs": [hex::encode(deploy_tx), hex::encode(fund_tx)],
    }));

    let keys: [&[u8]; 4] = [b"k0", b"k1", b"k2", b"k3"];
    for i in 1..n_blocks {
        prev_ts += u.int_in_range(1_000u64..=30_000).unwrap_or(15_000);
        let primary = u.int_in_range(0u8..=6).unwrap_or(0);
        let tx_count = u.int_in_range(1usize..=4).unwrap_or(2);
        let mut txs = Vec::with_capacity(tx_count);
        for _ in 0..tx_count {
            let kind = u.int_in_range(0u8..=3).unwrap_or(0);
            new_cov |= bitmap.record_edge(0x310 + i as u64, u64::from(kind), 1);
            let tx = match kind {
                0 => {
                    // Storage.Local.Put + Delete + FindWithStart inside deployed contract.
                    let k = keys[u.int_in_range(0usize..=3).unwrap_or(0)];
                    let dk = keys[u.int_in_range(0usize..=3).unwrap_or(1)];
                    let val = [u.arbitrary::<u8>().unwrap_or(0x42); 4];
                    let mut sb = ScriptBuilder::new();
                    sb.emit_push_byte_array(dk);
                    sb.emit_push_byte_array(&val);
                    sb.emit_push_byte_array(k);
                    sb.emit_push_int(3);
                    sb.emit_opcode(OpCode::PACK);
                    sb.emit_push_int(i64::from(CallFlags::ALL.bits()));
                    sb.emit_push_byte_array(b"mutate");
                    sb.emit_push_byte_array(&probe_hash.to_bytes());
                    let _ = sb.emit_syscall("System.Contract.Call");
                    sb.emit_opcode(OpCode::RET);
                    build_pusht_tx(
                        nonce,
                        100_000_000,
                        200_000,
                        100,
                        &[(bft, WitnessScope::CALLED_BY_ENTRY)],
                        &[],
                        &sb.to_array(),
                    )
                }
                1 => {
                    let to = &users[u.int_in_range(0usize..=3).unwrap_or(0)];
                    let amt = i64::from(u.int_in_range(1u32..=100_000).unwrap_or(10));
                    let script = build_transfer_script(&gas_hash, &bft, to, amt);
                    build_pusht_tx(
                        nonce,
                        100_000_000,
                        200_000,
                        100,
                        &[(bft, WitnessScope::CALLED_BY_ENTRY)],
                        &[],
                        &script,
                    )
                }
                2 => {
                    let to = &users[u.int_in_range(0usize..=3).unwrap_or(1)];
                    let amt = i64::from(u.int_in_range(1u32..=10).unwrap_or(1));
                    let script = build_transfer_script(&neo_hash, &bft, to, amt);
                    build_pusht_tx(
                        nonce,
                        100_000_000,
                        200_000,
                        100,
                        &[(bft, WitnessScope::CALLED_BY_ENTRY)],
                        &[],
                        &script,
                    )
                }
                _ => {
                    // User-to-user transfer or NEO vote probe.
                    let to = &users[u.int_in_range(1usize..=3).unwrap_or(2)];
                    let script = build_transfer_script(&gas_hash, &users[0], to, 1_000);
                    build_pusht_tx(
                        nonce,
                        100_000_000,
                        200_000,
                        100,
                        &[(users[0], WitnessScope::CALLED_BY_ENTRY)],
                        &[],
                        &script,
                    )
                }
            };
            nonce = nonce.wrapping_add(1);
            txs.push(hex::encode(tx));
        }
        blocks.push(json!({
            "block_index": (i + 1) as u32,
            "timestamp": prev_ts,
            "primary_index": primary,
            "txs": txs,
        }));
    }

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

fn target_mpt_trie_and_proofs(
    u: &mut Unstructured<'_>,
    bitmap: &CoverageBitmap,
) -> FuzzExecOutcome {
    let op_count = u.int_in_range(4usize..=24).unwrap_or(10);
    let mut entries: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
    let mut new_cov = false;
    let shared_prefixes: &[&[u8]] = &[&[0xAA], &[0xAA, 0x10], &[0xAA, 0x1F], &[0xAB], &[0x00]];
    for i in 0..op_count {
        let p = shared_prefixes[u
            .int_in_range(0usize..=(shared_prefixes.len() - 1))
            .unwrap_or(0)];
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
    if let Some(ref s) = bu_hash {
        new_cov |= bitmap.record_edge(0x410, s.nodes_written as u64, 1);
        new_cov |= bitmap.record_edge(0x411, s.leaf_count as u64, 1);
    }
    if let Some(ref s) = bu_path {
        new_cov |= bitmap.record_edge(0x412, s.nodes_written as u64, 1);
    }
    let bu_root = bu_hash.and_then(|s| s.root_hash);
    let path_root = bu_path.and_then(|s| s.root_hash);

    if inc_root != bu_root || inc_root != path_root {
        internal_bug = Some(format!(
            "MPT mismatch: inc={inc_root:?} hash_bu={bu_root:?} path_bu={path_root:?}"
        ));
    } else if entries.len().trailing_zeros() >= 4
        && entries
            .first_key_value()
            .is_some_and(|(k, _)| k.last().is_some_and(|b| b.trailing_zeros() >= 5))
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
            internal_bug =
                Some("MDBX put/get roundtrip mismatch in mpt_trie_and_proofs".to_string());
        }
    }

    // Build a real 2..=4 block chain deploying FuzzProbe and mutating shared-prefix keys
    // so `state_rpc_batch` tests `getstate`, `getproof`, `findstates`, and 6-way `verifyproof`.
    let bft = oracle_bft_account();
    let mut nonce = u.int_in_range(1u32..=50_000).unwrap_or(1);
    let (deploy_tx, probe_hash) = build_probe_contract_deploy_tx(&bft, nonce);
    nonce = nonce.wrapping_add(1);
    let mut blocks = vec![json!({
        "block_index": 1u32,
        "timestamp": DEFAULT_TIMESTAMP_MS + 15_000,
        "primary_index": 0,
        "txs": [hex::encode(deploy_tx)],
    })];
    let n_mut_blocks = u.int_in_range(1usize..=3).unwrap_or(2);
    let mut last_key = vec![0xAAu8, 0x10u8, 0x01u8];
    let mut prev_ts = DEFAULT_TIMESTAMP_MS + 15_000;
    let probe_prefixes: &[&[u8]] = &[
        &[0xAA, 0x10, 0x01],
        &[0xAA, 0x10, 0x02],
        &[0xAA, 0x1F, 0x03],
        &[0xAA, 0x20, 0x04],
    ];
    for bi in 0..n_mut_blocks {
        prev_ts += 15_000;
        let k = probe_prefixes[u
            .int_in_range(0usize..=(probe_prefixes.len() - 1))
            .unwrap_or(bi % probe_prefixes.len())];
        let dk = probe_prefixes[u
            .int_in_range(0usize..=(probe_prefixes.len() - 1))
            .unwrap_or((bi + 1) % probe_prefixes.len())];
        last_key = k.to_vec();
        let val = [u.arbitrary::<u8>().unwrap_or(0x5A); 4];
        let mut sb = ScriptBuilder::new();
        sb.emit_push_byte_array(dk);
        sb.emit_push_byte_array(&val);
        sb.emit_push_byte_array(k);
        sb.emit_push_int(3);
        sb.emit_opcode(OpCode::PACK);
        sb.emit_push_int(i64::from(CallFlags::ALL.bits()));
        sb.emit_push_byte_array(b"mutate");
        sb.emit_push_byte_array(&probe_hash.to_bytes());
        let _ = sb.emit_syscall("System.Contract.Call");
        sb.emit_opcode(OpCode::RET);
        let tx = build_pusht_tx(
            nonce,
            200_000_000,
            200_000,
            100,
            &[(bft, WitnessScope::CALLED_BY_ENTRY)],
            &[],
            &sb.to_array(),
        );
        nonce = nonce.wrapping_add(1);
        blocks.push(json!({
            "block_index": (bi + 2) as u32,
            "timestamp": prev_ts,
            "primary_index": (bi + 1) % 7,
            "txs": [hex::encode(tx)],
        }));
    }
    let tip = blocks.len();
    let root_ref = format!("$ROOT:{tip}");
    let probe_display = probe_hash.to_string();
    let find_prefix_b64 = b64_encode(&[0xAA]);
    let key_b64 = b64_encode(&last_key);

    FuzzExecOutcome {
        new_coverage: new_cov,
        internal_bug,
        oracle_req: Some(json!({
            "op": "state_rpc_batch",
            "hardfork": "huyao",
            "blocks": blocks,
            "calls": [
                { "method": "getstateheight", "params": [] },
                { "method": "getstateroot", "params": [tip] },
                { "method": "getstate", "params": [root_ref, probe_display, key_b64] },
                { "method": "getproof", "params": [root_ref, probe_display, key_b64] },
                { "method": "findstates", "params": [root_ref, probe_display, find_prefix_b64, "", 2] },
            ],
        })),
    }
}

fn sorted_consensus_validators() -> Vec<([u8; 32], Vec<u8>, Vec<u8>, UInt160)> {
    static VALS: OnceLock<Vec<([u8; 32], Vec<u8>, Vec<u8>, UInt160)>> = OnceLock::new();
    VALS.get_or_init(|| {
        let mut entries = Vec::with_capacity(7);
        for i in 0u8..7 {
            let priv_k = [i + 1; 32];
            let (pub_k, ver, acct) = account_from_priv(&priv_k);
            entries.push((priv_k, pub_k, ver, acct));
        }
        // Match Neo C# ECPoint.CompareTo order: X coordinate bytes then Y parity.
        entries.sort_by(|a, b| a.1[1..].cmp(&b.1[1..]).then_with(|| a.1[0].cmp(&b.1[0])));
        entries
    })
    .clone()
}

fn sign_dbft_extensible(
    priv_k: &[u8; 32],
    ver: &[u8],
    acct: &UInt160,
    block_index: u32,
    data: &[u8],
) -> (Vec<u8>, [u8; 32]) {
    let mut w = BinaryWriter::new();
    let _ = w.write_var_bytes(b"dBFT");
    let _ = w.write_u32(0);
    let _ = w.write_u32(block_index);
    let _ = w.write_bytes(&acct.to_bytes());
    let _ = w.write_var_bytes(data);
    let unsigned = w.into_bytes();
    let ext_hash = Crypto::sha256(&unsigned);
    let mut sign_data = Vec::with_capacity(4 + 32);
    sign_data.extend_from_slice(&ORACLE_NETWORK_MAGIC.to_le_bytes());
    sign_data.extend_from_slice(&ext_hash);
    let sig = Secp256r1Crypto::sign(&sign_data, priv_k).expect("sign dbft");
    let mut inv_sb = ScriptBuilder::new();
    inv_sb.emit_push_byte_array(&sig);
    let inv = inv_sb.to_array();
    let mut full = unsigned;
    let mut ww = BinaryWriter::new();
    let _ = ww.write_u8(1);
    let _ = ww.write_var_bytes(&inv);
    let _ = ww.write_var_bytes(ver);
    full.extend_from_slice(&ww.into_bytes());
    (full, ext_hash)
}

fn consensus_body(
    msg_type: u8,
    block_index: u32,
    validator_index: u8,
    view_number: u8,
    body: &[u8],
) -> Vec<u8> {
    let mut data = Vec::with_capacity(7 + body.len());
    data.push(msg_type);
    data.extend_from_slice(&block_index.to_le_bytes());
    data.push(validator_index);
    data.push(view_number);
    data.extend_from_slice(body);
    data
}

fn target_dbft_mixed_mesh(u: &mut Unstructured<'_>, bitmap: &CoverageBitmap) -> FuzzExecOutcome {
    let vals = sorted_consensus_validators();
    let privkeys: Vec<String> = vals.iter().map(|(pk, _, _, _)| hex::encode(pk)).collect();
    let standby_points: Vec<ECPoint> = vals
        .iter()
        .map(|(_, pk, _, _)| ECPoint::from_bytes_with_curve(ECCurve::secp256r1(), pk).expect("ec"))
        .collect();
    let mut settings = ProtocolSettings::default_settings();
    settings.network = ORACLE_NETWORK_MAGIC;
    settings.standby_committee = standby_points;
    settings.validators_count = 7;
    settings.milliseconds_per_block = 15_000;
    settings.hardforks.clear();
    settings.hardforks.insert(Hardfork::HfAspidochelone, 0);
    let genesis_hash_le = create_genesis_block(&settings).hash().to_array();

    let steps_len = u.int_in_range(3usize..=10).unwrap_or(6);
    let my_idx = u.int_in_range(0u8..=6).unwrap_or(0);
    let start_ts = DEFAULT_TIMESTAMP_MS;
    let mut ts = start_ts;
    let mut last_prep_hash = genesis_hash_le;
    let mut cached_payloads: Vec<String> = Vec::new();
    let mut steps = Vec::with_capacity(steps_len);
    let mut new_cov = bitmap.record_edge(0x500, u64::from(my_idx), 1);

    for _ in 0..steps_len {
        let choice = u.int_in_range(0u8..=8).unwrap_or(0);
        new_cov |= bitmap.record_edge(0x501, u64::from(choice), 1);
        match choice {
            0 => {
                ts += u.int_in_range(500u64..=20_000).unwrap_or(15_000);
                steps.push(json!({ "action": "set_time", "timestamp": ts }));
            }
            1 => {
                // Advance past Commit's `extend_timer_by_factor(4)` (42s at 15s block time)
                // so timer ticks match C#'s direct `OnTimer` dispatch.
                ts += u.int_in_range(45_000u64..=65_000).unwrap_or(50_000);
                steps.push(json!({ "action": "timer", "timestamp": ts }));
            }
            2 => {
                // Signed PrepareRequest from primary for selected view.
                let view = u.int_in_range(0u8..=2).unwrap_or(0);
                let primary = ((1u32 + u32::from(view)) % 7) as usize;
                let (pk, _, ver, acct) = &vals[primary];
                let mut body = Vec::with_capacity(4 + 32 + 16 + 1);
                body.extend_from_slice(&0u32.to_le_bytes());
                body.extend_from_slice(&genesis_hash_le);
                body.extend_from_slice(&ts.to_le_bytes());
                body.extend_from_slice(&u.arbitrary::<u64>().unwrap_or(42).to_le_bytes());
                body.push(0); // 0 txs
                let data = consensus_body(0x20, 1, primary as u8, view, &body);
                let (wire, prep_hash) = sign_dbft_extensible(pk, ver, acct, 1, &data);
                last_prep_hash = prep_hash;
                let ph = hex::encode(wire);
                cached_payloads.push(ph.clone());
                steps.push(json!({ "action": "message", "payload_hex": ph }));
            }
            3 => {
                // Signed PrepareResponse referencing last PrepareRequest hash.
                let v_idx = u.int_in_range(0usize..=6).unwrap_or(1);
                let view = u.int_in_range(0u8..=2).unwrap_or(0);
                let (pk, _, ver, acct) = &vals[v_idx];
                let data = consensus_body(0x21, 1, v_idx as u8, view, &last_prep_hash);
                let (wire, _) = sign_dbft_extensible(pk, ver, acct, 1, &data);
                let ph = hex::encode(wire);
                cached_payloads.push(ph.clone());
                steps.push(json!({ "action": "message", "payload_hex": ph }));
            }
            4 => {
                // Signed ChangeView.
                let v_idx = u.int_in_range(0usize..=6).unwrap_or(2);
                let view = u.int_in_range(0u8..=1).unwrap_or(0);
                let reason = u.int_in_range(0u8..=3).unwrap_or(0);
                let (pk, _, ver, acct) = &vals[v_idx];
                let mut body = Vec::with_capacity(10);
                body.extend_from_slice(&ts.to_le_bytes());
                body.push(reason);
                body.push(0);
                let data = consensus_body(0x00, 1, v_idx as u8, view, &body);
                let (wire, _) = sign_dbft_extensible(pk, ver, acct, 1, &data);
                let ph = hex::encode(wire);
                cached_payloads.push(ph.clone());
                steps.push(json!({ "action": "message", "payload_hex": ph }));
            }
            5 => {
                // Signed Commit.
                let v_idx = u.int_in_range(0usize..=6).unwrap_or(3);
                let view = u.int_in_range(0u8..=1).unwrap_or(0);
                let (pk, _, ver, acct) = &vals[v_idx];
                let mut sign_data = Vec::with_capacity(4 + 32);
                sign_data.extend_from_slice(&ORACLE_NETWORK_MAGIC.to_le_bytes());
                sign_data.extend_from_slice(&last_prep_hash);
                let sig = Secp256r1Crypto::sign(&sign_data, pk).expect("commit sig");
                let data = consensus_body(0x30, 1, v_idx as u8, view, &sig);
                let (wire, _) = sign_dbft_extensible(pk, ver, acct, 1, &data);
                steps.push(json!({ "action": "message", "payload_hex": hex::encode(wire) }));
            }
            6 => {
                // Signed RecoveryRequest.
                let v_idx = u.int_in_range(0usize..=6).unwrap_or(4);
                let view = u.int_in_range(0u8..=1).unwrap_or(0);
                let (pk, _, ver, acct) = &vals[v_idx];
                let data = consensus_body(0x40, 1, v_idx as u8, view, &ts.to_le_bytes());
                let (wire, _) = sign_dbft_extensible(pk, ver, acct, 1, &data);
                steps.push(json!({ "action": "message", "payload_hex": hex::encode(wire) }));
            }
            7 if !cached_payloads.is_empty() => {
                // Duplicate replay of an earlier signed dBFT message.
                let idx = u
                    .int_in_range(0usize..=(cached_payloads.len() - 1))
                    .unwrap_or(0);
                steps.push(json!({ "action": "message", "payload_hex": cached_payloads[idx] }));
            }
            _ => steps.push(json!({ "action": "snapshot" })),
        }
    }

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
    let bft = oracle_bft_account();
    let gas_hash = GasToken::contract_hash();
    let priv1 = [0x11u8; 32];
    let priv2 = [0x22u8; 32];
    let (_, _, acct1) = account_from_priv(&priv1);
    let (_, _, acct2) = account_from_priv(&priv2);

    // Block 1 funds both real P-256 test accounts so mempool_sim tests pass balance & witness checks.
    let mut fund_sb = ScriptBuilder::new();
    for acct in [acct1, acct2] {
        fund_sb.emit_opcode(OpCode::PUSHNULL);
        fund_sb.emit_push_int(100_000_000_000);
        fund_sb.emit_push_byte_array(&acct.to_bytes());
        fund_sb.emit_push_byte_array(&bft.to_bytes());
        fund_sb.emit_push_int(4);
        fund_sb.emit_opcode(OpCode::PACK);
        fund_sb.emit_push_int(i64::from(CallFlags::ALL.bits()));
        fund_sb.emit_push_byte_array(b"transfer");
        fund_sb.emit_push_byte_array(&gas_hash.to_bytes());
        let _ = fund_sb.emit_syscall("System.Contract.Call");
        fund_sb.emit_opcode(OpCode::ASSERT);
    }
    fund_sb.emit_opcode(OpCode::RET);
    let fund_tx = build_pusht_tx(
        1,
        500_000_000,
        500_000,
        100,
        &[(bft, WitnessScope::CALLED_BY_ENTRY)],
        &[],
        &fund_sb.to_array(),
    );

    let max_txs = u.int_in_range(2u64..=10).unwrap_or(5);
    let n_steps = u.int_in_range(3usize..=8).unwrap_or(5);
    let mut steps = Vec::with_capacity(n_steps);
    let mut seen_txs: Vec<(String, UInt256)> = Vec::new();
    let mut block_candidates: Vec<(String, UInt256, Option<UInt256>)> = Vec::new();
    let mut persisted_hashes: std::collections::HashSet<UInt256> = std::collections::HashSet::new();
    let mut new_cov = bitmap.record_edge(0x600, max_txs, 1);

    for i in 0..n_steps {
        let kind = u.int_in_range(0u8..=7).unwrap_or(0);
        new_cov |= bitmap.record_edge(0x610, u64::from(kind), 1);
        match kind {
            0 | 1 => {
                // Valid funded P-256 signed tx with varied network/system fee.
                let signer = if kind == 0 { &priv1 } else { &priv2 };
                let net_fee = u.int_in_range(100_000i64..=5_000_000).unwrap_or(200_000);
                let sys_fee = u.int_in_range(0i64..=2_000_000).unwrap_or(100_000);
                let (raw, h) = build_signed_tx(
                    signer,
                    100 + i as u32,
                    sys_fee,
                    net_fee,
                    50,
                    WitnessScope::CALLED_BY_ENTRY,
                    &[],
                    &[OpCode::RET.byte()],
                );
                let hx = hex::encode(raw);
                seen_txs.push((hx.clone(), h));
                block_candidates.push((hx.clone(), h, None));
                steps.push(json!({ "action": "try_add", "tx_hex": hx }));
            }
            2 if !seen_txs.is_empty() => {
                // Conflicts / RBF attempt against a previously admitted tx.
                let target_idx = u.int_in_range(0usize..=(seen_txs.len() - 1)).unwrap_or(0);
                let conflict_hash = seen_txs[target_idx].1;
                let net_fee = u.int_in_range(500_000i64..=10_000_000).unwrap_or(5_000_000);
                let (raw, h) = build_signed_tx(
                    &priv1,
                    200 + i as u32,
                    100_000,
                    net_fee,
                    50,
                    WitnessScope::CALLED_BY_ENTRY,
                    &[TransactionAttribute::Conflicts(Conflicts::new(
                        conflict_hash,
                    ))],
                    &[OpCode::RET.byte()],
                );
                let hx = hex::encode(raw);
                seen_txs.push((hx.clone(), h));
                if !persisted_hashes.contains(&conflict_hash) {
                    block_candidates.push((hx.clone(), h, Some(conflict_hash)));
                }
                steps.push(json!({ "action": "try_add", "tx_hex": hx }));
            }
            3 if !seen_txs.is_empty() => {
                // Duplicate tx resubmission.
                let idx = u.int_in_range(0usize..=(seen_txs.len() - 1)).unwrap_or(0);
                steps.push(json!({ "action": "try_add", "tx_hex": seen_txs[idx].0 }));
            }
            4 => {
                // Expired or zero-fee or HighPriority policy rejection.
                let valid_until = if u.arbitrary::<bool>().unwrap_or(false) {
                    1
                } else {
                    50
                };
                let net_fee = if valid_until == 1 { 500_000 } else { 0 };
                let attrs = if u.arbitrary::<bool>().unwrap_or(false) {
                    vec![TransactionAttribute::high_priority()]
                } else {
                    Vec::new()
                };
                let (raw, _) = build_signed_tx(
                    &priv1,
                    300 + i as u32,
                    100_000,
                    net_fee,
                    valid_until,
                    WitnessScope::CALLED_BY_ENTRY,
                    &attrs,
                    &[OpCode::RET.byte()],
                );
                steps.push(json!({ "action": "try_add", "tx_hex": hex::encode(raw) }));
            }
            5 => {
                steps.push(json!({ "action": "sorted_verified", "max_count": max_txs }));
            }
            6 if !block_candidates.is_empty() => {
                // Pop confirmed tx and drop any conflicting counterpart so subsequent blocks
                // never replay an already-confirmed or conflicting tx.
                let idx = u
                    .int_in_range(0usize..=(block_candidates.len() - 1))
                    .unwrap_or(0);
                let (hx, tx_h, conflict_opt) = block_candidates.swap_remove(idx);
                persisted_hashes.insert(tx_h);
                block_candidates.retain(|(_, h, c)| {
                    *h != tx_h
                        && Some(*h) != conflict_opt
                        && *c != Some(tx_h)
                        && !persisted_hashes.contains(h)
                });
                steps.push(json!({ "action": "persist_block", "txs": [hx] }));
            }
            _ => {
                steps.push(json!({ "action": "snapshot_state" }));
            }
        }
    }
    steps.push(json!({ "action": "snapshot_state" }));

    FuzzExecOutcome {
        new_coverage: new_cov,
        internal_bug: None,
        oracle_req: Some(json!({
            "op": "mempool_sim",
            "hardfork": "huyao",
            "max_transactions": max_txs,
            "blocks": [{ "timestamp": DEFAULT_TIMESTAMP_MS + 15_000, "txs": [hex::encode(fund_tx)] }],
            "steps": steps,
        })),
    }
}

fn target_wire_partition_and_rpc(
    u: &mut Unstructured<'_>,
    bitmap: &CoverageBitmap,
) -> FuzzExecOutcome {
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
                "127.0.0.1",
                "169.254.169.254",
                "10.0.0.1",
                "100.64.0.1",
                "172.16.0.1",
                "192.168.1.1",
                "198.18.0.1",
                "8.8.8.8",
                "::1",
                "fe80::1",
                "fc00::1",
                "2002:7f00:0001::",
                "::ffff:127.0.0.1",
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
