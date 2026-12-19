//! P2P message and dBFT consensus message codec differential handlers.
//!
//! Both handlers call the exact decode entry points the node uses on received
//! bytes (`NetworkMessage::from_bytes` for P2P frames, and the
//! `ConsensusService` per-type body rules for `dBFT` extensible data), then
//! report a normalized view: acceptance, header fields and the canonical
//! re-serialization of the decoded object.

use neo_consensus::{
    ChangeViewMessage, ConsensusMessageType, ConsensusPayload, PrepareRequestMessage,
    PrepareResponseMessage, RecoveryMessage,
};
use neo_p2p::{NetworkMessage, ProtocolMessage};
use serde_json::{Value, json};

fn hex_field(req: &Value, key: &str) -> Result<Vec<u8>, Value> {
    hex::decode(req.get(key).and_then(Value::as_str).unwrap_or(""))
        .map_err(|e| json!({ "harness_error": format!("bad {key}: {e}") }))
}

/// Returns the first `flags | command | varint len | payload` frame, or `None`
/// when the buffer does not hold a complete frame.
fn first_frame(bytes: &[u8]) -> Option<&[u8]> {
    if bytes.len() < 3 {
        return None;
    }
    let (len, header) = match bytes[2] {
        0xFD => (
            u64::from(u16::from_le_bytes(bytes.get(3..5)?.try_into().ok()?)),
            5,
        ),
        0xFE => (
            u64::from(u32::from_le_bytes(bytes.get(3..7)?.try_into().ok()?)),
            7,
        ),
        0xFF => (u64::from_le_bytes(bytes.get(3..11)?.try_into().ok()?), 11),
        b => (u64::from(b), 3),
    };
    let end = usize::try_from(len).ok()?.checked_add(header)?;
    if end > bytes.len() {
        // Let the real decoder report oversize/short payloads with its own error.
        return Some(bytes);
    }
    Some(&bytes[..end])
}

/// Decodes one P2P wire frame (`flags | command | varbytes payload`).
pub(crate) fn handle_p2p_decode(req: &Value) -> Value {
    let bytes = match hex_field(req, "msg_hex") {
        Ok(b) => b,
        Err(e) => return e,
    };
    // A wire stream carries back-to-back frames: bytes after the first frame
    // belong to the next one (C# `Message.TryDeserialize` consumes exactly one
    // frame). Decode exactly the first frame, like the node's stream codec.
    let Some(bytes) = first_frame(&bytes) else {
        return json!({ "ok": false, "error": "incomplete frame" });
    };
    match NetworkMessage::from_bytes(bytes) {
        Ok(msg) => {
            let typed = !matches!(
                msg.payload,
                ProtocolMessage::Verack
                    | ProtocolMessage::GetAddr
                    | ProtocolMessage::Mempool
                    | ProtocolMessage::FilterClear
                    | ProtocolMessage::Alert(_)
                    | ProtocolMessage::Reject(_)
                    | ProtocolMessage::Unknown { .. }
            );
            let payload_hex = if typed {
                match msg.payload.to_bytes() {
                    Ok(b) => hex::encode(b),
                    Err(e) => return json!({ "harness_error": format!("reserialize: {e}") }),
                }
            } else {
                String::new()
            };
            json!({
                "ok": true,
                "flags": msg.flags.to_byte(),
                "command": msg.command().to_byte(),
                "payload_hex": payload_hex,
            })
        }
        Err(e) => json!({ "ok": false, "error": e.to_string() }),
    }
}

