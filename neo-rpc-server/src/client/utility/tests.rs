use super::*;
use neo_cryptography::Base64;
use neo_cryptography::Hex;
use neo_primitives::codec::witness_rule::WitnessCondition;
use neo_primitives::{ADDRESS_SIZE, UInt256, WitnessScope};
use neo_protocol::payloads::Signer;
use neo_protocol::payloads::TransactionAttribute;
use neo_protocol::payloads::oracle_response_code::OracleResponseCode;
use serde_json::{Map, Value};

#[test]
fn to_script_hash_accepts_address() {
    let hash = UInt160::zero();
    let address = hash.to_address();
    let token = Value::String(address.clone());
    let parsed = RpcUtility::to_script_hash(&token, &ProtocolSettings::default_settings()).unwrap();
    assert_eq!(parsed, hash);
    assert_eq!(
        RpcUtility::get_script_hash(&hash.to_string(), &ProtocolSettings::default_settings())
            .unwrap(),
        hash
    );
}

#[test]
fn get_script_hash_accepts_public_key_hex() {
    let keypair = KeyPair::generate().expect("keypair");
    let pubkey_hex = Hex::encode(keypair.compressed_public_key());
    let expected_point = ECPoint::decode_compressed_with_curve(
        ECCurve::Secp256r1,
        &Hex::try_decode(&pubkey_hex).unwrap(),
    )
    .unwrap();
    let expected_script = Contract::create_signature_redeem_script(expected_point);
    let expected_hash = UInt160::from_script(&expected_script);

    let parsed =
        RpcUtility::get_script_hash(&pubkey_hex, &ProtocolSettings::default_settings()).unwrap();
    assert_eq!(parsed, expected_hash);
}

#[test]
fn get_key_pair_accepts_wif_and_hex() {
    let wif = "KyXwTh1hB76RRMquSvnxZrJzQx7h9nQP2PCRL38v6VDb5ip3nf1p";
    let expected = KeyPair::from_wif(wif).expect("keypair");

    let parsed = RpcUtility::key_pair(wif).expect("wif parse");
    assert_eq!(parsed, expected);

    let hex_key = Hex::encode(expected.private_key());
    let parsed = RpcUtility::key_pair(&hex_key).expect("hex parse");
    assert_eq!(parsed, expected);

    let hex_prefixed = format!("0x{hex_key}");
    let parsed = RpcUtility::key_pair(&hex_prefixed).expect("hex parse");
    assert_eq!(parsed, expected);
}

#[test]
fn get_key_pair_rejects_invalid_input() {
    let err = RpcUtility::key_pair("").expect_err("empty");
    assert_eq!(err.data(), Some("Key cannot be empty"));

    let err = RpcUtility::key_pair("00").expect_err("invalid");
    assert_eq!(err.data(), Some("Invalid key format"));
}

#[test]
fn get_script_hash_accepts_hash_and_rejects_invalid() {
    let hash = UInt160::zero();
    let hash_string = Hex::encode(hash.to_array());

    let parsed =
        RpcUtility::get_script_hash(&hash_string, &ProtocolSettings::default_settings()).unwrap();
    assert_eq!(parsed, hash);

    let prefixed = format!("0x{hash_string}");
    let parsed =
        RpcUtility::get_script_hash(&prefixed, &ProtocolSettings::default_settings()).unwrap();
    assert_eq!(parsed, hash);

    let err =
        RpcUtility::get_script_hash("", &ProtocolSettings::default_settings()).expect_err("empty");
    assert_eq!(err.data(), Some("Account cannot be empty"));

    let err = RpcUtility::get_script_hash("00", &ProtocolSettings::default_settings())
        .expect_err("invalid");
    assert_eq!(err.data(), Some("Invalid account format"));
}

#[test]
fn as_script_hash_maps_native_contract_name_and_id() {
    let registry = neo_execution::native::composition::standard_registry();
    let contract = registry.get_by_name("NeoToken").expect("NeoToken contract");
    let expected_hash = contract.hash().to_string();
    let name = contract.name().to_string();
    let id = contract.id().to_string();

    assert_eq!(RpcUtility::as_script_hash(&name), expected_hash);
    assert_eq!(RpcUtility::as_script_hash(&id), expected_hash);
}

