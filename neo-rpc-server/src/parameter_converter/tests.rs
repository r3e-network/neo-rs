use super::*;
use crate::rpc_error::RpcError;
use neo_cryptography::Base64;
use neo_execution::contract_parameter::ContractParameterValue;
use neo_primitives::{UInt160, UInt256};
use neo_protocol::ProtocolSettings;
use neo_protocol::payloads::transaction::MAX_TRANSACTION_ATTRIBUTES;
use neo_wallets::helper::Helper as WalletHelper;
use serde_json::json;

fn ctx() -> ConversionContext {
    ConversionContext::new(ProtocolSettings::default().address_version)
}

fn assert_invalid_params(err: RpcError) {
    assert_eq!(err.code(), RpcError::invalid_params().code());
}

fn signer_entry(account: &str, scopes: &str, extra: Option<(&str, Value)>) -> Value {
    let mut signer = Map::new();
    signer.insert("account".to_string(), Value::String(account.to_string()));
    signer.insert("scopes".to_string(), Value::String(scopes.to_string()));
    if let Some((key, value)) = extra {
        signer.insert(key.to_string(), value);
    }

    let mut entry = Map::new();
    entry.insert("signer".to_string(), Value::Object(signer));
    Value::Object(entry)
}

#[test]
fn numeric_conversion_rejects_fractional_for_integers() {
    let token = json!(1.5);
    let err = ParameterConverter::convert::<u32>(&token, &ctx()).unwrap_err();
    assert_invalid_params(err);
}

#[test]
fn numeric_conversion_rejects_fractional_edges() {
    let token = json!(0.9999999999999);
    let err = ParameterConverter::convert::<i32>(&token, &ctx()).unwrap_err();
    assert_invalid_params(err);

    let token = json!(-0.0000000000001);
    let err = ParameterConverter::convert::<i32>(&token, &ctx()).unwrap_err();
    assert_invalid_params(err);
}

#[test]
fn numeric_conversion_rejects_out_of_range() {
    let token = json!(256.0);
    let err = ParameterConverter::convert::<u8>(&token, &ctx()).unwrap_err();
    assert_invalid_params(err);
}

#[test]
fn numeric_conversion_rejects_negative_for_unsigned() {
    let token = json!(-1.0);
    assert_invalid_params(ParameterConverter::convert::<u8>(&token, &ctx()).unwrap_err());
    assert_invalid_params(ParameterConverter::convert::<u16>(&token, &ctx()).unwrap_err());
    assert_invalid_params(ParameterConverter::convert::<u32>(&token, &ctx()).unwrap_err());
    assert_invalid_params(ParameterConverter::convert::<u64>(&token, &ctx()).unwrap_err());

    let token = json!("-1");
    assert_invalid_params(ParameterConverter::convert::<u32>(&token, &ctx()).unwrap_err());
}

#[test]
fn numeric_conversion_rejects_nan_and_infinity() {
    let token = json!("NaN");
    let err = ParameterConverter::convert::<i32>(&token, &ctx()).unwrap_err();
    assert_invalid_params(err);

    let token = json!("inf");
    let err = ParameterConverter::convert::<i32>(&token, &ctx()).unwrap_err();
    assert_invalid_params(err);
}

#[test]
fn numeric_conversion_accepts_string_and_whitespace() {
    let token = json!("42");
    let value = ParameterConverter::convert::<i32>(&token, &ctx()).expect("numeric");
    assert_eq!(value, 42);

    let token = json!(" 42.0 ");
    let value = ParameterConverter::convert::<i32>(&token, &ctx()).expect("numeric");
    assert_eq!(value, 42);
}

#[test]
fn numeric_conversion_accepts_empty_string_as_zero() {
    let token = json!("");
    let value = ParameterConverter::convert::<i32>(&token, &ctx()).expect("numeric");
    assert_eq!(value, 0);
}

#[test]
fn numeric_conversion_rejects_null() {
    let token = Value::Null;
    let err = ParameterConverter::convert::<i32>(&token, &ctx()).unwrap_err();
    assert_invalid_params(err);
}

#[test]
fn numeric_conversion_rejects_hex_string() {
    let token = json!("0xFF");
    let err = ParameterConverter::convert::<i32>(&token, &ctx()).unwrap_err();
    assert_invalid_params(err);
}

