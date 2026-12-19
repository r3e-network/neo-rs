use neo_cryptography::Base64;
use neo_cryptography::Hex;
use neo_execution::ledger::Block;
use neo_primitives::UInt256;
use neo_primitives::codec::serializable::Serializable;
use neo_primitives::codec::serializable::helper::get_var_size;
use neo_protocol::ProtocolSettings;
use neo_protocol::payloads::Header as BlockHeader;
use neo_protocol::payloads::{Signer, Transaction};
use neo_wallets::helper::Helper as WalletHelper;
use serde_json::{Map, Value};

use super::attributes::attribute_from_json;
use super::parsing::{
    jtoken_to_serde, object_array, oracle_response_code_to_str, parse_i64_token, parse_nonce_token,
    parse_optional_token_array_strict, parse_u32_token, token_array,
};
use super::witness::{payload_witness_from_json, payload_witness_to_json, witness_to_json};

/// Converts a block to JSON representation.
pub(super) fn block_to_json(
    block: &mut Block,
    protocol_settings: &ProtocolSettings,
) -> Map<String, Value> {
    let mut json = Map::new();

    // Compute hash first before borrowing header
    let hash_string = block.hash().to_string();
    let header = &block.header;

    json.insert("hash".to_string(), Value::String(hash_string));
    let block_size = header.size()
        + get_var_size(block.transactions.len() as u64)
        + block
            .transactions
            .iter()
            .map(neo_primitives::codec::Serializable::size)
            .sum::<usize>();
    json.insert(
        "size".to_string(),
        neo_primitives::codec::json::number_value(block_size as f64),
    );
    insert_header_fields(&mut json, header, protocol_settings);
    json.insert(
        "tx".to_string(),
        object_array(&block.transactions, |tx| {
            transaction_to_json(tx, protocol_settings)
        }),
    );

    json
}