#[test]
fn witness_roundtrip_from_json() {
    let invocation = vec![1u8; ADDRESS_SIZE];
    let verification = vec![2u8; ADDRESS_SIZE];
    let mut obj = Map::new();
    obj.insert(
        "invocation".to_string(),
        Value::String(Base64::encode(&invocation)),
    );
    obj.insert(
        "verification".to_string(),
        Value::String(Base64::encode(&verification)),
    );

    let witness = RpcUtility::witness_from_json(&obj).expect("witness");
    assert_eq!(witness.invocation_script(), invocation);
    assert_eq!(witness.verification_script(), verification);
}

#[test]
fn stack_item_parses_boolean() {
    let mut obj = Map::new();
    obj.insert("type".to_string(), Value::String("Boolean".to_string()));
    obj.insert("value".to_string(), Value::Bool(true));

    let item = RpcUtility::stack_item_from_json(&obj).expect("stack item");
    assert!(matches!(item, StackValue::Boolean(true)));
}

#[test]
fn stack_item_parses_interop_interface_without_value() {
    let mut obj = Map::new();
    obj.insert(
        "type".to_string(),
        Value::String("InteropInterface".to_string()),
    );
    obj.insert("id".to_string(), Value::String("iter-1".to_string()));

    let item = RpcUtility::stack_item_from_json(&obj).expect("stack item");
    assert!(matches!(item, StackValue::Interop(0)));
}

#[test]
fn stack_item_parses_bytestring_and_buffer() {
    let bytes = vec![1u8, 2, 3];
    let encoded = Base64::encode(bytes.as_slice());

    let mut bytestring = Map::new();
    bytestring.insert("type".to_string(), Value::String("ByteString".to_string()));
    bytestring.insert("value".to_string(), Value::String(encoded.clone()));
    let item = RpcUtility::stack_item_from_json(&bytestring).expect("bytestring");
    assert_eq!(item.as_bytes().expect("bytestring bytes"), bytes);

    let mut buffer = Map::new();
    buffer.insert("type".to_string(), Value::String("Buffer".to_string()));
    buffer.insert("value".to_string(), Value::String(encoded));
    let item = RpcUtility::stack_item_from_json(&buffer).expect("buffer");
    assert_eq!(item.as_bytes().expect("buffer bytes"), bytes);
}

#[test]
fn stack_item_parses_pointer_and_any() {
    let mut pointer = Map::new();
    pointer.insert("type".to_string(), Value::String("Pointer".to_string()));
    pointer.insert("value".to_string(), Value::String("7".to_string()));

    let item = RpcUtility::stack_item_from_json(&pointer).expect("pointer");
    assert!(matches!(item, StackValue::Pointer(7)));

    let mut any = Map::new();
    any.insert("type".to_string(), Value::String("Any".to_string()));
    let item = RpcUtility::stack_item_from_json(&any).expect("any");
    assert!(matches!(item, StackValue::Null));
}

#[test]
fn stack_item_parses_any_with_value() {
    let mut any = Map::new();
    any.insert("type".to_string(), Value::String("Any".to_string()));
    any.insert("value".to_string(), Value::String("data".to_string()));
    let item = RpcUtility::stack_item_from_json(&any).expect("any");
    assert_eq!(item.as_bytes().expect("bytes"), b"data");
}

#[test]
fn stack_item_fallbacks_for_unknown_type() {
    let mut unknown = Map::new();
    unknown.insert("type".to_string(), Value::String("Unknown".to_string()));
    unknown.insert("value".to_string(), Value::String("hello".to_string()));

    let item = RpcUtility::stack_item_from_json(&unknown).expect("fallback");
    assert_eq!(item.as_bytes().expect("bytes"), b"hello");

    let mut empty = Map::new();
    empty.insert("type".to_string(), Value::String("Unknown".to_string()));
    let item = RpcUtility::stack_item_from_json(&empty).expect("fallback null");
    assert!(matches!(item, StackValue::Null));
}

