//! Deep semantic forensics, causal blame attribution, Neo N3 storage decoding,
//! instruction-level 3-way `exec_trace` alignment, and high-resolution root-cause
//! clustering for `neo-parity-fuzz`.

use crate::oracle_pool::{ThreeWayTrio, TriState, normalize_l1_with_req};
use neo_cryptography::Crypto;
use neo_execution::native::NativeContract;
use neo_execution::{
    ContractManagement, CryptoLib, GasToken, LedgerContract, NeoToken, Notary, OracleContract,
    PolicyContract, RoleManagement, StdLib, TemporaryStorage, TreasuryContract,
};
use neo_vm::{BinarySerializer, ExecutionEngineLimits, OpCode, StackItem};
use num_bigint::BigInt;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

const MAX_DECODED_STORAGE_DIFFS: usize = 32;
const MAX_TRACE_CONTEXT: usize = 3;

/// Returns the human-readable contract name for a Neo N3 contract id.
#[must_use]
pub(crate) fn contract_name(id: i32) -> String {
    match id {
        -1 => "ContractManagement".to_string(),
        -2 => "StdLib".to_string(),
        -3 => "CryptoLib".to_string(),
        -4 => "LedgerContract".to_string(),
        -5 => "NeoToken".to_string(),
        -6 => "GasToken".to_string(),
        -7 => "PolicyContract".to_string(),
        -8 => "RoleManagement".to_string(),
        -9 => "OracleContract".to_string(),
        -10 => "Notary".to_string(),
        -11 => "Treasury".to_string(),
        -12 => "TemporaryStorage".to_string(),
        pos if pos > 0 => format!("DeployedContract(#{pos})"),
        other => format!("Contract({other})"),
    }
}

/// Decodes a storage key prefix into a concise Neo N3 field label.
#[must_use]
pub(crate) fn decode_key_label(contract_id: i32, key_bytes: &[u8]) -> (String, String) {
    let prefix = key_bytes.first().copied();
    let rest = if key_bytes.len() > 1 {
        &key_bytes[1..]
    } else {
        &[]
    };
    let (prefix_name, detail) = match (contract_id, prefix) {
        (-6, Some(0x14)) => ("Account".to_string(), format_hash160_opt(rest)),
        (-6, Some(0x0b)) => ("TotalSupply".to_string(), String::new()),
        (-5, Some(0x14)) => ("NeoAccount".to_string(), format_hash160_opt(rest)),
        (-5, Some(0x21)) => ("Candidate".to_string(), hex_trunc(rest, 33)),
        (-5, Some(0x0e)) => ("Committee".to_string(), String::new()),
        (-5, Some(0x17)) => ("VoterRewardPerCommittee".to_string(), hex_trunc(rest, 33)),
        (-5, Some(0x1d)) => (
            "GasPerBlock".to_string(),
            if rest.len() == 4 {
                format!(
                    "height={}",
                    u32::from_be_bytes([rest[0], rest[1], rest[2], rest[3]])
                )
            } else {
                hex_trunc(rest, 8)
            },
        ),
        (-5, Some(0x0b)) => ("TotalSupply".to_string(), String::new()),
        (-5, Some(0x0c)) => ("RegisterPrice".to_string(), String::new()),
        (-5, Some(0x01)) => ("VoterRewardRecord".to_string(), hex_trunc(rest, 16)),
        (-7, Some(0x0c)) => ("FeePerByte".to_string(), String::new()),
        (-7, Some(0x0f)) => ("BlockedAccount".to_string(), format_hash160_opt(rest)),
        (-7, Some(0x10)) => ("WhitelistFeeContract".to_string(), hex_trunc(rest, 24)),
        (-7, Some(0x13)) => ("ExecFeeFactor".to_string(), String::new()),
        (-7, Some(0x14)) => ("StoragePrice".to_string(), String::new()),
        (-7, Some(0x19)) => (
            "Hardfork".to_string(),
            String::from_utf8_lossy(rest).into_owned(),
        ),
        (-1, Some(0x08)) => ("ContractState".to_string(), format_hash160_opt(rest)),
        (-1, Some(0x0c)) => ("ContractIdMap".to_string(), hex_trunc(rest, 8)),
        (-1, Some(0x0f)) => ("NextAvailableId".to_string(), String::new()),
        (-1, Some(0x14)) => ("MinimumDeploymentFee".to_string(), String::new()),
        (-4, Some(0x05)) => ("TrimmedBlock".to_string(), hex_trunc(rest, 32)),
        (-4, Some(0x09)) => (
            "BlockHash".to_string(),
            if rest.len() == 4 {
                format!(
                    "height={}",
                    u32::from_le_bytes([rest[0], rest[1], rest[2], rest[3]])
                )
            } else {
                hex_trunc(rest, 8)
            },
        ),
        (-4, Some(0x0b)) => ("TransactionState".to_string(), hex_trunc(rest, 32)),
        (-4, Some(0x0c)) => ("CurrentBlock".to_string(), String::new()),
        (-12, Some(0x01)) => ("Record".to_string(), hex_trunc(rest, 16)),
        (-12, Some(0x02)) => ("ValidTill".to_string(), hex_trunc(rest, 16)),
        (_, Some(p)) => (format!("0x{p:02x}"), hex_trunc(rest, 16)),
        (_, None) => ("<empty>".to_string(), String::new()),
    };
    (prefix_name, detail)
}

fn format_hash160_opt(bytes: &[u8]) -> String {
    if bytes.len() == 20 {
        let mut be = bytes.to_vec();
        be.reverse();
        format!("0x{}", hex::encode(be))
    } else {
        hex_trunc(bytes, 20)
    }
}

fn hex_trunc(bytes: &[u8], max_len: usize) -> String {
    if bytes.len() <= max_len {
        hex::encode(bytes)
    } else {
        format!("{}...", hex::encode(&bytes[..max_len]))
    }
}

