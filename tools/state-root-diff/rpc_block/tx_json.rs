use neo_cryptography::Base64;
use neo_execution::ledger::Block;
use neo_primitives::UInt256;
use neo_protocol::ProtocolSettings;
use neo_protocol::payloads::Header as BlockHeader;
use neo_protocol::payloads::{Signer, Transaction};
use serde_json::{Map, Value};

use super::attributes::attribute_from_json;
use super::parsing::{
    jtoken_to_serde, parse_i64_token, parse_nonce_token, parse_optional_token_array_strict,
    parse_u32_token,
};
use super::witness::payload_witness_from_json;

/// Parses a block header from JSON (C# `HeaderFromJson`).
pub(super) fn header_from_json(
    json: &Map<String, Value>,
    protocol_settings: &ProtocolSettings,
) -> Result<BlockHeader, String> {
    let version = json
        .get("version")
        .and_then(neo_primitives::codec::json::as_csharp_number)
        .ok_or("Missing or invalid 'version' field")? as u32;

    let previous_hash = json
        .get("previousblockhash")
        .and_then(neo_primitives::codec::json::as_csharp_string)
        .and_then(|value| UInt256::parse(&value).ok())
        .ok_or("Missing or invalid 'previousblockhash' field")?;

    let merkle_root = json
        .get("merkleroot")
        .and_then(neo_primitives::codec::json::as_csharp_string)
        .and_then(|value| UInt256::parse(&value).ok())
        .ok_or("Missing or invalid 'merkleroot' field")?;

    let timestamp = json
        .get("time")
        .and_then(neo_primitives::codec::json::as_csharp_number)
        .ok_or("Missing or invalid 'time' field")? as u64;

    let nonce = parse_nonce_token(
        json.get("nonce")
            .ok_or("Missing 'nonce' field for header parsing")?,
    )?;

    let index = json
        .get("index")
        .and_then(neo_primitives::codec::json::as_csharp_number)
        .ok_or("Missing or invalid 'index' field")? as u32;

    let primary_index = json
        .get("primary")
        .and_then(neo_primitives::codec::json::as_csharp_number)
        .ok_or("Missing or invalid 'primary' field")? as u8;

    let next_consensus_text = json
        .get("nextconsensus")
        .and_then(neo_primitives::codec::json::as_csharp_string)
        .ok_or("Missing or invalid 'nextconsensus' field")?;
    let next_consensus = super::get_script_hash(&next_consensus_text, protocol_settings)
        .map_err(|err| format!("Invalid 'nextconsensus' field in block header: {err}"))?;

    let witnesses = parse_optional_token_array_strict(
        json,
        "witnesses",
        "Witness entry must be an object",
        |token| {
            let obj = token
                .as_object()
                .ok_or_else(|| "Witness entry must be an object".to_string())?;
            super::witness::witness_from_json(obj).map_err(|e| e.to_string())
        },
    )?;

    let mut header = BlockHeader::new();
    header.set_version(version);
    header.set_prev_hash(previous_hash);
    header.set_merkle_root(merkle_root);
    header.set_timestamp(timestamp);
    header.set_nonce(nonce);
    header.set_index(index);
    header.set_primary_index(primary_index);
    header.set_next_consensus(next_consensus);
    if let Some(witness) = witnesses.into_iter().next() {
        header.witness = witness;
    }
    Ok(header)
}

/// Converts JSON to a block
/// Matches C# `BlockFromJson`
pub(super) fn block_from_json(
    json: &Map<String, Value>,
    protocol_settings: &ProtocolSettings,
) -> Result<Block, String> {
    let header = header_from_json(json, protocol_settings)?;

    let transactions = parse_optional_token_array_strict(
        json,
        "tx",
        "Transaction entry must be an object",
        |token| {
            let obj = token
                .as_object()
                .ok_or_else(|| "Transaction entry must be an object".to_string())?;
            transaction_from_json(obj, protocol_settings)
        },
    )?;

    let mut block = Block::new();
    block.header = header;
    block.transactions = transactions;
    Ok(block)
}

/// Converts JSON to a transaction
/// Matches C# `TransactionFromJson`
pub(super) fn transaction_from_json(
    json: &Map<String, Value>,
    _protocol_settings: &ProtocolSettings,
) -> Result<Transaction, String> {
    let mut tx = Transaction::new();

    if let Some(version) = json
        .get("version")
        .and_then(neo_primitives::codec::json::as_csharp_number)
    {
        tx.set_version(version as u8);
    }

    if let Some(nonce_token) = json.get("nonce") {
        let nonce = if let Some(number) = nonce_token.as_f64() {
            number as u32
        } else if let Some(text) = nonce_token.as_str().map(str::to_owned) {
            text.parse::<u32>()
                .map_err(|err| format!("Invalid nonce value: {err}"))?
        } else {
            return Err("Invalid 'nonce' field".to_string());
        };
        tx.set_nonce(nonce);
    }

    if let Some(sysfee_token) = json.get("sysfee") {
        let system_fee = parse_i64_token(sysfee_token, "sysfee")?;
        tx.set_system_fee(system_fee);
    }

    if let Some(netfee_token) = json.get("netfee") {
        let network_fee = parse_i64_token(netfee_token, "netfee")?;
        tx.set_network_fee(network_fee);
    }

    if let Some(valid_token) = json.get("validuntilblock") {
        let height = parse_u32_token(valid_token, "validuntilblock")?;
        tx.set_valid_until_block(height);
    }

    let parsed_signers = parse_optional_token_array_strict(
        json,
        "signers",
        "Signer entry must be an object",
        |token| {
            let signer_json = jtoken_to_serde(token)?;
            Signer::from_json(&signer_json).map_err(|err| format!("Invalid signer entry: {err}"))
        },
    )?;
    if !parsed_signers.is_empty() {
        tx.set_signers(parsed_signers);
    }

    let attributes = parse_optional_token_array_strict(
        json,
        "attributes",
        "Transaction attribute must be an object",
        |token| {
            let attr_obj = token
                .as_object()
                .ok_or_else(|| "Transaction attribute must be an object".to_string())?;
            attribute_from_json(attr_obj)
        },
    )?;
    if !attributes.is_empty() {
        tx.set_attributes(attributes);
    }

    if let Some(script_token) = json.get("script") {
        let script_str = script_token
            .as_str()
            .map(str::to_owned)
            .ok_or("Missing or invalid 'script' field")?;
        let script_bytes = Base64::try_decode(script_str)
            .map_err(|err| format!("Invalid 'script' value: {err}"))?;
        tx.set_script(script_bytes);
    }

    let witnesses = parse_optional_token_array_strict(
        json,
        "witnesses",
        "Witness entry must be an object",
        |token| {
            let witness_obj = token
                .as_object()
                .ok_or_else(|| "Witness entry must be an object".to_string())?;
            payload_witness_from_json(witness_obj)
        },
    )?;
    if !witnesses.is_empty() {
        tx.set_witnesses(witnesses);
    }

    Ok(tx)
}