#[test]
fn transaction_roundtrip_json() {
    use neo_primitives::WitnessScope;
    use neo_protocol::witness::Witness as PayloadWitness;

    let mut tx = Transaction::new();
    tx.set_version(1);
    tx.set_nonce(42);
    tx.set_script(vec![1, 2, 3, 4]);
    tx.set_system_fee(10);
    tx.set_network_fee(5);
    tx.set_valid_until_block(100);

    let signer = Signer::new(UInt160::zero(), WitnessScope::GLOBAL);
    tx.set_signers(vec![signer.clone()]);

    let witness = PayloadWitness::new_with_scripts(vec![1, 2], vec![3, 4]);
    tx.set_witnesses(vec![witness]);

    let json = RpcUtility::transaction_to_json(&tx, &ProtocolSettings::default_settings());
    let parsed = RpcUtility::transaction_from_json(&json, &ProtocolSettings::default_settings())
        .expect("parse transaction");

    assert_eq!(parsed.version(), tx.version());
    assert_eq!(parsed.nonce(), tx.nonce());
    assert_eq!(parsed.system_fee(), tx.system_fee());
    assert_eq!(parsed.network_fee(), tx.network_fee());
    assert_eq!(parsed.valid_until_block(), tx.valid_until_block());
    assert_eq!(parsed.script(), tx.script());
    assert_eq!(parsed.signers().len(), 1);
    assert_eq!(parsed.signers()[0].account, signer.account);
    assert_eq!(parsed.witnesses().len(), 1);
}

#[test]
fn transaction_from_json_rejects_empty_optional_array_entries() {
    for (field, expected) in [
        ("signers", "Signer entry must be an object"),
        ("attributes", "Transaction attribute must be an object"),
        ("witnesses", "Witness entry must be an object"),
    ] {
        let entries = vec![Value::Null];
        let mut json = Map::new();
        json.insert(field.to_string(), Value::Array(entries));

        let err = RpcUtility::transaction_from_json(&json, &ProtocolSettings::default_settings())
            .expect_err("empty array slot should fail");
        assert_eq!(err.data(), Some(expected));
    }
}

#[test]
fn block_roundtrip_json() {
    let witness = Witness::new_with_scripts(vec![0xAA, 0xBB], vec![0xCC, 0xDD]);
    let mut header = BlockHeader::new();
    header.set_version(0);
    header.set_prev_hash(UInt256::zero());
    header.set_merkle_root(UInt256::zero());
    header.set_timestamp(12345);
    header.set_nonce(999);
    header.set_index(7);
    header.set_primary_index(2);
    header.set_next_consensus(UInt160::zero());
    header.witness = witness.clone();
    let mut tx = Transaction::new();
    tx.set_script(vec![9, 9, 9]);
    tx.set_signers(vec![Signer::new(UInt160::zero(), WitnessScope::GLOBAL)]);
    let mut block = Block::new();
    block.header = header;
    block.transactions = vec![tx];

    let json = RpcUtility::block_to_json(&mut block, &ProtocolSettings::default_settings());
    let parsed = RpcUtility::block_from_json(&json, &ProtocolSettings::default_settings()).unwrap();

    assert_eq!(parsed.header.index(), block.header.index());
    assert_eq!(parsed.header.timestamp(), block.header.timestamp());
    assert_eq!(parsed.transactions.len(), 1);
    assert_eq!(parsed.transactions[0].script(), b"\t\t\t");
    assert_eq!(
        parsed.header.witness.invocation_script(),
        witness.invocation_script()
    );
}

#[test]
fn header_from_json_rejects_empty_witness_entry() {
    let witnesses = vec![Value::Null];

    let mut json = Map::new();
    json.insert(
        "version".to_string(),
        neo_primitives::codec::json::number_value(0.0),
    );
    json.insert(
        "previousblockhash".to_string(),
        Value::String(UInt256::zero().to_string()),
    );
    json.insert(
        "merkleroot".to_string(),
        Value::String(UInt256::zero().to_string()),
    );
    json.insert(
        "time".to_string(),
        neo_primitives::codec::json::number_value(123.0),
    );
    json.insert(
        "nonce".to_string(),
        Value::String(format!("{:016X}", 42u64)),
    );
    json.insert(
        "index".to_string(),
        neo_primitives::codec::json::number_value(5.0),
    );
    json.insert(
        "primary".to_string(),
        neo_primitives::codec::json::number_value(0.0),
    );
    json.insert(
        "nextconsensus".to_string(),
        Value::String(UInt160::zero().to_string()),
    );
    json.insert("witnesses".to_string(), Value::Array(witnesses));

    let err = RpcUtility::header_from_json(&json, &ProtocolSettings::default_settings())
        .expect_err("empty witness slot should fail");
    assert_eq!(err.data(), Some("Witness entry must be an object"));
}