#[test]
fn numeric_conversion_rejects_unsafe_integer_range() {
    let token = json!(format!("{}", MAX_SAFE_INTEGER + 1));
    let err = ParameterConverter::convert::<i64>(&token, &ctx()).unwrap_err();
    assert_invalid_params(err);

    let token = json!(format!("{}", MAX_SAFE_INTEGER + 1));
    let err = ParameterConverter::convert::<u64>(&token, &ctx()).unwrap_err();
    assert_invalid_params(err);
}

#[test]
fn numeric_conversion_rejects_unsafe_integer_numeric() {
    let token = json!((MAX_SAFE_INTEGER as f64) + 1.0);
    let err = ParameterConverter::convert::<i64>(&token, &ctx()).unwrap_err();
    assert_invalid_params(err);

    let token = json!((MAX_SAFE_INTEGER as f64) + 1.0);
    let err = ParameterConverter::convert::<u64>(&token, &ctx()).unwrap_err();
    assert_invalid_params(err);
}

#[test]
fn numeric_conversion_accepts_scientific_notation() {
    let token = json!("1e6");
    let value = ParameterConverter::convert::<i32>(&token, &ctx()).expect("numeric");
    assert_eq!(value, 1_000_000);

    let token = json!("1.5e2");
    let value = ParameterConverter::convert::<i32>(&token, &ctx()).expect("numeric");
    assert_eq!(value, 150);
}

#[test]
fn numeric_conversion_accepts_boolean_tokens() {
    let token = json!(true);
    let value = ParameterConverter::convert::<i32>(&token, &ctx()).expect("numeric");
    assert_eq!(value, 1);

    let token = json!(false);
    let value = ParameterConverter::convert::<i32>(&token, &ctx()).expect("numeric");
    assert_eq!(value, 0);
}

#[test]
fn boolean_conversion_accepts_numeric_tokens() {
    let token = json!(1.0);
    let value = ParameterConverter::convert::<bool>(&token, &ctx()).expect("bool");
    assert!(value);

    let token = json!(0.0);
    let value = ParameterConverter::convert::<bool>(&token, &ctx()).expect("bool");
    assert!(!value);
}

#[test]
fn numeric_conversion_rejects_unsafe_long_string() {
    let token = json!(i64::MIN.to_string());
    let err = ParameterConverter::convert::<i64>(&token, &ctx()).unwrap_err();
    assert_invalid_params(err);
}

#[test]
fn numeric_conversion_rejects_large_double_values() {
    let token = json!(f64::MAX);
    let err = ParameterConverter::convert::<i64>(&token, &ctx()).unwrap_err();
    assert_invalid_params(err);

    let token = json!(f64::MIN);
    let err = ParameterConverter::convert::<i64>(&token, &ctx()).unwrap_err();
    assert_invalid_params(err);
}

#[test]
fn numeric_conversion_rejects_unicode_digits() {
    let token = json!("１２３４");
    let err = ParameterConverter::convert::<i32>(&token, &ctx()).unwrap_err();
    assert_invalid_params(err);
}

#[test]
fn bytes_conversion_rejects_invalid_base64() {
    let token = json!("not-base64");
    let err = ParameterConverter::convert::<Vec<u8>>(&token, &ctx()).unwrap_err();
    assert_invalid_params(err);
}

#[test]
fn bytes_conversion_rejects_unicode_input() {
    let token = json!("😊");
    let err = ParameterConverter::convert::<Vec<u8>>(&token, &ctx()).unwrap_err();
    assert_invalid_params(err);
}

#[test]
fn bytes_conversion_accepts_base64() {
    let token = json!("AQID");
    let bytes = ParameterConverter::convert::<Vec<u8>>(&token, &ctx()).expect("bytes");
    assert_eq!(bytes, vec![1, 2, 3]);
}

#[test]
fn address_conversion_accepts_uint160_string() {
    let token = json!(UInt160::zero().to_string());
    let address = ParameterConverter::convert::<Address>(&token, &ctx()).expect("address");
    assert_eq!(address.script_hash(), &UInt160::zero());
}

#[test]
fn address_conversion_accepts_base58() {
    let version = ctx().address_version;
    let base58 = WalletHelper::to_address(&UInt160::zero(), version);
    let token = json!(base58);
    let address = ParameterConverter::convert::<Address>(&token, &ctx()).expect("address");
    assert_eq!(address.script_hash(), &UInt160::zero());
}

#[test]
fn address_conversion_rejects_invalid_address() {
    let token = json!("invalid-address");
    let err = ParameterConverter::convert::<Address>(&token, &ctx()).unwrap_err();
    assert_invalid_params(err);
}