/// Decodes a Neo N3 storage value bytes hex string into semantic JSON when recognized.
fn decode_storage_value(contract_id: i32, prefix: Option<u8>, value_hex: &str) -> Option<Value> {
    let bytes = hex::decode(value_hex).ok()?;
    match (contract_id, prefix) {
        (-6, Some(0x14)) => {
            let item =
                BinarySerializer::deserialize(&bytes, &ExecutionEngineLimits::default(), None)
                    .ok()?;
            if let StackItem::Struct(s) = item
                && let Some(first) = s.items().first()
                && let Ok(bal) = first.as_int()
            {
                return Some(json!({ "kind": "gas_balance", "balance": bal.to_string() }));
            }
            None
        }
        (-5, Some(0x14)) => {
            let item =
                BinarySerializer::deserialize(&bytes, &ExecutionEngineLimits::default(), None)
                    .ok()?;
            if let StackItem::Struct(s) = item {
                let items = s.items();
                let balance = items
                    .first()
                    .and_then(|i| i.as_int().ok())
                    .map(|v| v.to_string());
                let balance_height = items
                    .get(1)
                    .and_then(|i| i.as_int().ok())
                    .map(|v| v.to_string());
                let vote_to = items.get(2).map(|i| match i {
                    StackItem::Null => Value::Null,
                    StackItem::ByteString(b) => json!(hex::encode(b)),
                    _ => json!("?"),
                });
                return Some(json!({
                    "kind": "neo_account",
                    "balance": balance,
                    "balance_height": balance_height,
                    "vote_to": vote_to,
                }));
            }
            None
        }
        (-5, Some(0x21)) => {
            let item =
                BinarySerializer::deserialize(&bytes, &ExecutionEngineLimits::default(), None)
                    .ok()?;
            if let StackItem::Struct(s) = item {
                let items = s.items();
                let registered = items.first().and_then(|i| i.as_bool().ok());
                let votes = items
                    .get(1)
                    .and_then(|i| i.as_int().ok())
                    .map(|v| v.to_string());
                return Some(json!({
                    "kind": "candidate",
                    "registered": registered,
                    "votes": votes,
                }));
            }
            None
        }
        (-6 | -5, Some(0x0b)) | (-5, Some(0x0c | 0x1d)) | (-7, Some(0x0c | 0x13 | 0x14)) => {
            let v = if bytes.is_empty() {
                BigInt::from(0)
            } else {
                BigInt::from_signed_bytes_le(&bytes)
            };
            Some(json!({ "kind": "signed_le_int", "value": v.to_string() }))
        }
        (-7, Some(0x19)) if bytes.len() == 4 => Some(json!({
            "kind": "hardfork_height",
            "height": u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
        })),
        (-1, Some(0x0f)) if !bytes.is_empty() => {
            let v = BigInt::from_signed_bytes_le(&bytes);
            Some(json!({ "kind": "next_contract_id", "value": v.to_string() }))
        }
        _ => None,
    }
}

fn extract_storage_map(resp: &Value, field: &str) -> BTreeMap<(i32, String), String> {
    let mut map = BTreeMap::new();
    if let Some(arr) = resp.get(field).and_then(Value::as_array) {
        for item in arr {
            if let (Some(id), Some(k), Some(v)) = (
                item.get("id").and_then(Value::as_i64),
                item.get("key_hex").and_then(Value::as_str),
                item.get("value_hex").and_then(Value::as_str),
            ) {
                let state = item.get("state").and_then(Value::as_str).unwrap_or("");
                let encoded = if state == "Deleted" {
                    "<DELETED>".to_string()
                } else {
                    v.to_string()
                };
                map.insert((id as i32, k.to_string()), encoded);
            }
        }
    }
    map
}

fn storage_field_for_op(op: &str) -> Option<&'static str> {
    match op {
        "exec_blocks" => Some("final_storage"),
        "exec_block" => Some("storage"),
        "exec_script" => Some("storage_diff"),
        _ => None,
    }
}

/// Verifies `LedgerContract (-4)` storage parity strictly between `CS` and `RS`
/// (since `neo-go` stores ledger blocks/transactions outside `STStorage`).
#[must_use]
pub(crate) fn check_cs_rs_ledger_storage(op: &str, r_cs: &Value, r_rs: &Value) -> Option<Value> {
    let field = match op {
        "exec_blocks" => "final_storage",
        "exec_block" => "storage",
        _ => return None,
    };
    let cs_map: BTreeMap<(i32, String), String> = extract_storage_map(r_cs, field)
        .into_iter()
        .filter(|((id, _), _)| *id == LedgerContract::ID)
        .collect();
    let rs_map: BTreeMap<(i32, String), String> = extract_storage_map(r_rs, field)
        .into_iter()
        .filter(|((id, _), _)| *id == LedgerContract::ID)
        .collect();
    if cs_map == rs_map {
        return None;
    }
    let all_keys: BTreeSet<&(i32, String)> = cs_map.keys().chain(rs_map.keys()).collect();
    let mut only_in_cs = Vec::new();
    let mut only_in_rs = Vec::new();
    let mut value_mismatches = Vec::new();
    for key in all_keys {
        let key_bytes = hex::decode(&key.1).unwrap_or_default();
        let (prefix_name, detail) = decode_key_label(key.0, &key_bytes);
        match (cs_map.get(key), rs_map.get(key)) {
            (Some(v), None) if only_in_cs.len() < 16 => {
                only_in_cs.push(json!({
                    "prefix": prefix_name,
                    "detail": detail,
                    "key_hex": key.1,
                    "cs_len": v.len() / 2,
                }));
            }
            (None, Some(v)) if only_in_rs.len() < 16 => {
                only_in_rs.push(json!({
                    "prefix": prefix_name,
                    "detail": detail,
                    "key_hex": key.1,
                    "rs_len": v.len() / 2,
                }));
            }
            (Some(cv), Some(rv)) if cv != rv && value_mismatches.len() < 16 => {
                value_mismatches.push(json!({
                    "prefix": prefix_name,
                    "detail": detail,
                    "key_hex": key.1,
                    "cs_hex": &cv[..cv.len().min(96)],
                    "rs_hex": &rv[..rv.len().min(96)],
                }));
            }
            _ => {}
        }
    }
    Some(json!({
        "kind": "cs_rs_ledger_storage_split",
        "cs_count": cs_map.len(),
        "rs_count": rs_map.len(),
        "only_in_cs": only_in_cs,
        "only_in_rs": only_in_rs,
        "value_mismatches": value_mismatches,
    }))
}

/// Computes a decoded 3-way symmetric storage diff (excluding `-4` LedgerContract).
#[must_use]
pub(crate) fn decode_storage_diff_3way(
    req: &Value,
    r_cs: &Value,
    r_go: &Value,
    r_rs: &Value,
) -> Vec<Value> {
    let op = req.get("op").and_then(Value::as_str).unwrap_or("");
    let Some(field) = storage_field_for_op(op) else {
        return Vec::new();
    };
    let cs_map = extract_storage_map(r_cs, field);
    let go_map = extract_storage_map(r_go, field);
    let rs_map = extract_storage_map(r_rs, field);
    let all_keys: BTreeSet<&(i32, String)> = cs_map
        .keys()
        .chain(go_map.keys())
        .chain(rs_map.keys())
        .filter(|(id, _)| *id != LedgerContract::ID || op == "exec_script")
        .collect();

    let mut out = Vec::new();
    for key in all_keys {
        let vc = cs_map.get(key).map(String::as_str);
        let vg = go_map.get(key).map(String::as_str);
        let vr = rs_map.get(key).map(String::as_str);
        if vc == vg && vc == vr {
            continue;
        }
        let key_bytes = hex::decode(&key.1).unwrap_or_default();
        let prefix = key_bytes.first().copied();
        let (prefix_name, detail) = decode_key_label(key.0, &key_bytes);
        let dec_cs = vc.and_then(|v| decode_storage_value(key.0, prefix, v));
        let dec_go = vg.and_then(|v| decode_storage_value(key.0, prefix, v));
        let dec_rs = vr.and_then(|v| decode_storage_value(key.0, prefix, v));

        let mut row = json!({
            "contract_id": key.0,
            "contract": contract_name(key.0),
            "prefix": prefix_name,
            "key_detail": detail,
            "key_hex": key.1,
            "cs": vc.map(|s| &s[..s.len().min(128)]),
            "go": vg.map(|s| &s[..s.len().min(128)]),
            "rs": vr.map(|s| &s[..s.len().min(128)]),
        });
        if dec_cs.is_some() || dec_go.is_some() || dec_rs.is_some() {
            row["decoded"] = json!({
                "cs": dec_cs,
                "go": dec_go,
                "rs": dec_rs,
            });
            if let Some(d_rs_cs) = numeric_field_delta(&dec_rs, &dec_cs) {
                row["rs_minus_cs"] = json!(d_rs_cs);
            }
            if let Some(d_rs_go) = numeric_field_delta(&dec_rs, &dec_go) {
                row["rs_minus_go"] = json!(d_rs_go);
            }
        }
        out.push(row);
        if out.len() >= MAX_DECODED_STORAGE_DIFFS {
            break;
        }
    }
    out
}