#[test]
fn transaction_roundtrip_with_custom_signer() {
    use neo_primitives::codec::witness_rule::WitnessRuleAction;

    let mut tx = Transaction::new();
    tx.set_nonce(999);
    tx.set_script(vec![7, 7, 7]);

    let mut signer = Signer::new(UInt160::zero(), WitnessScope::CUSTOM_CONTRACTS);
    signer
        .allowed_contracts
        .push(UInt160::parse("0102030405060708090a0b0c0d0e0f1011121314").unwrap());
    signer.scopes |= WitnessScope::CUSTOM_GROUPS | WitnessScope::WITNESS_RULES;

    let key = KeyPair::generate().unwrap();
    let group_point = ECPoint::from_bytes(&key.compressed_public_key()).unwrap();
    signer.allowed_groups.push(group_point);
    signer
        .rules
        .push(neo_primitives::codec::witness_rule::WitnessRule::new(
            WitnessRuleAction::Deny,
            WitnessCondition::CalledByEntry,
        ));

    tx.set_signers(vec![signer.clone()]);

    let json = RpcUtility::transaction_to_json(&tx, &ProtocolSettings::default_settings());
    let parsed = RpcUtility::transaction_from_json(&json, &ProtocolSettings::default_settings())
        .expect("parse transaction");

    assert_eq!(parsed.signers().len(), 1);
    let parsed_signer = &parsed.signers()[0];
    assert_eq!(parsed_signer.account, signer.account);
    assert!(
        parsed_signer
            .scopes
            .contains(WitnessScope::CUSTOM_CONTRACTS)
    );
    assert_eq!(parsed_signer.allowed_contracts, signer.allowed_contracts);
    assert_eq!(parsed_signer.allowed_groups.len(), 1);
    assert_eq!(parsed_signer.rules.len(), 1);
}

#[test]
fn transaction_roundtrip_preserves_attributes() {
    use neo_protocol::payloads::conflicts::Conflicts;
    use neo_protocol::payloads::not_valid_before::NotValidBefore;
    use neo_protocol::payloads::notary_assisted::NotaryAssisted;
    use neo_protocol::payloads::oracle_response::OracleResponse;
    use neo_protocol::payloads::oracle_response_code::OracleResponseCode;

    let mut tx = Transaction::new();
    tx.set_nonce(1);
    tx.set_script(vec![1]);

    let attributes = vec![
        TransactionAttribute::HighPriority,
        TransactionAttribute::NotValidBefore(NotValidBefore::new(42)),
        TransactionAttribute::Conflicts(Conflicts::new(UInt256::zero())),
        TransactionAttribute::NotaryAssisted(NotaryAssisted::new(3)),
        TransactionAttribute::OracleResponse(OracleResponse::new(
            7,
            OracleResponseCode::Timeout,
            b"result".to_vec(),
        )),
    ];
    tx.set_attributes(attributes.clone());

    let json = RpcUtility::transaction_to_json(&tx, &ProtocolSettings::default_settings());
    let parsed = RpcUtility::transaction_from_json(&json, &ProtocolSettings::default_settings())
        .expect("parse transaction");

    assert_eq!(parsed.attributes().len(), attributes.len());
    // Check representative attributes for correctness
    assert!(matches!(
        parsed.attributes()[0],
        TransactionAttribute::HighPriority
    ));
    if let TransactionAttribute::NotValidBefore(nvb) = &parsed.attributes()[1] {
        assert_eq!(nvb.height, 42);
    } else {
        panic!("expected NotValidBefore");
    }
    if let TransactionAttribute::Conflicts(conflicts) = &parsed.attributes()[2] {
        assert_eq!(conflicts.hash, UInt256::zero());
    } else {
        panic!("expected Conflicts");
    }
    if let TransactionAttribute::NotaryAssisted(notary) = &parsed.attributes()[3] {
        assert_eq!(notary.nkeys, 3);
    } else {
        panic!("expected NotaryAssisted");
    }
    if let TransactionAttribute::OracleResponse(resp) = &parsed.attributes()[4] {
        assert_eq!(resp.id, 7);
        assert_eq!(resp.code, OracleResponseCode::Timeout);
        assert_eq!(resp.result, b"result");
    } else {
        panic!("expected OracleResponse");
    }
}