/// Appends the header fields shared by block and block-header JSON (C#
/// `HeaderToJson`): `version` through `witnesses`. Callers insert their own
/// leading `hash` / `size` pair, which differ between the two shapes.
pub(super) fn insert_header_fields(
    json: &mut Map<String, Value>,
    header: &BlockHeader,
    protocol_settings: &ProtocolSettings,
) {
    json.insert(
        "version".to_string(),
        neo_primitives::codec::json::number_value(f64::from(header.version())),
    );
    json.insert(
        "previousblockhash".to_string(),
        Value::String(header.prev_hash().to_string()),
    );
    json.insert(
        "merkleroot".to_string(),
        Value::String(header.merkle_root().to_string()),
    );
    json.insert(
        "time".to_string(),
        neo_primitives::codec::json::number_value(header.timestamp() as f64),
    );
    json.insert(
        "nonce".to_string(),
        Value::String(format!("{:016X}", header.nonce())),
    );
    json.insert(
        "index".to_string(),
        neo_primitives::codec::json::number_value(f64::from(header.index())),
    );
    json.insert(
        "primary".to_string(),
        neo_primitives::codec::json::number_value(f64::from(header.primary_index())),
    );
    json.insert(
        "nextconsensus".to_string(),
        Value::String(WalletHelper::to_address(
            header.next_consensus(),
            protocol_settings.address_version,
        )),
    );
    json.insert(
        "witnesses".to_string(),
        object_array(std::slice::from_ref(&header.witness), witness_to_json),
    );
}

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
    let next_consensus =
        super::RpcUtility::get_script_hash(&next_consensus_text, protocol_settings)
            .map_err(|err| format!("Invalid 'nextconsensus' field in block header: {err}"))?;

    let witnesses = parse_optional_token_array_strict(
        json,
        "witnesses",
        "Witness entry must be an object",
        |token| {
            let obj = token
                .as_object()
                .ok_or_else(|| "Witness entry must be an object".to_string())?;
            super::RpcUtility::witness_from_json(obj).map_err(|e| e.to_string())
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

/// Converts a transaction to JSON
/// Matches C# `TransactionToJson`
pub(super) fn transaction_to_json(
    tx: &Transaction,
    protocol_settings: &ProtocolSettings,
) -> Map<String, Value> {
    let mut json = Map::new();

    json.insert("hash".to_string(), Value::String(tx.hash().to_string()));
    json.insert(
        "size".to_string(),
        neo_primitives::codec::json::number_value(tx.size() as f64),
    );
    json.insert(
        "version".to_string(),
        neo_primitives::codec::json::number_value(f64::from(tx.version())),
    );
    json.insert(
        "nonce".to_string(),
        neo_primitives::codec::json::number_value(f64::from(tx.nonce())),
    );
    json.insert(
        "sender".to_string(),
        tx.sender().map_or(Value::Null, |sender| {
            Value::String(WalletHelper::to_address(
                &sender,
                protocol_settings.address_version,
            ))
        }),
    );
    json.insert(
        "sysfee".to_string(),
        Value::String(tx.system_fee().to_string()),
    );
    json.insert(
        "netfee".to_string(),
        Value::String(tx.network_fee().to_string()),
    );
    json.insert(
        "validuntilblock".to_string(),
        neo_primitives::codec::json::number_value(f64::from(tx.valid_until_block())),
    );

    // Add signers
    json.insert(
        "signers".to_string(),
        object_array(tx.signers(), |signer| {
            signer_to_json(signer, protocol_settings)
        }),
    );

    // Add attributes
    json.insert(
        "attributes".to_string(),
        object_array(tx.attributes(), attribute_to_json),
    );

    // Add script
    json.insert(
        "script".to_string(),
        Value::String(Base64::encode(tx.script())),
    );

    // Add witnesses
    json.insert(
        "witnesses".to_string(),
        object_array(tx.witnesses(), payload_witness_to_json),
    );

    json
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

pub(crate) fn signer_to_json(
    signer: &neo_protocol::payloads::Signer,
    _protocol_settings: &ProtocolSettings,
) -> Map<String, Value> {
    let mut json = Map::new();
    json.insert(
        "account".to_string(),
        Value::String(signer.account.to_string()),
    );
    json.insert(
        "scopes".to_string(),
        Value::String(signer.scopes.to_string()),
    );

    if signer
        .scopes
        .contains(neo_protocol::payloads::WitnessScope::CUSTOM_CONTRACTS)
    {
        json.insert(
            "allowedcontracts".to_string(),
            token_array(&signer.allowed_contracts, |contract| {
                Value::String(contract.to_string())
            }),
        );
    }

    if signer
        .scopes
        .contains(neo_protocol::payloads::WitnessScope::CUSTOM_GROUPS)
    {
        json.insert(
            "allowedgroups".to_string(),
            token_array(&signer.allowed_groups, |group| {
                Value::String(Hex::encode(group.to_bytes()))
            }),
        );
    }

    if signer
        .scopes
        .contains(neo_protocol::payloads::WitnessScope::WITNESS_RULES)
    {
        json.insert(
            "rules".to_string(),
            object_array(&signer.rules, rule_to_json),
        );
    }

    json
}

fn attribute_to_json(attr: &neo_protocol::payloads::TransactionAttribute) -> Map<String, Value> {
    let mut json = Map::new();
    json.insert(
        "type".to_string(),
        Value::String(attr.type_id().to_string()),
    );
    // Add attribute-specific data based on type
    use neo_protocol::payloads::TransactionAttribute as TA;
    match attr {
        TA::HighPriority => {}
        TA::NotValidBefore(not_valid_before) => {
            json.insert(
                "height".to_string(),
                neo_primitives::codec::json::number_value(f64::from(not_valid_before.height)),
            );
        }
        TA::Conflicts(conflicts) => {
            json.insert(
                "hash".to_string(),
                Value::String(conflicts.hash.to_string()),
            );
        }
        TA::NotaryAssisted(notary) => {
            json.insert(
                "nkeys".to_string(),
                neo_primitives::codec::json::number_value(f64::from(notary.nkeys)),
            );
        }
        TA::OracleResponse(response) => {
            json.insert(
                "id".to_string(),
                neo_primitives::codec::json::number_value(response.id as f64),
            );
            json.insert(
                "code".to_string(),
                Value::String(oracle_response_code_to_str(response.code).to_string()),
            );
            json.insert(
                "result".to_string(),
                Value::String(Base64::encode(&response.result)),
            );
        }
    }
    json
}

fn rule_to_json(rule: &neo_primitives::codec::witness_rule::WitnessRule) -> Map<String, Value> {
    let mut json = Map::new();
    json.insert("action".to_string(), Value::String(rule.action.to_string()));
    json.insert(
        "condition".to_string(),
        Value::Object(condition_to_json(&rule.condition)),
    );
    json
}

fn condition_to_json(
    condition: &neo_primitives::codec::witness_rule::WitnessCondition,
) -> Map<String, Value> {
    use neo_primitives::codec::witness_rule::WitnessCondition as WC;

    let mut json = Map::new();
    json.insert(
        "type".to_string(),
        Value::String(condition.condition_type().to_string()),
    );

    match condition {
        WC::Boolean { value } => {
            json.insert("expression".to_string(), Value::Bool(*value));
        }
        WC::Not { condition } => {
            json.insert(
                "expression".to_string(),
                Value::Object(condition_to_json(condition)),
            );
        }
        WC::And { conditions } | WC::Or { conditions } => {
            json.insert(
                "expressions".to_string(),
                object_array(conditions, condition_to_json),
            );
        }
        WC::ScriptHash { hash } | WC::CalledByContract { hash } => {
            json.insert("hash".to_string(), Value::String(hash.to_string()));
        }
        WC::Group { group } | WC::CalledByGroup { group } => {
            json.insert("group".to_string(), Value::String(Hex::encode(group)));
        }
        WC::CalledByEntry => { /* no additional properties */ }
    }

    json
}
