//! Semantic-preserving automatic delta-debugging shrinker for 3-way divergence PoCs.

use crate::analysis::{build_forensics_report, semantic_root_cause_sig};
use crate::oracle_pool::{ThreeWayTrio, TriState};
use crate::targets::DEFAULT_TIMESTAMP_MS;
use neo_primitives::codec::{BinaryWriter, MemoryReader, Serializable};
use neo_protocol::payloads::Transaction;
use neo_vm::{Instruction, OpCode};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::path::Path;

/// Shrinks a divergence JSON artifact in-place and writes a minimal PoC report
/// containing disassembled NeoVM instructions, deep forensics, and exact CS/GO/RS responses.
pub(crate) fn shrink_divergence(
    repo_root: &Path,
    input_path: &Path,
    output_dir: &Path,
) -> Result<(), String> {
    let mut trio = ThreeWayTrio::spawn_from_repo(repo_root)?;
    shrink_divergence_with_trio(&mut trio, input_path, output_dir).map(|_| ())
}

fn preserves(
    trio: &mut ThreeWayTrio,
    cand: &Value,
    orig_state: TriState,
    orig_sig: &str,
) -> Option<(Value, Value, Value)> {
    let (st, c, g, r) = trio.evaluate(cand).ok()?;
    if st != orig_state {
        return None;
    }
    let sig = semantic_root_cause_sig(cand, st, &c, &g, &r);
    if sig == orig_sig {
        Some((c, g, r))
    } else {
        None
    }
}

fn renumber_blocks(req: &mut Value) {
    if let Some(arr) = req.get_mut("blocks").and_then(Value::as_array_mut) {
        for (idx, b) in arr.iter_mut().enumerate() {
            let h = (idx + 1) as u64;
            if let Some(obj) = b.as_object_mut() {
                if obj.contains_key("block_index") {
                    obj.insert("block_index".to_string(), json!(h));
                }
                if obj.contains_key("timestamp") {
                    obj.insert(
                        "timestamp".to_string(),
                        json!(DEFAULT_TIMESTAMP_MS + h * 15_000),
                    );
                }
            }
        }
    }
}

fn referenced_call_indices(req: &Value) -> BTreeSet<usize> {
    let mut pinned = BTreeSet::new();
    if let Some(calls) = req.get("calls").and_then(Value::as_array) {
        for call in calls {
            if let Some(params) = call.get("params").and_then(Value::as_array) {
                for p in params {
                    if let Some(s) = p.as_str()
                        && let Some(num) = s
                            .strip_prefix("$SESSION:")
                            .or_else(|| s.strip_prefix("$ITER:"))
                        && let Ok(idx) = num.parse::<usize>()
                    {
                        pinned.insert(idx);
                    }
                }
            }
        }
    }
    pinned
}

fn try_shrink_pusht_tx_script(
    trio: &mut ThreeWayTrio,
    best_req: &mut Value,
    bi: usize,
    ti: usize,
    orig_state: TriState,
    orig_sig: &str,
    best_cs: &mut Value,
    best_go: &mut Value,
    best_rs: &mut Value,
) {
    let Some(tx_hex) = best_req["blocks"][bi]["txs"][ti].as_str() else {
        return;
    };
    let Ok(tx_bytes) = hex::decode(tx_hex) else {
        return;
    };
    let mut reader = MemoryReader::new(&tx_bytes);
    let Ok(tx) = <Transaction as Serializable>::deserialize(&mut reader) else {
        return;
    };
    let all_pusht = !tx.witnesses().is_empty()
        && tx.witnesses().iter().all(|w| {
            w.invocation_script().is_empty() && w.verification_script() == [OpCode::PUSHT.byte()]
        });
    if !all_pusht {
        return;
    }
    let mut script = tx.script().to_vec();
    let rebuild = |orig: &Transaction, new_script: &[u8]| -> Option<String> {
        let mut copy = orig.clone();
        copy.set_script(new_script.to_vec());
        let mut w = BinaryWriter::new();
        copy.serialize(&mut w).ok()?;
        Some(hex::encode(w.into_bytes()))
    };
    for idx in 0..script.len() {
        if script[idx] == OpCode::NOP.byte() || script[idx] == OpCode::RET.byte() {
            continue;
        }
        let saved = script[idx];
        script[idx] = OpCode::NOP.byte();
        let Some(new_hex) = rebuild(&tx, &script) else {
            script[idx] = saved;
            continue;
        };
        let mut cand = best_req.clone();
        cand["blocks"][bi]["txs"][ti] = json!(new_hex);
        if let Some((c, g, r)) = preserves(trio, &cand, orig_state, orig_sig) {
            *best_req = cand;
            *best_cs = c;
            *best_go = g;
            *best_rs = r;
        } else {
            script[idx] = saved;
        }
    }
}