#[test]
fn parses_core_attributes_from_json() {
    let conflicts_hash = UInt256::zero().to_string();
    let conflicts_json = {
        let mut obj = Map::new();
        obj.insert("type".to_string(), Value::String("Conflicts".to_string()));
        obj.insert("hash".to_string(), Value::String(conflicts_hash));
        obj
    };
    let conflicts = attribute_from_json(&conflicts_json).unwrap();
    assert!(matches!(conflicts, TransactionAttribute::Conflicts(_)));

    let mut nvb = Map::new();
    nvb.insert(
        "type".to_string(),
        Value::String("NotValidBefore".to_string()),
    );
    nvb.insert(
        "height".to_string(),
        neo_primitives::codec::json::number_value(5f64),
    );
    let nvb_attr = attribute_from_json(&nvb).unwrap();
    assert!(matches!(nvb_attr, TransactionAttribute::NotValidBefore(_)));

    let mut notary = Map::new();
    notary.insert(
        "type".to_string(),
        Value::String("NotaryAssisted".to_string()),
    );
    notary.insert(
        "nkeys".to_string(),
        neo_primitives::codec::json::number_value(2f64),
    );
    let notary_attr = attribute_from_json(&notary).unwrap();
    assert!(matches!(
        notary_attr,
        TransactionAttribute::NotaryAssisted(_)
    ));

    let mut oracle = Map::new();
    oracle.insert(
        "type".to_string(),
        Value::String("OracleResponse".to_string()),
    );
    oracle.insert(
        "id".to_string(),
        neo_primitives::codec::json::number_value(1f64),
    );
    oracle.insert("code".to_string(), Value::String("Timeout".to_string()));
    oracle.insert(
        "result".to_string(),
        Value::String(Base64::encode(b"hello")),
    );
    let oracle_attr = attribute_from_json(&oracle).unwrap();
    assert!(matches!(
        oracle_attr,
        TransactionAttribute::OracleResponse(_)
    ));
}

#[test]
fn stack_item_parses_array_and_struct() {
    let mut child = Map::new();
    child.insert("type".to_string(), Value::String("Integer".to_string()));
    child.insert("value".to_string(), Value::String("5".to_string()));

    let array = vec![Value::Object(child.clone())];
    let mut array_obj = Map::new();
    array_obj.insert("type".to_string(), Value::String("Array".to_string()));
    array_obj.insert("value".to_string(), Value::Array(array.clone()));

    let item_array = RpcUtility::stack_item_from_json(&array_obj).unwrap();
    let StackValue::Array(array_items) = item_array else {
        panic!("expected array");
    };
    assert_eq!(array_items.len(), 1);

    let mut struct_obj = Map::new();
    struct_obj.insert("type".to_string(), Value::String("Struct".to_string()));
    struct_obj.insert("value".to_string(), Value::Array(array));
    let item_struct = RpcUtility::stack_item_from_json(&struct_obj).unwrap();
    let StackValue::Struct(struct_items) = item_struct else {
        panic!("expected struct");
    };
    assert_eq!(struct_items.len(), 1);
}

#[test]
fn stack_item_parses_map() {
    let mut key = Map::new();
    key.insert("type".to_string(), Value::String("ByteString".to_string()));
    key.insert(
        "value".to_string(),
        Value::String(Base64::encode("k".as_bytes())),
    );

    let mut value = Map::new();
    value.insert("type".to_string(), Value::String("Integer".to_string()));
    value.insert("value".to_string(), Value::String("2".to_string()));

    let mut entry = Map::new();
    entry.insert("key".to_string(), Value::Object(key));
    entry.insert("value".to_string(), Value::Object(value));

    let map_array = vec![Value::Object(entry)];
    let mut map_obj = Map::new();
    map_obj.insert("type".to_string(), Value::String("Map".to_string()));
    map_obj.insert("value".to_string(), Value::Array(map_array));

    let item_map = RpcUtility::stack_item_from_json(&map_obj).unwrap();
    let StackValue::Map(map) = item_map else {
        panic!("expected map");
    };
    assert_eq!(map.len(), 1);
}