#[test]
fn address_conversion_rejects_whitespace_wrapped_address() {
    let version = ctx().address_version;
    let base58 = WalletHelper::to_address(&UInt160::zero(), version);
    let token = json!(format!(" {base58} "));
    let err = ParameterConverter::convert::<Address>(&token, &ctx()).unwrap_err();
    assert_invalid_params(err);
}

#[test]
fn address_conversion_truncates_oversized_input() {
    let huge = json!("N".repeat(20_000));
    let err = ParameterConverter::convert::<Address>(&huge, &ctx()).unwrap_err();
    assert_eq!(err.code(), -32602);
    assert!(err.data().unwrap_or("").len() < 128);
}

#[test]
fn address_array_rejects_null_entry() {
    let token = json!([null]);
    let err = ParameterConverter::convert::<Vec<Address>>(&token, &ctx()).unwrap_err();
    assert_invalid_params(err);
}

#[test]
fn address_array_rejects_invalid_address() {
    let token = json!(["invalid-address"]);
    let err = ParameterConverter::convert::<Vec<Address>>(&token, &ctx()).unwrap_err();
    assert_invalid_params(err);
}

#[test]
fn address_array_rejects_non_array_token() {
    let token = json!({});
    let err = ParameterConverter::convert::<Vec<Address>>(&token, &ctx()).unwrap_err();
    assert_invalid_params(err);
}

#[test]
fn address_array_accepts_base58() {
    let version = ctx().address_version;
    let base58 = WalletHelper::to_address(&UInt160::zero(), version);
    let token = json!([base58]);
    let addresses = ParameterConverter::convert::<Vec<Address>>(&token, &ctx()).expect("addresses");
    assert_eq!(addresses.len(), 1);
    assert_eq!(addresses[0].script_hash(), &UInt160::zero());
}

#[test]
fn block_hash_or_index_rejects_invalid_value() {
    let token = json!("not-a-block");
    let err = ParameterConverter::convert::<BlockHashOrIndex>(&token, &ctx()).unwrap_err();
    assert_invalid_params(err);
}

#[test]
fn block_hash_or_index_accepts_numeric() {
    let token = json!(1.0);
    let value = ParameterConverter::convert::<BlockHashOrIndex>(&token, &ctx()).expect("hash");
    assert!(value.is_index());
    assert_eq!(value.as_index().expect("index"), 1);
}

#[test]
fn block_hash_or_index_accepts_numeric_string() {
    let token = json!("1");
    let value = ParameterConverter::convert::<BlockHashOrIndex>(&token, &ctx()).expect("hash");
    assert!(value.is_index());
    assert_eq!(value.as_index().expect("index"), 1);
}

#[test]
fn block_hash_or_index_accepts_hash_string() {
    let hash_text = "0x761a9bb72ca2a63984db0cc43f943a2a25e464f62d1a91114c2b6fbbfd24b51d";
    let token = json!(hash_text);
    let value = ParameterConverter::convert::<BlockHashOrIndex>(&token, &ctx()).expect("hash");
    assert!(!value.is_index());
    assert_eq!(
        value.as_hash().expect("hash"),
        UInt256::parse(hash_text).expect("parse hash")
    );

    let token = json!(hash_text.trim_start_matches("0x"));
    let value = ParameterConverter::convert::<BlockHashOrIndex>(&token, &ctx()).expect("hash");
    assert_eq!(
        value.as_hash().expect("hash"),
        UInt256::parse(hash_text).expect("parse hash")
    );
}

#[test]
fn block_hash_or_index_rejects_negative() {
    let token = json!(-1.0);
    let err = ParameterConverter::convert::<BlockHashOrIndex>(&token, &ctx()).unwrap_err();
    assert_invalid_params(err);

    let token = json!("-1");
    let err = ParameterConverter::convert::<BlockHashOrIndex>(&token, &ctx()).unwrap_err();
    assert_invalid_params(err);
}

#[test]
fn contract_identifier_rejects_empty_string() {
    let token = json!("");
    let err = ParameterConverter::convert::<ContractNameOrHashOrId>(&token, &ctx()).unwrap_err();
    assert_invalid_params(err);
}

#[test]
fn contract_identifier_accepts_numeric() {
    let token = json!(7.0);
    let value = ParameterConverter::convert::<ContractNameOrHashOrId>(&token, &ctx()).expect("id");
    assert!(value.is_id());
    assert_eq!(value.as_id().expect("id"), 7);
}