/// Shrinks a divergence JSON artifact reusing an existing persistent [`ThreeWayTrio`]
/// and returns the path of the generated `.shrunk.json` report.
pub(crate) fn shrink_divergence_with_trio(
    trio: &mut ThreeWayTrio,
    input_path: &Path,
    output_dir: &Path,
) -> Result<std::path::PathBuf, String> {
    let raw = std::fs::read_to_string(input_path).map_err(|e| e.to_string())?;
    let doc: Value = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
    let target_name = doc
        .get("target")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_string();
    let mut best_req = doc
        .get("req")
        .cloned()
        .ok_or_else(|| "divergence JSON missing `req` field".to_string())?;

    let (orig_state, mut best_cs, mut best_go, mut best_rs) = trio.evaluate(&best_req)?;
    if orig_state == TriState::AllMatch || orig_state == TriState::HarnessError {
        return Err(format!(
            "input does not reproduce a 3-way divergence (got {})",
            orig_state.label()
        ));
    }
    let orig_sig = semantic_root_cause_sig(&best_req, orig_state, &best_cs, &best_go, &best_rs);

    // 1. Shrink `blocks[]` while renumbering block_index & monotonic timestamps.
    if let Some(len) = best_req
        .get("blocks")
        .and_then(Value::as_array)
        .map(Vec::len)
        && len > 0
        && best_req.get("hardfork_schedule").is_none()
    {
        for i in (0..len).rev() {
            let mut cand = best_req.clone();
            if let Some(arr) = cand.get_mut("blocks").and_then(Value::as_array_mut) {
                arr.remove(i);
            }
            renumber_blocks(&mut cand);
            if let Some((c, g, r)) = preserves(trio, &cand, orig_state, &orig_sig) {
                best_req = cand;
                best_cs = c;
                best_go = g;
                best_rs = r;
            }
        }
    }

    // 2. Shrink `txs[]` inside remaining blocks and NOP-shrink PUSHT tx scripts.
    if let Some(block_count) = best_req
        .get("blocks")
        .and_then(Value::as_array)
        .map(Vec::len)
    {
        for bi in 0..block_count {
            let tx_count = best_req["blocks"][bi]
                .get("txs")
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            for ti in (0..tx_count).rev() {
                let mut cand = best_req.clone();
                if let Some(arr) = cand["blocks"][bi]
                    .get_mut("txs")
                    .and_then(Value::as_array_mut)
                {
                    arr.remove(ti);
                }
                if let Some((c, g, r)) = preserves(trio, &cand, orig_state, &orig_sig) {
                    best_req = cand;
                    best_cs = c;
                    best_go = g;
                    best_rs = r;
                }
            }
            let remaining_txs = best_req["blocks"][bi]
                .get("txs")
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            for ti in 0..remaining_txs {
                try_shrink_pusht_tx_script(
                    trio,
                    &mut best_req,
                    bi,
                    ti,
                    orig_state,
                    &orig_sig,
                    &mut best_cs,
                    &mut best_go,
                    &mut best_rs,
                );
            }
        }
    }

    // 3. Shrink `steps[]` for `consensus_fsm` and `mempool_sim`.
    if let Some(len) = best_req
        .get("steps")
        .and_then(Value::as_array)
        .map(Vec::len)
        && len > 1
    {
        for i in (0..len).rev() {
            let mut cand = best_req.clone();
            if let Some(arr) = cand.get_mut("steps").and_then(Value::as_array_mut) {
                arr.remove(i);
            }
            if let Some((c, g, r)) = preserves(trio, &cand, orig_state, &orig_sig) {
                best_req = cand;
                best_cs = c;
                best_go = g;
                best_rs = r;
            }
        }
    }

    // 4. Shrink `calls[]` for RPC batch ops (only when no `$SESSION:`/`$ITER:` refs exist).
    if let Some(len) = best_req
        .get("calls")
        .and_then(Value::as_array)
        .map(Vec::len)
        && len > 1
        && referenced_call_indices(&best_req).is_empty()
    {
        for i in (0..len).rev() {
            let mut cand = best_req.clone();
            if let Some(arr) = cand.get_mut("calls").and_then(Value::as_array_mut) {
                arr.remove(i);
            }
            if let Some((c, g, r)) = preserves(trio, &cand, orig_state, &orig_sig) {
                best_req = cand;
                best_cs = c;
                best_go = g;
                best_rs = r;
            }
        }
    }

    // 5. Shrink `script_hex` by replacing instructions with NOP / removing NOP bytes.
    let mut disasm = Vec::new();
    if let Some(s_hex) = best_req.get("script_hex").and_then(Value::as_str)
        && let Ok(mut bytes) = hex::decode(s_hex)
    {
        for idx in 0..bytes.len() {
            if bytes[idx] == OpCode::NOP.byte() || bytes[idx] == OpCode::RET.byte() {
                continue;
            }
            let saved = bytes[idx];
            bytes[idx] = OpCode::NOP.byte();
            let mut cand = best_req.clone();
            cand["script_hex"] = json!(hex::encode(&bytes));
            if let Some((c, g, r)) = preserves(trio, &cand, orig_state, &orig_sig) {
                best_req = cand;
                best_cs = c;
                best_go = g;
                best_rs = r;
            } else {
                bytes[idx] = saved;
            }
        }
        let mut idx = bytes.len();
        while idx > 0 {
            idx -= 1;
            if bytes[idx] != OpCode::NOP.byte() {
                continue;
            }
            let saved = bytes.remove(idx);
            let mut cand = best_req.clone();
            cand["script_hex"] = json!(hex::encode(&bytes));
            if let Some((c, g, r)) = preserves(trio, &cand, orig_state, &orig_sig) {
                best_req = cand;
                best_cs = c;
                best_go = g;
                best_rs = r;
            } else {
                bytes.insert(idx, saved);
            }
        }
        disasm = disassemble(&bytes);
    }

    let forensics = build_forensics_report(
        Some(trio),
        &target_name,
        orig_state,
        &best_req,
        &best_cs,
        &best_go,
        &best_rs,
    );

    let bucket = output_dir.join(orig_state.bucket_dir());
    std::fs::create_dir_all(&bucket).map_err(|e| e.to_string())?;
    let stem = input_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("poc");
    let out_path = bucket.join(format!("{stem}.shrunk.json"));
    let out = json!({
        "source": input_path.display().to_string(),
        "classification": orig_state.label(),
        "semantic_sig": orig_sig,
        "forensics": forensics,
        "disassembly": disasm,
        "req": best_req,
        "responses": {
            "cs": best_cs,
            "go": best_go,
            "rs": best_rs,
        }
    });
    std::fs::write(
        &out_path,
        serde_json::to_string_pretty(&out).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    println!(
        "Shrunk [{}] -> {} ({} instructions, sig={orig_sig})",
        orig_state.label(),
        out_path.display(),
        disasm.len()
    );
    Ok(out_path)
}

fn disassemble(bytes: &[u8]) -> Vec<String> {
    let mut out = Vec::new();
    let mut ip = 0usize;
    while ip < bytes.len() {
        match Instruction::parse(bytes, ip) {
            Ok(insn) => {
                let op = insn.opcode();
                let operand = insn.operand();
                if operand.is_empty() {
                    out.push(format!("{ip:04x}: {op:?}"));
                } else {
                    out.push(format!("{ip:04x}: {op:?} {}", hex::encode(operand)));
                }
                ip += insn.size();
            }
            Err(_) => {
                out.push(format!("{ip:04x}: DB 0x{:02x}", bytes[ip]));
                ip += 1;
            }
        }
    }
    out
}