#[test]
fn stack_item_to_json_emits_array_and_map_shapes() {
    let array = StackValue::Array(vec![StackValue::Integer(5)]);
    assert_eq!(
        serde_json::to_string(&RpcUtility::stack_item_to_json(&array).unwrap()).unwrap(),
        r#"{"type":"Array","value":[{"type":"Integer","value":"5"}]}"#
    );

    let map = StackValue::Map(vec![(
        StackValue::ByteString(b"k".to_vec()),
        StackValue::Boolean(true),
    )]);
    let expected_map = concat!(
        r#"{"type":"Map","value":[{"key":{"type":"ByteString","value":"aw=="},"#,
        r#""value":{"type":"Boolean","value":true}}]}"#,
    );
    assert_eq!(
        serde_json::to_string(&RpcUtility::stack_item_to_json(&map).unwrap()).unwrap(),
        expected_map
    );
}

#[test]
fn parses_oracle_response_code_variants() {
    let string_code =
        parse_oracle_response_code(&Value::String("ConsensusUnreachable".to_string())).unwrap();
    assert_eq!(string_code, OracleResponseCode::ConsensusUnreachable);

    let hex_code = parse_oracle_response_code(&Value::String("0x1f".to_string())).unwrap();
    assert_eq!(hex_code, OracleResponseCode::ContentTypeNotSupported);

    let upper_hex = parse_oracle_response_code(&Value::String("0X1F".to_string())).unwrap();
    assert_eq!(upper_hex, OracleResponseCode::ContentTypeNotSupported);

    // Bare decimal "20" must parse as decimal 20 (0x14 = NotFound), not hex 0x20.
    let decimal_code = parse_oracle_response_code(&Value::String("20".to_string())).unwrap();
    assert_eq!(decimal_code, OracleResponseCode::NotFound);

    // Bare decimal "16" must parse as decimal 16 (0x10 = ProtocolNotSupported), not hex 0x16 (Timeout).
    let decimal_16 = parse_oracle_response_code(&Value::String("16".to_string())).unwrap();
    assert_eq!(decimal_16, OracleResponseCode::ProtocolNotSupported);

    let numeric =
        parse_oracle_response_code(&neo_primitives::codec::json::number_value(0xff as f64))
            .unwrap();
    assert_eq!(numeric, OracleResponseCode::Error);

    assert!(
        parse_oracle_response_code(&neo_primitives::codec::json::number_value(f64::NAN)).is_err()
    );
    assert!(parse_oracle_response_code(&neo_primitives::codec::json::number_value(20.5)).is_err());
    assert!(parse_oracle_response_code(&neo_primitives::codec::json::number_value(-1.0)).is_err());
    assert!(parse_oracle_response_code(&neo_primitives::codec::json::number_value(256.0)).is_err());

    let invalid = parse_oracle_response_code(&Value::String("UnknownCode".to_string()));
    assert!(invalid.is_err());

    // round-trip string mapping
    assert_eq!(
        super::parsing::oracle_response_code_to_str(OracleResponseCode::Timeout),
        "Timeout"
    );
}

#[test]
fn signer_to_json_respects_witness_scope_flags() {
    use neo_protocol::ProtocolSettings;
    use neo_protocol::payloads::{
        Signer, WitnessCondition, WitnessRule, WitnessRuleAction, WitnessScope,
    };

    let settings = ProtocolSettings::default();
    let mut signer_with_scope_empty = Signer::new(
        UInt160::zero(),
        WitnessScope::CUSTOM_CONTRACTS | WitnessScope::CUSTOM_GROUPS | WitnessScope::WITNESS_RULES,
    );
    let json_empty = signer_to_json(&signer_with_scope_empty, &settings);
    assert_eq!(
        json_empty
            .get("allowedcontracts")
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        0
    );
    assert_eq!(
        json_empty
            .get("allowedgroups")
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        0
    );
    assert_eq!(
        json_empty.get("rules").unwrap().as_array().unwrap().len(),
        0
    );

    // Unset scope flags must omit stale vectors.
    signer_with_scope_empty.scopes = WitnessScope::CALLED_BY_ENTRY;
    signer_with_scope_empty
        .allowed_contracts
        .push(UInt160::from([0x11; 20]));
    signer_with_scope_empty.rules.push(WitnessRule {
        action: WitnessRuleAction::Allow,
        condition: WitnessCondition::Boolean { value: true },
    });
    let json_unset = signer_to_json(&signer_with_scope_empty, &settings);
    assert!(json_unset.get("allowedcontracts").is_none());
    assert!(json_unset.get("allowedgroups").is_none());
    assert!(json_unset.get("rules").is_none());
}