fn numeric_field_delta(a: &Option<Value>, b: &Option<Value>) -> Option<String> {
    let va = a.as_ref()?;
    let vb = b.as_ref()?;
    let field = if va.get("balance").is_some() {
        "balance"
    } else if va.get("value").is_some() {
        "value"
    } else if va.get("votes").is_some() {
        "votes"
    } else {
        return None;
    };
    let ba: BigInt = va.get(field)?.as_str()?.parse().ok()?;
    let bb: BigInt = vb.get(field)?.as_str()?.parse().ok()?;
    Some((ba - bb).to_string())
}

/// Identifies the exact causal phase, block, tx, or step of a 3-way divergence.
#[must_use]
pub(crate) fn analyze_divergence(req: &Value, r_cs: &Value, r_go: &Value, r_rs: &Value) -> Value {
    let op = req.get("op").and_then(Value::as_str).unwrap_or("");
    let n_cs = normalize_l1_with_req(op, Some(req), r_cs);
    let n_go = normalize_l1_with_req(op, Some(req), r_go);
    let n_rs = normalize_l1_with_req(op, Some(req), r_rs);

    let analyze_single_block = |blk_idx: u64,
                                bc: Option<&Value>,
                                bg: Option<&Value>,
                                br: Option<&Value>|
     -> Value {
        let h_c = bc.and_then(|b| b.get("hash"));
        let h_g = bg.and_then(|b| b.get("hash"));
        let h_r = br.and_then(|b| b.get("hash"));
        if h_c != h_g || h_c != h_r {
            return json!({
                "causal_phase": "block_hash_split",
                "severity": "CRITICAL_CONSENSUS_FORK",
                "first_bad_block": blk_idx,
                "cs_hash": h_c,
                "go_hash": h_g,
                "rs_hash": h_r,
            });
        }
        // Check tx_results before state_root to separate tx bugs from OnPersist/PostPersist/MPT.
        let txs_c = bc
            .and_then(|b| b.get("tx_results"))
            .and_then(Value::as_array);
        let txs_g = bg
            .and_then(|b| b.get("tx_results"))
            .and_then(Value::as_array);
        let txs_r = br
            .and_then(|b| b.get("tx_results"))
            .and_then(Value::as_array);
        if txs_c != txs_g || txs_c != txs_r {
            let tx_len = txs_c
                .map_or(0, Vec::len)
                .max(txs_g.map_or(0, Vec::len))
                .max(txs_r.map_or(0, Vec::len));
            for ti in 0..tx_len {
                let tc = txs_c.and_then(|v| v.get(ti));
                let tg = txs_g.and_then(|v| v.get(ti));
                let tr = txs_r.and_then(|v| v.get(ti));
                if tc == tg && tc == tr {
                    continue;
                }
                let mut detail = analyze_tx_like_diff(tc, tg, tr);
                detail["first_bad_block"] = json!(blk_idx);
                detail["tx_index"] = json!(ti);
                if detail.get("causal_phase").and_then(Value::as_str) == Some("vm_state_split") {
                    detail["causal_phase"] = json!("tx_vm_state_split");
                } else if detail.get("causal_phase").and_then(Value::as_str) == Some("gas_split") {
                    detail["causal_phase"] = json!("tx_gas_split");
                } else {
                    detail["causal_phase"] = json!("tx_stack_or_notification_split");
                }
                return detail;
            }
        }
        let sr_c = bc.and_then(|b| b.get("state_root"));
        let sr_g = bg.and_then(|b| b.get("state_root"));
        let sr_r = br.and_then(|b| b.get("state_root"));
        if sr_c != sr_g || sr_c != sr_r {
            return json!({
                "causal_phase": "system_persist_hook_or_mpt_split",
                "severity": "CRITICAL_CONSENSUS_FORK",
                "first_bad_block": blk_idx,
                "cs_state_root": sr_c,
                "go_state_root": sr_g,
                "rs_state_root": sr_r,
            });
        }
        json!({
            "causal_phase": "block_metadata_split",
            "first_bad_block": blk_idx,
        })
    };

    match op {
        "exec_blocks" => {
            let pb_cs = n_cs
                .get("per_block")
                .and_then(Value::as_array)
                .map_or(&[][..], Vec::as_slice);
            let pb_go = n_go
                .get("per_block")
                .and_then(Value::as_array)
                .map_or(&[][..], Vec::as_slice);
            let pb_rs = n_rs
                .get("per_block")
                .and_then(Value::as_array)
                .map_or(&[][..], Vec::as_slice);
            let max_len = pb_cs.len().max(pb_go.len()).max(pb_rs.len());
            for i in 0..max_len {
                let bc = pb_cs.get(i);
                let bg = pb_go.get(i);
                let br = pb_rs.get(i);
                if bc == bg && bc == br {
                    continue;
                }
                let blk_idx = br
                    .or(bc)
                    .or(bg)
                    .and_then(|b| b.get("index"))
                    .and_then(Value::as_u64)
                    .unwrap_or(i as u64);
                return analyze_single_block(blk_idx, bc, bg, br);
            }
            if let Some(ledger_diff) = check_cs_rs_ledger_storage(op, r_cs, r_rs) {
                return json!({
                    "causal_phase": "cs_rs_ledger_storage_split",
                    "severity": "HIGH_LEDGER_DIVERGENCE",
                    "ledger_diff": ledger_diff,
                });
            }
            json!({
                "causal_phase": "final_storage_only_split",
                "severity": "CRITICAL_CONSENSUS_FORK",
            })
        }
        "exec_script" => analyze_tx_like_diff(Some(&n_cs), Some(&n_go), Some(&n_rs)),
        "exec_block" => {
            let blk_idx = n_rs
                .get("index")
                .or_else(|| n_cs.get("index"))
                .or_else(|| n_go.get("index"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let detail = analyze_single_block(blk_idx, Some(&n_cs), Some(&n_go), Some(&n_rs));
            if detail.get("causal_phase").and_then(Value::as_str) != Some("block_metadata_split") {
                return detail;
            }
            if let Some(ledger_diff) = check_cs_rs_ledger_storage(op, r_cs, r_rs) {
                return json!({
                    "causal_phase": "cs_rs_ledger_storage_split",
                    "severity": "HIGH_LEDGER_DIVERGENCE",
                    "ledger_diff": ledger_diff,
                });
            }
            json!({
                "causal_phase": "final_storage_only_split",
                "severity": "CRITICAL_CONSENSUS_FORK",
            })
        }
        "p2p_decode" | "dbft_decode" | "verify_signer" | "verify_tx" | "verify_header" => {
            json!({
                "causal_phase": "wire_accept_reject_partition",
                "severity": "HIGH_NETWORK_PARTITION",
                "cs": n_cs,
                "go": n_go,
                "rs": n_rs,
            })
        }
        "consensus_fsm" => {
            let sc = n_cs
                .get("steps")
                .and_then(Value::as_array)
                .map_or(&[][..], Vec::as_slice);
            let sg = n_go
                .get("steps")
                .and_then(Value::as_array)
                .map_or(&[][..], Vec::as_slice);
            let sr = n_rs
                .get("steps")
                .and_then(Value::as_array)
                .map_or(&[][..], Vec::as_slice);
            let n = sc.len().max(sg.len()).max(sr.len());
            for i in 0..n {
                if sc.get(i) != sg.get(i) || sc.get(i) != sr.get(i) {
                    let action = req
                        .get("steps")
                        .and_then(Value::as_array)
                        .and_then(|arr| arr.get(i))
                        .and_then(|s| s.get("action"))
                        .and_then(Value::as_str)
                        .unwrap_or("unknown");
                    return json!({
                        "causal_phase": "consensus_step_split",
                        "severity": "HIGH_CONSENSUS_LIVENESS",
                        "first_bad_step": i,
                        "action": action,
                        "cs_step": sc.get(i),
                        "go_step": sg.get(i),
                        "rs_step": sr.get(i),
                    });
                }
            }
            json!({ "causal_phase": "consensus_other_split" })
        }
        "mempool_sim" => {
            let sc = n_cs
                .get("results")
                .and_then(Value::as_array)
                .map_or(&[][..], Vec::as_slice);
            let sg = n_go
                .get("results")
                .and_then(Value::as_array)
                .map_or(&[][..], Vec::as_slice);
            let sr = n_rs
                .get("results")
                .and_then(Value::as_array)
                .map_or(&[][..], Vec::as_slice);
            let n = sc.len().max(sg.len()).max(sr.len());
            for i in 0..n {
                if sc.get(i) != sg.get(i) || sc.get(i) != sr.get(i) {
                    let action = req
                        .get("steps")
                        .and_then(Value::as_array)
                        .and_then(|arr| arr.get(i))
                        .and_then(|s| s.get("action"))
                        .and_then(Value::as_str)
                        .unwrap_or("unknown");
                    return json!({
                        "causal_phase": "mempool_verify_result_split",
                        "severity": "MEDIUM_MEMPOOL_DIVERGENCE",
                        "first_bad_step": i,
                        "action": action,
                        "cs_step": sc.get(i),
                        "go_step": sg.get(i),
                        "rs_step": sr.get(i),
                    });
                }
            }
            json!({ "causal_phase": "mempool_other_split" })
        }
        "rpc_batch" | "state_rpc_batch" | "plugins_rpc_batch" => {
            let rc = n_cs
                .get("responses")
                .and_then(Value::as_array)
                .map_or(&[][..], Vec::as_slice);
            let rg = n_go
                .get("responses")
                .and_then(Value::as_array)
                .map_or(&[][..], Vec::as_slice);
            let rr = n_rs
                .get("responses")
                .and_then(Value::as_array)
                .map_or(&[][..], Vec::as_slice);
            let n = rc.len().max(rg.len()).max(rr.len());
            for i in 0..n {
                if rc.get(i) != rg.get(i) || rc.get(i) != rr.get(i) {
                    let method = req
                        .get("calls")
                        .and_then(Value::as_array)
                        .and_then(|arr| arr.get(i))
                        .and_then(|c| c.get("method"))
                        .and_then(Value::as_str)
                        .unwrap_or("unknown");
                    return json!({
                        "causal_phase": "rpc_error_vs_result_split",
                        "severity": "MEDIUM_RPC_DIVERGENCE",
                        "call_index": i,
                        "method": method,
                        "cs_resp": rc.get(i),
                        "go_resp": rg.get(i),
                        "rs_resp": rr.get(i),
                    });
                }
            }
            json!({ "causal_phase": "rpc_state_root_split" })
        }
        _ => json!({ "causal_phase": format!("{op}_split") }),
    }
}

fn analyze_tx_like_diff(tc: Option<&Value>, tg: Option<&Value>, tr: Option<&Value>) -> Value {
    let sc = tc.and_then(|v| v.get("vm_state")).and_then(Value::as_str);
    let sg = tg.and_then(|v| v.get("vm_state")).and_then(Value::as_str);
    let sr = tr.and_then(|v| v.get("vm_state")).and_then(Value::as_str);
    if sc != sg || sc != sr {
        return json!({
            "causal_phase": "vm_state_split",
            "severity": "CRITICAL_CONSENSUS_FORK",
            "cs_state": sc,
            "go_state": sg,
            "rs_state": sr,
        });
    }
    let gc = tc
        .and_then(|v| v.get("fee_consumed"))
        .and_then(Value::as_i64);
    let gg = tg
        .and_then(|v| v.get("fee_consumed"))
        .and_then(Value::as_i64);
    let gr = tr
        .and_then(|v| v.get("fee_consumed"))
        .and_then(Value::as_i64);
    if gc != gg || gc != gr {
        return json!({
            "causal_phase": "gas_split",
            "severity": "CRITICAL_CONSENSUS_FORK",
            "cs_gas": gc,
            "go_gas": gg,
            "rs_gas": gr,
            "rs_minus_cs_datoshi": gr.zip(gc).map(|(r, c)| r - c),
            "rs_minus_go_datoshi": gr.zip(gg).map(|(r, g)| r - g),
        });
    }
    let st_c = tc.and_then(|v| v.get("result_stack"));
    let st_g = tg.and_then(|v| v.get("result_stack"));
    let st_r = tr.and_then(|v| v.get("result_stack"));
    if st_c != st_g || st_c != st_r {
        return json!({
            "causal_phase": "result_stack_split",
            "severity": "HIGH_SEMANTIC_DIVERGENCE",
            "cs_stack": decode_caught_strings(st_c),
            "go_stack": decode_caught_strings(st_g),
            "rs_stack": decode_caught_strings(st_r),
        });
    }
    let nf_c = tc.and_then(|v| v.get("notifications"));
    let nf_g = tg.and_then(|v| v.get("notifications"));
    let nf_r = tr.and_then(|v| v.get("notifications"));
    if nf_c != nf_g || nf_c != nf_r {
        return json!({
            "causal_phase": "notification_split",
            "severity": "HIGH_EVENT_DIVERGENCE",
            "cs_notifications": nf_c,
            "go_notifications": nf_g,
            "rs_notifications": nf_r,
        });
    }
    json!({
        "causal_phase": "storage_diff_split",
        "severity": "CRITICAL_CONSENSUS_FORK",
    })
}

fn decode_caught_strings(stack_opt: Option<&Value>) -> Value {
    let Some(arr) = stack_opt.and_then(Value::as_array) else {
        return Value::Null;
    };
    let items: Vec<Value> = arr
        .iter()
        .take(4)
        .map(|item| {
            if let Some(t) = item.get("t").and_then(Value::as_str)
                && matches!(t, "ByteString" | "Buffer")
                && let Some(h) = item.get("v").and_then(Value::as_str)
                && let Ok(bytes) = hex::decode(h)
            {
                let utf8 = String::from_utf8_lossy(&bytes);
                let mut o = item.clone();
                if let Some(obj) = o.as_object_mut() {
                    obj.insert(
                        "utf8".to_string(),
                        json!(utf8.chars().take(120).collect::<String>()),
                    );
                }
                return o;
            }
            item.clone()
        })
        .collect();
    Value::Array(items)
}

/// Maps a raw opcode byte to its NeoVM name.
#[must_use]
pub(crate) fn opcode_name(byte: u8) -> String {
    OpCode::from_u8(byte).map_or_else(|| format!("0x{byte:02x}"), |op| format!("{op:?}"))
}

/// Extracts a high-signal protocol feature hint (native contract.method, syscall, RPC method, etc.)
/// from a request payload so root-cause clustering separates distinct bugs cleanly.
#[must_use]
pub(crate) fn extract_feature_hint(req: &Value) -> String {
    let op = req.get("op").and_then(Value::as_str).unwrap_or("");
    match op {
        "rpc_batch" | "state_rpc_batch" | "plugins_rpc_batch" => {
            if let Some(calls) = req.get("calls").and_then(Value::as_array) {
                let methods: Vec<&str> = calls
                    .iter()
                    .filter_map(|c| c.get("method").and_then(Value::as_str))
                    .collect();
                if !methods.is_empty() {
                    return methods.join("+").chars().take(48).collect();
                }
            }
            op.to_string()
        }
        "oracle_policy" => req
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or(op)
            .to_string(),
        "oracle_filter" => req
            .get("filter")
            .and_then(Value::as_str)
            .unwrap_or("<raw>")
            .chars()
            .take(36)
            .collect(),
        "consensus_fsm" | "mempool_sim" => {
            let mut seen = Vec::new();
            if let Some(steps) = req.get("steps").and_then(Value::as_array) {
                for s in steps {
                    if let Some(a) = s.get("action").and_then(Value::as_str)
                        && !seen.contains(&a)
                    {
                        seen.push(a);
                    }
                }
            }
            if seen.is_empty() {
                op.to_string()
            } else {
                seen.join(",").chars().take(48).collect()
            }
        }
        "exec_script" | "exec_trace" => {
            if let Some(s_hex) = req.get("script_hex").and_then(Value::as_str)
                && let Ok(raw) = hex::decode(s_hex)
            {
                if let Some(native_hint) = extract_native_call_hint(&raw) {
                    return native_hint;
                }
                if let Some(sc_hint) = extract_primary_opcode_hint(&raw) {
                    return sc_hint;
                }
            }
            op.to_string()
        }
        "exec_blocks" => {
            let has_sched = req.get("hardfork_schedule").is_some();
            if has_sched {
                "scheduled_chain".to_string()
            } else {
                req.get("hardfork")
                    .and_then(Value::as_str)
                    .unwrap_or("chain")
                    .to_string()
            }
        }
        _ => op.to_string(),
    }
}

fn known_native_hashes() -> Vec<(Vec<u8>, &'static str)> {
    vec![
        (
            ContractManagement::contract_hash().to_bytes(),
            "ContractManagement",
        ),
        (StdLib::new().hash().to_bytes(), "StdLib"),
        (CryptoLib::new().hash().to_bytes(), "CryptoLib"),
        (LedgerContract::new().hash().to_bytes(), "LedgerContract"),
        (NeoToken::contract_hash().to_bytes(), "NeoToken"),
        (GasToken::contract_hash().to_bytes(), "GasToken"),
        (PolicyContract::new().hash().to_bytes(), "PolicyContract"),
        (RoleManagement::new().hash().to_bytes(), "RoleManagement"),
        (OracleContract::new().hash().to_bytes(), "OracleContract"),
        (Notary::new().hash().to_bytes(), "Notary"),
        (TreasuryContract::new().hash().to_bytes(), "Treasury"),
        (
            TemporaryStorage::new().hash().to_bytes(),
            "TemporaryStorage",
        ),
    ]
}

fn extract_native_call_hint(raw: &[u8]) -> Option<String> {
    // Pattern emitted by ScriptBuilder: PUSHDATA1 <method_len> <method> PUSHDATA1 0x14 <20B hash> SYSCALL
    let natives = known_native_hashes();
    let mut i = 0usize;
    while i + 26 < raw.len() {
        if raw[i] == OpCode::PUSHDATA1.byte() {
            let mlen = raw[i + 1] as usize;
            let hpos = i + 2 + mlen;
            if mlen > 0
                && mlen <= 40
                && hpos + 22 <= raw.len()
                && raw[hpos] == OpCode::PUSHDATA1.byte()
                && raw[hpos + 1] == 20
            {
                let hash_slice = &raw[hpos + 2..hpos + 22];
                if let Some((_, cname)) = natives.iter().find(|(h, _)| h.as_slice() == hash_slice)
                    && let Ok(method) = std::str::from_utf8(&raw[i + 2..hpos])
                {
                    return Some(format!("{cname}.{method}"));
                }
            }
        }
        i += 1;
    }
    None
}

fn extract_primary_opcode_hint(raw: &[u8]) -> Option<String> {
    let mut names = Vec::new();
    let mut ip = 0usize;
    while ip < raw.len() && names.len() < 4 {
        match neo_vm::Instruction::parse(raw, ip) {
            Ok(ins) => {
                let op = ins.opcode();
                if !matches!(
                    op,
                    OpCode::NOP | OpCode::PUSH0 | OpCode::PUSH1 | OpCode::RET
                ) {
                    names.push(format!("{op:?}"));
                }
                ip += ins.size();
            }
            Err(_) => {
                names.push(format!("0x{:02x}", raw[ip]));
                ip += 1;
            }
        }
    }
    if names.is_empty() {
        None
    } else {
        Some(names.join(">"))
    }
}

/// Computes a high-resolution semantic cluster key and signature used by both
/// `ClusterLedger` and semantic-preserving delta-debugging in `shrink.rs`.
#[must_use]
pub(crate) fn semantic_cluster_fingerprint(
    target: &str,
    state: TriState,
    req: &Value,
    r_cs: &Value,
    r_go: &Value,
    r_rs: &Value,
) -> (String, String) {
    let op = req.get("op").and_then(Value::as_str).unwrap_or("");
    let blame = analyze_divergence(req, r_cs, r_go, r_rs);
    let phase = blame
        .get("causal_phase")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let hint = extract_feature_hint(req);
    let storage_diffs = decode_storage_diff_3way(req, r_cs, r_go, r_rs);
    let storage_tag = storage_diffs.first().map_or_else(
        || "-".to_string(),
        |d| {
            format!(
                "{}.{}",
                d.get("contract").and_then(Value::as_str).unwrap_or("?"),
                d.get("prefix").and_then(Value::as_str).unwrap_or("?")
            )
        },
    );
    let sig = format!("{op}|{phase}|{hint}|{storage_tag}");
    let fp_raw = format!("{target}|{}|{sig}", state.label());
    let digest = Crypto::sha256(fp_raw.as_bytes());
    let key = format!(
        "{target}:{}:{}:{}",
        state.label(),
        op,
        hex::encode(&digest[..5])
    );
    (key, sig)
}

/// Returns the semantic root-cause signature that shrinking must preserve.
#[must_use]
pub(crate) fn semantic_root_cause_sig(
    req: &Value,
    state: TriState,
    r_cs: &Value,
    r_go: &Value,
    r_rs: &Value,
) -> String {
    let blame = analyze_divergence(req, r_cs, r_go, r_rs);
    let phase = blame
        .get("causal_phase")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let op = req.get("op").and_then(Value::as_str).unwrap_or("");
    let storage_diffs = decode_storage_diff_3way(req, r_cs, r_go, r_rs);
    let storage_tag = storage_diffs.first().map_or_else(
        || "-".to_string(),
        |d| {
            format!(
                "{}.{}",
                d.get("contract").and_then(Value::as_str).unwrap_or("?"),
                d.get("prefix").and_then(Value::as_str).unwrap_or("?")
            )
        },
    );
    format!("{}|{op}|{phase}|{storage_tag}", state.label())
}

/// Runs 3-way instruction-level `exec_trace` alignment across `CS`, `GO`, and `RS`
/// and pinpoints the exact first divergent instruction, gas delta, and top-of-stack item.
pub(crate) fn run_exec_trace_forensics(trio: &mut ThreeWayTrio, req: &Value) -> Option<Value> {
    if req.get("op").and_then(Value::as_str) != Some("exec_script") {
        return None;
    }
    let mut trace_req = req.clone();
    if let Some(obj) = trace_req.as_object_mut() {
        obj.insert("op".to_string(), json!("exec_trace"));
        obj.entry("max_steps").or_insert_with(|| json!(512));
    }
    let t_cs = trio.cs.call(&trace_req).ok()?;
    let t_go = trio.go.call(&trace_req).ok()?;
    let t_rs = trio.rs.call(&trace_req).ok()?;
    if t_cs.get("harness_error").is_some()
        || t_go.get("harness_error").is_some()
        || t_rs.get("harness_error").is_some()
    {
        return None;
    }

    let sc = t_cs
        .get("steps")
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);
    let sg = t_go
        .get("steps")
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);
    let sr = t_rs
        .get("steps")
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);
    let max_len = sc.len().max(sg.len()).max(sr.len());
    for i in 0..max_len {
        let a = sc.get(i);
        let b = sg.get(i);
        let c = sr.get(i);
        if a == b && a == c {
            continue;
        }
        let op_byte = c
            .or(a)
            .or(b)
            .and_then(|s| s.get("opcode"))
            .and_then(Value::as_u64)
            .unwrap_or(0) as u8;
        let ip = c
            .or(a)
            .or(b)
            .and_then(|s| s.get("ip"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let depth = c
            .or(a)
            .or(b)
            .and_then(|s| s.get("call_depth"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let step_gas = |s: Option<&Value>| -> Option<i64> {
            let v = s?;
            let before = v.get("gas_before").and_then(Value::as_i64)?;
            let after = v.get("gas_after").and_then(Value::as_i64)?;
            Some(after - before)
        };
        let ctx_start = i.saturating_sub(MAX_TRACE_CONTEXT);
        let context: Vec<Value> = (ctx_start..i)
            .filter_map(|idx| {
                let s = sr.get(idx).or_else(|| sc.get(idx))?;
                let ob = s.get("opcode").and_then(Value::as_u64).unwrap_or(0) as u8;
                Some(json!({
                    "step": idx,
                    "ip": s.get("ip"),
                    "opcode": opcode_name(ob),
                    "gas_charged": step_gas(Some(s)),
                    "top_item": s.get("top_item"),
                }))
            })
            .collect();
        return Some(json!({
            "first_divergent_step": i,
            "ip": ip,
            "opcode": opcode_name(op_byte),
            "call_depth": depth,
            "step_gas_charged": {
                "cs": step_gas(a),
                "go": step_gas(b),
                "rs": step_gas(c),
            },
            "cumulative_gas_after": {
                "cs": a.and_then(|s| s.get("gas_after")),
                "go": b.and_then(|s| s.get("gas_after")),
                "rs": c.and_then(|s| s.get("gas_after")),
            },
            "top_item_after": {
                "cs": a.and_then(|s| s.get("top_item")),
                "go": b.and_then(|s| s.get("top_item")),
                "rs": c.and_then(|s| s.get("top_item")),
            },
            "state_after": {
                "cs": a.and_then(|s| s.get("state_after")),
                "go": b.and_then(|s| s.get("state_after")),
                "rs": c.and_then(|s| s.get("state_after")),
            },
            "context_before": context,
            "step_counts": {
                "cs": sc.len(),
                "go": sg.len(),
                "rs": sr.len(),
            },
        }));
    }
    None
}

/// Assembles the full forensics report attached to divergence JSONs, `.shrunk.json`,
/// and `neo-parity-fuzz analyze`.
pub(crate) fn build_forensics_report(
    trio_opt: Option<&mut ThreeWayTrio>,
    target: &str,
    state: TriState,
    req: &Value,
    r_cs: &Value,
    r_go: &Value,
    r_rs: &Value,
) -> Value {
    let blame = analyze_divergence(req, r_cs, r_go, r_rs);
    let storage_diffs = decode_storage_diff_3way(req, r_cs, r_go, r_rs);
    let (cluster_key, semantic_sig) =
        semantic_cluster_fingerprint(target, state, req, r_cs, r_go, r_rs);
    let op = req.get("op").and_then(Value::as_str).unwrap_or("");
    let ledger_diff = check_cs_rs_ledger_storage(op, r_cs, r_rs);
    let trace_diff = trio_opt.and_then(|trio| {
        if state != TriState::AllMatch && op == "exec_script" {
            run_exec_trace_forensics(trio, req)
        } else {
            None
        }
    });
    json!({
        "classification": state.label(),
        "cluster_key": cluster_key,
        "semantic_sig": semantic_sig,
        "blame": blame,
        "storage_diffs": storage_diffs,
        "cs_rs_ledger_diff": ledger_diff,
        "exec_trace_diff": trace_diff,
    })
}

/// Formats a concise human-readable summary of a forensics report for CLI output.
#[must_use]
pub(crate) fn format_forensics_summary(report: &Value) -> String {
    let cls = report
        .get("classification")
        .and_then(Value::as_str)
        .unwrap_or("?");
    let sig = report
        .get("semantic_sig")
        .and_then(Value::as_str)
        .unwrap_or("?");
    let phase = report
        .pointer("/blame/causal_phase")
        .and_then(Value::as_str)
        .unwrap_or("?");
    let mut lines = vec![
        format!("Classification : {cls}"),
        format!("Semantic Sig   : {sig}"),
        format!("Causal Phase   : {phase}"),
    ];
    if let Some(blk) = report
        .pointer("/blame/first_bad_block")
        .and_then(Value::as_u64)
    {
        lines.push(format!("First Bad Block: #{blk}"));
    }
    if let Some(txi) = report.pointer("/blame/tx_index").and_then(Value::as_u64) {
        lines.push(format!("Tx Index       : {txi}"));
    }
    if let Some(td) = report.get("exec_trace_diff").filter(|v| !v.is_null()) {
        lines.push(format!(
            "First Bad Step : step={} ip={} opcode={} depth={}",
            td.get("first_divergent_step")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            td.get("ip").and_then(Value::as_u64).unwrap_or(0),
            td.get("opcode").and_then(Value::as_str).unwrap_or("?"),
            td.get("call_depth").and_then(Value::as_u64).unwrap_or(0),
        ));
        lines.push(format!("  state_after  : {}", td["state_after"]));
        lines.push(format!("  step_gas     : {}", td["step_gas_charged"]));
        lines.push(format!("  top_item     : {}", td["top_item_after"]));
    }
    if let Some(sdiffs) = report.get("storage_diffs").and_then(Value::as_array)
        && !sdiffs.is_empty()
    {
        lines.push(format!("Storage Diffs  : {} key(s)", sdiffs.len()));
        for d in sdiffs.iter().take(5) {
            lines.push(format!(
                "  - {}.{} ({}) rs_minus_cs={} rs_minus_go={}",
                d.get("contract").and_then(Value::as_str).unwrap_or("?"),
                d.get("prefix").and_then(Value::as_str).unwrap_or("?"),
                d.get("key_detail").and_then(Value::as_str).unwrap_or(""),
                d.get("rs_minus_cs")
                    .and_then(Value::as_str)
                    .unwrap_or("n/a"),
                d.get("rs_minus_go")
                    .and_then(Value::as_str)
                    .unwrap_or("n/a"),
            ));
        }
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_gas_account(balance: i64) -> String {
        let bytes = BinarySerializer::serialize(
            &StackItem::from_struct(vec![StackItem::from_i64(balance)]),
            &ExecutionEngineLimits::default(),
        )
        .expect("serialize gas account");
        hex::encode(bytes)
    }

    #[test]
    fn decodes_gas_account_and_neo_candidate_storage_with_deltas() {
        let mut gas_key = vec![0x14u8];
        gas_key.extend_from_slice(&[0x11u8; 20]);
        let mut cand_key = vec![0x21u8];
        cand_key.extend_from_slice(&[0x02u8; 33]);
        let cand_val_cs = hex::encode(
            BinarySerializer::serialize(
                &StackItem::from_struct(vec![StackItem::from_bool(true), StackItem::from_i64(500)]),
                &ExecutionEngineLimits::default(),
            )
            .expect("cand"),
        );
        let cand_val_rs = hex::encode(
            BinarySerializer::serialize(
                &StackItem::from_struct(vec![StackItem::from_bool(true), StackItem::from_i64(750)]),
                &ExecutionEngineLimits::default(),
            )
            .expect("cand"),
        );

        let req = json!({ "op": "exec_blocks" });
        let r_cs = json!({
            "final_storage": [
                { "id": -6, "key_hex": hex::encode(&gas_key), "value_hex": encode_gas_account(1_000) },
                { "id": -5, "key_hex": hex::encode(&cand_key), "value_hex": cand_val_cs }
            ]
        });
        let r_go = r_cs.clone();
        let r_rs = json!({
            "final_storage": [
                { "id": -6, "key_hex": hex::encode(&gas_key), "value_hex": encode_gas_account(1_500) },
                { "id": -5, "key_hex": hex::encode(&cand_key), "value_hex": cand_val_rs }
            ]
        });

        let diffs = decode_storage_diff_3way(&req, &r_cs, &r_go, &r_rs);
        assert_eq!(diffs.len(), 2);
        let gas_row = diffs
            .iter()
            .find(|d| d["contract"] == "GasToken")
            .expect("gas diff");
        assert_eq!(gas_row["prefix"], "Account");
        assert_eq!(gas_row["rs_minus_cs"], "500");
        assert_eq!(gas_row["rs_minus_go"], "500");

        let neo_row = diffs
            .iter()
            .find(|d| d["contract"] == "NeoToken")
            .expect("neo diff");
        assert_eq!(neo_row["prefix"], "Candidate");
        assert_eq!(neo_row["rs_minus_cs"], "250");
    }

    #[test]
    fn analyze_divergence_pinpoints_persist_hook_vs_tx_gas_split() {
        let req = json!({ "op": "exec_blocks" });
        let r_cs = json!({
            "per_block": [
                { "index": 0, "hash": "0x00", "state_root": "aa" },
                { "index": 1, "hash": "0x01", "state_root": "bb", "tx_results": [
                    { "vm_state": "HALT", "fee_consumed": 100, "result_stack": [], "notifications": [] }
                ]}
            ]
        });
        let r_go = r_cs.clone();
        let r_rs_mpt = json!({
            "per_block": [
                { "index": 0, "hash": "0x00", "state_root": "aa" },
                { "index": 1, "hash": "0x01", "state_root": "cc", "tx_results": [
                    { "vm_state": "HALT", "fee_consumed": 100, "result_stack": [], "notifications": [] }
                ]}
            ]
        });
        let blame_mpt = analyze_divergence(&req, &r_cs, &r_go, &r_rs_mpt);
        assert_eq!(
            blame_mpt["causal_phase"],
            "system_persist_hook_or_mpt_split"
        );
        assert_eq!(blame_mpt["first_bad_block"], 1);

        let r_rs_gas = json!({
            "per_block": [
                { "index": 0, "hash": "0x00", "state_root": "aa" },
                { "index": 1, "hash": "0x01", "state_root": "cc", "tx_results": [
                    { "vm_state": "HALT", "fee_consumed": 140, "result_stack": [], "notifications": [] }
                ]}
            ]
        });
        let blame_gas = analyze_divergence(&req, &r_cs, &r_go, &r_rs_gas);
        assert_eq!(blame_gas["causal_phase"], "tx_gas_split");
        assert_eq!(blame_gas["rs_minus_cs_datoshi"], 40);
    }

    #[test]
    fn check_cs_rs_ledger_storage_detects_contract_minus_4_mismatch() {
        let r_cs = json!({
            "final_storage": [
                { "id": -4, "key_hex": "0901000000", "value_hex": "aa" }
            ]
        });
        let r_rs = json!({
            "final_storage": [
                { "id": -4, "key_hex": "0901000000", "value_hex": "bb" }
            ]
        });
        let diff = check_cs_rs_ledger_storage("exec_blocks", &r_cs, &r_rs).expect("detect -4 diff");
        assert_eq!(diff["kind"], "cs_rs_ledger_storage_split");
        assert_eq!(diff["value_mismatches"][0]["prefix"], "BlockHash");
        assert_eq!(diff["value_mismatches"][0]["detail"], "height=1");
    }

    #[test]
    fn semantic_cluster_fingerprint_separates_distinct_native_methods_and_prefixes() {
        let mut s1 = neo_vm::ScriptBuilder::new();
        s1.emit_push_byte_array(b"base58CheckDecode");
        s1.emit_push_byte_array(&StdLib::new().hash().to_bytes());
        let mut s2 = neo_vm::ScriptBuilder::new();
        s2.emit_push_byte_array(b"jsonDeserialize");
        s2.emit_push_byte_array(&StdLib::new().hash().to_bytes());

        let req1 = json!({ "op": "exec_script", "script_hex": hex::encode(s1.to_array()) });
        let req2 = json!({ "op": "exec_script", "script_hex": hex::encode(s2.to_array()) });
        let r_cs = json!({ "vm_state": "HALT", "fee_consumed": 100, "result_stack": [] });
        let r_go = r_cs.clone();
        let r_rs = json!({ "vm_state": "FAULT", "fee_consumed": 100, "result_stack": [] });

        let (k1, sig1) =
            semantic_cluster_fingerprint("stdlib", TriState::RsOutlier, &req1, &r_cs, &r_go, &r_rs);
        let (k2, sig2) =
            semantic_cluster_fingerprint("stdlib", TriState::RsOutlier, &req2, &r_cs, &r_go, &r_rs);
        assert_ne!(k1, k2);
        assert!(sig1.contains("StdLib.base58CheckDecode"));
        assert!(sig2.contains("StdLib.jsonDeserialize"));
    }

    #[test]
    fn canonicalize_mpt_proof_sorts_node_set_and_rejects_malformed() {
        use neo_primitives::codec::BinaryWriter;
        let encode = |key: &[u8], nodes: &[&[u8]]| -> String {
            let mut w = BinaryWriter::new();
            let _ = w.write_var_bytes(key);
            let _ = w.write_var_int(nodes.len() as u64);
            for n in nodes {
                let _ = w.write_var_bytes(n);
            }
            const TABLE: &[u8; 64] =
                b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
            let bytes = w.into_bytes();
            let mut out = String::new();
            for chunk in bytes.chunks(3) {
                let b0 = u32::from(chunk[0]);
                let b1 = if chunk.len() > 1 {
                    u32::from(chunk[1])
                } else {
                    0
                };
                let b2 = if chunk.len() > 2 {
                    u32::from(chunk[2])
                } else {
                    0
                };
                let triple = (b0 << 16) | (b1 << 8) | b2;
                out.push(TABLE[((triple >> 18) & 0x3F) as usize] as char);
                out.push(TABLE[((triple >> 12) & 0x3F) as usize] as char);
                out.push(if chunk.len() > 1 {
                    TABLE[((triple >> 6) & 0x3F) as usize] as char
                } else {
                    '='
                });
                out.push(if chunk.len() > 2 {
                    TABLE[(triple & 0x3F) as usize] as char
                } else {
                    '='
                });
            }
            out
        };

        let p1 = encode(
            &[0x01, 0x02],
            &[&[0x03, 0xBB], &[0x01, 0xAA], &[0x02, 0xCC]],
        );
        let p2 = encode(
            &[0x01, 0x02],
            &[&[0x02, 0xCC], &[0x03, 0xBB], &[0x01, 0xAA]],
        );
        let c1 = crate::oracle_pool::canonicalize_mpt_proof_b64(&p1).expect("canon p1");
        let c2 = crate::oracle_pool::canonicalize_mpt_proof_b64(&p2).expect("canon p2");
        assert_eq!(c1, c2);
        assert_eq!(
            crate::oracle_pool::canonicalize_mpt_proof_b64("w8PDww=="),
            None
        );
        assert_eq!(
            crate::oracle_pool::canonicalize_mpt_proof_b64("not-valid-b64!"),
            None
        );
    }

    #[test]
    fn analyze_mempool_sim_reads_results_array() {
        let req = json!({
            "op": "mempool_sim",
            "steps": [{"action": "add"}, {"action": "evict"}]
        });
        let cs = json!({"results": [{"ok": true}, {"ok": true}]});
        let go = json!({"results": [{"ok": true}, {"ok": true}]});
        let rs = json!({"results": [{"ok": true}, {"ok": false}]});
        let info = analyze_divergence(&req, &cs, &go, &rs);
        assert_eq!(info["first_bad_step"], 1);
        assert_eq!(info["action"], "evict");
    }

    #[test]
    fn analyze_exec_block_reports_tx_and_state_root_splits() {
        let req = json!({"op": "exec_block"});
        let cs = json!({"index": 5, "hash": "0xaa", "tx_results": [{"vm_state": "HALT", "fee_consumed": 1}], "state_root": "0x11"});
        let go = json!({"index": 5, "hash": "0xaa", "tx_results": [{"vm_state": "HALT", "fee_consumed": 1}], "state_root": "0x11"});
        let rs_sr = json!({"index": 5, "hash": "0xaa", "tx_results": [{"vm_state": "HALT", "fee_consumed": 1}], "state_root": "0x22"});
        let info = analyze_divergence(&req, &cs, &go, &rs_sr);
        assert_eq!(info["causal_phase"], "system_persist_hook_or_mpt_split");
        assert_eq!(info["first_bad_block"], 5);

        let rs_tx = json!({"index": 5, "hash": "0xaa", "tx_results": [{"vm_state": "FAULT", "fee_consumed": 1}], "state_root": "0x11"});
        let info2 = analyze_divergence(&req, &cs, &go, &rs_tx);
        assert_eq!(info2["causal_phase"], "tx_vm_state_split");
        assert_eq!(info2["tx_index"], 0);
    }
}