/// Decodes `ExtensiblePayload.Data` of category `dBFT` like `ConsensusService`.
pub(crate) fn handle_dbft_decode(req: &Value) -> Value {
    let bytes = match hex_field(req, "data_hex") {
        Ok(b) => b,
        Err(e) => return e,
    };
    let validators = req
        .get("validators_count")
        .and_then(Value::as_u64)
        .unwrap_or(7);
    let max_tx = req
        .get("max_transactions_per_block")
        .and_then(Value::as_u64)
        .and_then(|v| usize::try_from(v).ok())
        .unwrap_or(512);
    let payload = match ConsensusPayload::from_message_bytes(0, &bytes, Vec::new()) {
        Ok(p) => p,
        Err(e) => return json!({ "ok": false, "error": e.to_string() }),
    };
    let (bi, vn, vi) = (
        payload.block_index,
        payload.view_number,
        payload.validator_index,
    );
    let validators_usize = usize::try_from(validators).unwrap_or(usize::MAX);
    // (body canonical bytes, message-specific Verify result, optional structured recovery)
    let mut recovery_json: Option<Value> = None;
    let body: Result<(Vec<u8>, bool), String> = match payload.message_type {
        ConsensusMessageType::ChangeView => {
            ChangeViewMessage::deserialize(&payload.data, bi, vn, vi)
                .map(|m| (m.serialize(), m.validate().is_ok()))
                .map_err(|e| e.to_string())
        }
        ConsensusMessageType::PrepareRequest => {
            // Decode the full wire body (up to u16::MAX tx hashes) to match C# v3.11.3:
            // truncated bodies fail deserialization (`ok: false`), while well-formed
            // bodies exceeding `max_tx` decode cleanly with `verify: false` and full
            // canonical bytes.
            match PrepareRequestMessage::deserialize_body_bounded(
                &payload.data,
                bi,
                vn,
                vi,
                u16::MAX as usize,
            ) {
                Ok(Ok(m)) => {
                    let ok_verify = m.transaction_hashes.len() <= max_tx;
                    Ok((m.serialize(), ok_verify))
                }
                Ok(Err(())) => Err("PrepareRequest exceeds protocol limit".to_string()),
                Err(e) => Err(e.to_string()),
            }
        }
        ConsensusMessageType::PrepareResponse => {
            PrepareResponseMessage::deserialize_body(&payload.data, bi, vn, vi)
                .map(|m| (m.serialize(), true))
                .map_err(|e| e.to_string())
        }
        ConsensusMessageType::Commit => {
            if payload.data.len() >= 64 {
                Ok((payload.data[..64].to_vec(), true))
            } else {
                Err(format!("commit signature length {}", payload.data.len()))
            }
        }
        ConsensusMessageType::RecoveryRequest => {
            if payload.data.len() >= 8 {
                Ok((payload.data[..8].to_vec(), true))
            } else {
                Err(format!("recovery request length {}", payload.data.len()))
            }
        }
        ConsensusMessageType::RecoveryMessage => {
            RecoveryMessage::deserialize(&payload.data, bi, vn, vi)
                .map_err(|e| e.to_string())
                .and_then(|m| {
                    m.validate().map_err(|e| e.to_string())?;
                    let mut cvs: Vec<_> = m.change_view_messages.iter().collect();
                    cvs.sort_by_key(|c| c.validator_index);
                    let cvs_json: Vec<Value> = cvs
                        .into_iter()
                        .map(|c| {
                            json!({
                                "validator_index": c.validator_index,
                                "original_view_number": c.original_view_number,
                                "timestamp": c.timestamp,
                                "invocation_script_hex": hex::encode(&c.invocation_script),
                            })
                        })
                        .collect();
                    let prep_req_hex = m.prepare_request_message.as_ref().map(|req| {
                        let req_body = req.serialize();
                        let mut full = Vec::with_capacity(7 + req_body.len());
                        full.push(ConsensusMessageType::PrepareRequest.to_byte());
                        full.extend_from_slice(&req.block_index.to_le_bytes());
                        full.push(req.validator_index);
                        full.push(req.view_number);
                        full.extend_from_slice(&req_body);
                        hex::encode(full)
                    });
                    let prep_hash_hex = m.preparation_hash.map(|h| hex::encode(h.as_bytes()));
                    let mut preps: Vec<_> = m.preparation_messages.iter().collect();
                    preps.sort_by_key(|p| p.validator_index);
                    let preps_json: Vec<Value> = preps
                        .into_iter()
                        .map(|p| {
                            json!({
                                "validator_index": p.validator_index,
                                "invocation_script_hex": hex::encode(&p.invocation_script),
                            })
                        })
                        .collect();
                    let mut commits: Vec<_> = m.commit_messages.iter().collect();
                    commits.sort_by_key(|c| c.validator_index);
                    let commits_json: Vec<Value> = commits
                        .into_iter()
                        .map(|c| {
                            json!({
                                "view_number": c.view_number,
                                "validator_index": c.validator_index,
                                "signature_hex": hex::encode(&c.signature),
                                "invocation_script_hex": hex::encode(&c.invocation_script),
                            })
                        })
                        .collect();
                    recovery_json = Some(json!({
                        "change_view_messages": cvs_json,
                        "prepare_request_hex": prep_req_hex,
                        "preparation_hash_hex": prep_hash_hex,
                        "preparation_messages": preps_json,
                        "commit_messages": commits_json,
                    }));
                    Ok((m.serialize(), m.verify_against(validators_usize, max_tx)))
                })
        }
    };
    match body {
        Ok((body, type_verify)) => {
            let accepted = u64::from(vi) < validators && type_verify;
            let mut canonical = Vec::with_capacity(7 + body.len());
            canonical.push(payload.message_type.to_byte());
            canonical.extend_from_slice(&bi.to_le_bytes());
            canonical.push(vi);
            canonical.push(vn);
            canonical.extend_from_slice(&body);
            let mut out = json!({
                "ok": true,
                "type": payload.message_type.to_byte(),
                "block_index": bi,
                "validator_index": vi,
                "view_number": vn,
                "verify": accepted,
                "canonical_hex": hex::encode(canonical),
            });
            if let Some(rec) = recovery_json {
                out["recovery"] = rec;
            }
            out
        }
        Err(e) => json!({ "ok": false, "error": e }),
    }
}