#[test]
fn attribute_from_json_rejects_out_of_range_notary_nkeys() {
    use super::attributes::attribute_from_json;
    use neo_protocol::payloads::TransactionAttribute;

    let mut too_large = Map::new();
    too_large.insert(
        "type".to_string(),
        Value::String("NotaryAssisted".to_string()),
    );
    too_large.insert(
        "nkeys".to_string(),
        neo_primitives::codec::json::number_value(256.0),
    );
    assert!(attribute_from_json(&too_large).is_err());

    let mut max_valid = Map::new();
    max_valid.insert(
        "type".to_string(),
        Value::String("NotaryAssisted".to_string()),
    );
    max_valid.insert(
        "nkeys".to_string(),
        neo_primitives::codec::json::number_value(255.0),
    );
    assert_eq!(
        attribute_from_json(&max_valid).unwrap(),
        TransactionAttribute::NotaryAssisted(
            neo_protocol::payloads::notary_assisted::NotaryAssisted::new(255)
        )
    );
}

#[test]
fn numeric_token_parsers_reject_non_finite_fractional_and_out_of_range_inputs() {
    use super::parsing::{parse_i64_token, parse_nonce_token, parse_u32_token, parse_u64_token};

    // parse_u32_token
    assert!(parse_u32_token(&neo_primitives::codec::json::number_value(f64::NAN), "n").is_err());
    assert!(
        parse_u32_token(
            &neo_primitives::codec::json::number_value(f64::INFINITY),
            "n"
        )
        .is_err()
    );
    assert!(parse_u32_token(&neo_primitives::codec::json::number_value(1.5), "n").is_err());
    assert!(parse_u32_token(&neo_primitives::codec::json::number_value(-1.0), "n").is_err());
    assert!(
        parse_u32_token(
            &neo_primitives::codec::json::number_value((u32::MAX as f64) + 1024.0),
            "n"
        )
        .is_err()
    );
    assert_eq!(
        parse_u32_token(
            &neo_primitives::codec::json::number_value(u32::MAX as f64),
            "n"
        )
        .unwrap(),
        u32::MAX
    );

    // parse_u64_token
    assert!(parse_u64_token(&neo_primitives::codec::json::number_value(f64::NAN), "id").is_err());
    assert!(parse_u64_token(&neo_primitives::codec::json::number_value(2.25), "id").is_err());
    assert!(parse_u64_token(&neo_primitives::codec::json::number_value(-1.0), "id").is_err());
    assert!(
        parse_u64_token(
            &neo_primitives::codec::json::number_value(18_446_744_073_709_551_616.0),
            "id"
        )
        .is_err()
    );
    assert_eq!(
        parse_u64_token(&Value::String(u64::MAX.to_string()), "id").unwrap(),
        u64::MAX
    );

    // parse_i64_token
    assert!(
        parse_i64_token(
            &neo_primitives::codec::json::number_value(f64::NEG_INFINITY),
            "v"
        )
        .is_err()
    );
    assert!(parse_i64_token(&neo_primitives::codec::json::number_value(-3.5), "v").is_err());
    assert!(
        parse_i64_token(
            &neo_primitives::codec::json::number_value(9_223_372_036_854_775_808.0),
            "v"
        )
        .is_err()
    );
    assert!(
        parse_i64_token(
            &neo_primitives::codec::json::number_value(-9_223_372_036_854_777_856.0),
            "v"
        )
        .is_err()
    );
    assert_eq!(
        parse_i64_token(
            &neo_primitives::codec::json::number_value(i64::MIN as f64),
            "v"
        )
        .unwrap(),
        i64::MIN
    );

    // parse_nonce_token supports both "0x" and "0X"
    assert_eq!(
        parse_nonce_token(&Value::String("0X0000002a".to_string())).unwrap(),
        42
    );
    assert_eq!(
        parse_nonce_token(&Value::String("0x2a".to_string())).unwrap(),
        42
    );
    assert!(parse_nonce_token(&neo_primitives::codec::json::number_value(1.5)).is_err());
    assert!(parse_nonce_token(&neo_primitives::codec::json::number_value(-1.0)).is_err());
}