#[test]
fn contract_identifier_accepts_numeric_string() {
    let token = json!("1");
    let value = ParameterConverter::convert::<ContractNameOrHashOrId>(&token, &ctx()).expect("id");
    assert!(value.is_id());
    assert_eq!(value.as_id().expect("id"), 1);
}

#[test]
fn contract_identifier_accepts_hash_string() {
    let hash_text = "0x1234567890abcdef1234567890abcdef12345678";
    let token = json!(hash_text);
    let value =
        ParameterConverter::convert::<ContractNameOrHashOrId>(&token, &ctx()).expect("hash");
    assert!(value.is_hash());
    assert_eq!(
        value.as_hash().expect("hash"),
        UInt160::parse(hash_text).expect("parse hash")
    );
}

#[test]
fn contract_identifier_treats_short_hash_as_name() {
    let token = json!("0xabc");
    let value =
        ParameterConverter::convert::<ContractNameOrHashOrId>(&token, &ctx()).expect("name");
    assert!(value.is_name());
    let err = value.as_hash().expect_err("not a hash");
    assert_eq!(err.code(), RpcError::invalid_params().code());
}

#[test]
fn uuid_conversion_rejects_invalid_string() {
    let token = json!("not-a-uuid");
    let err = ParameterConverter::convert::<Uuid>(&token, &ctx()).unwrap_err();
    assert_invalid_params(err);
}

#[test]
fn uuid_conversion_accepts_valid_string() {
    let value = Uuid::new_v4();
    let token = json!(value.to_string());
    let parsed = ParameterConverter::convert::<Uuid>(&token, &ctx()).expect("uuid");
    assert_eq!(parsed, value);
}

#[test]
fn signers_reject_invalid_scope_combination() {
    let account = UInt160::zero().to_string();
    let entry = signer_entry(&account, "Global|CustomContracts", None);
    let token = Value::Array(vec![entry]);
    let err = ParameterConverter::convert::<SignersAndWitnesses>(&token, &ctx()).unwrap_err();
    assert_invalid_params(err);
}

#[test]
fn signers_reject_invalid_allowed_group() {
    let entry = signer_entry(
        &UInt160::zero().to_string(),
        "CustomGroups",
        Some(("allowedgroups", json!(["zz"]))),
    );
    let token = Value::Array(vec![entry]);
    let err = ParameterConverter::convert::<SignersAndWitnesses>(&token, &ctx()).unwrap_err();
    assert_invalid_params(err);
}

#[test]
fn signers_reject_invalid_allowed_groups_type() {
    let entry = signer_entry(
        &UInt160::zero().to_string(),
        "CustomGroups",
        Some(("allowedgroups", json!("invalid"))),
    );
    let token = Value::Array(vec![entry]);
    let err = ParameterConverter::convert::<SignersAndWitnesses>(&token, &ctx()).unwrap_err();
    assert_invalid_params(err);
}

#[test]
fn signers_reject_invalid_allowed_contract() {
    let entry = signer_entry(
        &UInt160::zero().to_string(),
        "CustomContracts",
        Some(("allowedcontracts", json!(["invalid"]))),
    );
    let token = Value::Array(vec![entry]);
    let err = ParameterConverter::convert::<SignersAndWitnesses>(&token, &ctx()).unwrap_err();
    assert_invalid_params(err);
}

#[test]
fn signers_reject_invalid_rules() {
    let token = json!([{
        "signer": {
            "account": UInt160::zero().to_string(),
            "scopes": "WitnessRules",
            "rules": "invalid"
        }
    }]);
    let err = ParameterConverter::convert::<SignersAndWitnesses>(&token, &ctx()).unwrap_err();
    assert_invalid_params(err);
}

#[test]
fn signers_reject_null_entry() {
    let token = json!([null]);
    let err = ParameterConverter::convert::<SignersAndWitnesses>(&token, &ctx()).unwrap_err();
    assert_invalid_params(err);
}

#[test]
fn signers_reject_too_many_entries() {
    let entry = signer_entry(&UInt160::zero().to_string(), "CalledByEntry", None);
    let token = Value::Array(vec![entry; MAX_TRANSACTION_ATTRIBUTES + 1]);
    let err = ParameterConverter::convert::<SignersAndWitnesses>(&token, &ctx()).unwrap_err();
    assert_invalid_params(err);
}

