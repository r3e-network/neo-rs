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
    // (body canonical bytes, message-specific Verify result) — mirrors the
    // `ConsensusService` handlers: decode, then the C# `Verify` equivalents.
    let body: Result<(Vec<u8>, bool), String> = match payload.message_type {
        ConsensusMessageType::ChangeView => {
            ChangeViewMessage::deserialize(&payload.data, bi, vn, vi)
                .map(|m| (m.serialize(), m.validate().is_ok()))
                .map_err(|e| e.to_string())
        }
        ConsensusMessageType::PrepareRequest => {
            match PrepareRequestMessage::deserialize_body_bounded(&payload.data, bi, vn, vi, max_tx)
            {
                Ok(Ok(m)) => Ok((m.serialize(), true)),
                // Over the limit: C# decodes it and `Verify` returns false.
                Ok(Err(())) => Ok((Vec::new(), false)),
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
            json!({
                "ok": true,
                "type": payload.message_type.to_byte(),
                "block_index": bi,
                "validator_index": vi,
                "view_number": vn,
                "verify": accepted,
                "canonical_hex": hex::encode(canonical),
            })
        }
        Err(e) => json!({ "ok": false, "error": e }),
    }
}
