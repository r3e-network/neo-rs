//! Automatic delta-debugging shrinker for 3-way divergence PoCs.

use crate::oracle_pool::{ThreeWayTrio, TriState};
use neo_vm::{Instruction, OpCode};
use serde_json::{Value, json};
use std::path::Path;

/// Shrinks a divergence JSON artifact in-place and writes a minimal PoC report
/// containing disassembled NeoVM instructions and exact CS/GO/RS responses.
pub(crate) fn shrink_divergence(
    repo_root: &Path,
    input_path: &Path,
    output_dir: &Path,
) -> Result<(), String> {
    let mut trio = ThreeWayTrio::spawn_from_repo(repo_root)?;
    shrink_divergence_with_trio(&mut trio, input_path, output_dir).map(|_| ())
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
    let mut best_req = doc
        .get("req")
        .cloned()
        .ok_or_else(|| "divergence JSON missing `req` field".to_string())?;
    let target_label = doc
        .get("classification")
        .and_then(Value::as_str)
        .unwrap_or("RS_OUTLIER");

    let (orig_state, mut best_cs, mut best_go, mut best_rs) = trio.evaluate(&best_req)?;
    if orig_state == TriState::AllMatch || orig_state == TriState::HarnessError {
        return Err(format!(
            "input does not reproduce a 3-way divergence (got {})",
            orig_state.label()
        ));
    }
    let _ = target_label;

    // 1. Shrink `blocks[]` by dropping irrelevant trailing/interior blocks.
    if let Some(len) = best_req
        .get("blocks")
        .and_then(Value::as_array)
        .map(Vec::len)
        && len > 0
    {
        for i in (0..len).rev() {
            let mut cand = best_req.clone();
            if let Some(arr) = cand.get_mut("blocks").and_then(Value::as_array_mut) {
                arr.remove(i);
            }
            if let Ok((st, c, g, r)) = trio.evaluate(&cand)
                && st == orig_state
            {
                best_req = cand;
                best_cs = c;
                best_go = g;
                best_rs = r;
            }
        }
    }

    // 2. Shrink `txs[]` inside remaining blocks.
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
                if let Ok((st, c, g, r)) = trio.evaluate(&cand)
                    && st == orig_state
                {
                    best_req = cand;
                    best_cs = c;
                    best_go = g;
                    best_rs = r;
                }
            }
        }
    }

    // 3. Shrink `script_hex` by replacing instructions with NOP / removing trailing bytes.
    let mut disasm = Vec::new();
    if let Some(s_hex) = best_req.get("script_hex").and_then(Value::as_str)
        && let Ok(mut bytes) = hex::decode(s_hex)
    {
        // First try NOPing each byte (fastest reduction without breaking jump offsets).
        for idx in 0..bytes.len() {
            if bytes[idx] == OpCode::NOP.byte() || bytes[idx] == OpCode::RET.byte() {
                continue;
            }
            let saved = bytes[idx];
            bytes[idx] = OpCode::NOP.byte();
            let mut cand = best_req.clone();
            cand["script_hex"] = json!(hex::encode(&bytes));
            if let Ok((st, c, g, r)) = trio.evaluate(&cand)
                && st == orig_state
            {
                best_req = cand;
                best_cs = c;
                best_go = g;
                best_rs = r;
            } else {
                bytes[idx] = saved;
            }
        }
        // Then try removing NOP bytes (works whenever no jump offset crosses them).
        let mut idx = bytes.len();
        while idx > 0 {
            idx -= 1;
            if bytes[idx] != OpCode::NOP.byte() {
                continue;
            }
            let saved = bytes.remove(idx);
            let mut cand = best_req.clone();
            cand["script_hex"] = json!(hex::encode(&bytes));
            if let Ok((st, c, g, r)) = trio.evaluate(&cand)
                && st == orig_state
            {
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
        "Shrunk [{}] -> {} ({} instructions)",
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