#[test]
fn signers_reject_missing_account_field() {
    let token = json!([{ "scopes": "CalledByEntry" }]);
    let err = ParameterConverter::convert::<SignersAndWitnesses>(&token, &ctx()).unwrap_err();
    assert_invalid_params(err);
}

#[test]
fn signers_reject_missing_scopes_field() {
    let token = json!([{ "account": UInt160::zero().to_string() }]);
    let err = ParameterConverter::convert::<SignersAndWitnesses>(&token, &ctx()).unwrap_err();
    assert_invalid_params(err);
}

#[test]
fn signers_reject_invalid_scope_value() {
    let token = json!([{
        "account": UInt160::zero().to_string(),
        "scopes": "InvalidScopeValue"
    }]);
    let err = ParameterConverter::convert::<SignersAndWitnesses>(&token, &ctx()).unwrap_err();
    assert_invalid_params(err);
}

#[test]
fn signers_reject_invalid_allowed_contracts_type() {
    let token = json!([{
        "account": UInt160::zero().to_string(),
        "scopes": "CustomContracts",
        "allowedcontracts": "invalid"
    }]);
    let err = ParameterConverter::convert::<SignersAndWitnesses>(&token, &ctx()).unwrap_err();
    assert_invalid_params(err);
}

#[test]
fn signers_accept_flat_entry() {
    let token = json!([{
        "account": UInt160::zero().to_string(),
        "scopes": "CalledByEntry"
    }]);
    let parsed =
        ParameterConverter::convert::<SignersAndWitnesses>(&token, &ctx()).expect("signers");
    assert_eq!(parsed.signers().len(), 1);
    assert!(parsed.witnesses().is_empty());
}

#[test]
fn signers_accept_base58_account() {
    let version = ctx().address_version;
    let base58 = WalletHelper::to_address(&UInt160::zero(), version);
    let token = json!([{
        "account": base58,
        "scopes": "CalledByEntry"
    }]);
    let parsed =
        ParameterConverter::convert::<SignersAndWitnesses>(&token, &ctx()).expect("signers");
    assert_eq!(parsed.signers().len(), 1);
    assert_eq!(parsed.signers()[0].account, UInt160::zero());
}

#[test]
fn signers_accept_flat_entry_with_witness() {
    let token = json!([{
        "account": UInt160::zero().to_string(),
        "scopes": "CalledByEntry",
        "invocation": "SGVsbG8K",
        "verification": "V29ybGQK"
    }]);
    let parsed =
        ParameterConverter::convert::<SignersAndWitnesses>(&token, &ctx()).expect("signers");
    assert_eq!(parsed.signers().len(), 1);
    assert_eq!(parsed.witnesses().len(), 1);
    let witness = &parsed.witnesses()[0];
    assert_eq!(
        witness.invocation_script(),
        Base64::decode("SGVsbG8K").expect("decode invocation")
    );
    assert_eq!(
        witness.verification_script(),
        Base64::decode("V29ybGQK").expect("decode verification")
    );
}

#[test]
fn signers_reject_invalid_witness_invocation() {
    let token = json!([{
        "account": UInt160::zero().to_string(),
        "scopes": "CalledByEntry",
        "invocation": "not-base64"
    }]);
    let err = ParameterConverter::convert::<SignersAndWitnesses>(&token, &ctx()).unwrap_err();
    assert_invalid_params(err);
}

#[test]
fn signers_reject_invalid_witness_verification() {
    let token = json!([{
        "account": UInt160::zero().to_string(),
        "scopes": "CalledByEntry",
        "verification": "not-base64"
    }]);
    let err = ParameterConverter::convert::<SignersAndWitnesses>(&token, &ctx()).unwrap_err();
    assert_invalid_params(err);
}

#[test]
fn contract_parameters_accept_valid_array() {
    let token = json!([{
        "value": "test",
        "type": "String"
    }]);

    let params =
        ParameterConverter::convert::<Vec<ContractParameter>>(&token, &ctx()).expect("params");
    assert_eq!(params.len(), 1);
    assert!(matches!(
        &params[0].value,
        ContractParameterValue::String(value) if value == "test"
    ));
}

#[test]
fn contract_parameters_reject_null_entry() {
    let token = json!([null]);
    let err = ParameterConverter::convert::<Vec<ContractParameter>>(&token, &ctx()).unwrap_err();
    assert_invalid_params(err);
}
