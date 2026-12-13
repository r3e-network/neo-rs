//! Integration tests for GAS token native contract.

mod common;

use common::make_test_engine;
use neo_native_contracts::{GasToken, NativeContract};
use neo_primitives::UInt160;
use neo_protocol::ProtocolSettings;
use neo_storage::persistence::PersistenceDataCache;
use num_bigint::BigInt;
use std::sync::Arc;

#[test]
fn gas_token_has_correct_id() {
    let gas = GasToken::new();
    assert_eq!(gas.id(), -6);
}

#[test]
fn gas_token_has_correct_name() {
    let gas = GasToken::new();
    assert_eq!(gas.name(), "GasToken");
}

#[test]
fn gas_token_hash_is_deterministic() {
    let gas1 = GasToken::new();
    let gas2 = GasToken::new();
    assert_eq!(gas1.hash(), gas2.hash());
}

#[test]
fn gas_token_symbol_is_gas() {
    let gas = GasToken::new();
    assert_eq!(gas.symbol(), "GAS");
}

#[test]
fn gas_token_has_8_decimals() {
    let gas = GasToken::new();
    assert_eq!(gas.decimals(), 8);
}

#[test]
fn gas_token_is_always_active() {
    let gas = GasToken::new();
    let settings = ProtocolSettings::default();
    assert!(gas.is_active(&settings, 0));
    assert!(gas.is_active(&settings, 1000));
    assert!(gas.is_active(&settings, u32::MAX));
}

#[test]
fn gas_token_supports_nep17() {
    let gas = GasToken::new();
    let settings = ProtocolSettings::default();
    let standards = gas.supported_standards(&settings, 0);
    assert!(standards.contains(&"NEP-17".to_string()));
}

#[test]
fn gas_token_active_in_returns_none() {
    let gas = GasToken::new();
    assert_eq!(gas.active_in(), None);
}

#[test]
fn gas_token_has_required_methods() {
    let gas = GasToken::new();
    let methods = gas.methods();

    let method_names: Vec<&str> = methods.iter().map(|m| m.name.as_str()).collect();
    assert!(method_names.contains(&"symbol"));
    assert!(method_names.contains(&"decimals"));
    assert!(method_names.contains(&"totalSupply"));
    assert!(method_names.contains(&"balanceOf"));
    assert!(method_names.contains(&"transfer"));
}

#[test]
fn gas_token_total_supply_method_exists() {
    let gas = GasToken::new();
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let mut engine = make_test_engine(snapshot);

    // An empty store has minted nothing yet.
    let result = gas
        .invoke(&mut engine, "totalSupply", &[])
        .expect("totalSupply");
    assert_eq!(BigInt::from_signed_bytes_le(&result), BigInt::from(0));
}

#[test]
fn gas_token_balance_of_unknown_account_returns_zero() {
    let gas = GasToken::new();
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let mut engine = make_test_engine(snapshot);

    let account = UInt160::zero();
    let result = gas
        .invoke(&mut engine, "balanceOf", &[account.to_array().to_vec()])
        .expect("balanceOf");
    assert_eq!(BigInt::from_signed_bytes_le(&result), BigInt::from(0));
}

#[test]
fn gas_token_rejects_unknown_method() {
    let gas = GasToken::new();
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let mut engine = make_test_engine(snapshot);

    let result = gas.invoke(&mut engine, "unknownMethod", &[]);
    assert!(result.is_err());
}

#[test]
fn gas_token_burning_to_zero_retains_total_supply_key_with_empty_bytes() {
    use neo_storage::StorageKey;

    let gas = GasToken::new();
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let mut engine = make_test_engine(Arc::clone(&snapshot));
    let account = UInt160::from_bytes(&[0x33; 20]).unwrap();
    let amount = BigInt::from(500);

    gas.mint(&mut engine, &account, &amount, false)
        .expect("mint");
    assert_eq!(gas.total_supply_snapshot(snapshot.as_ref()), amount);

    gas.burn(&mut engine, &account, &amount).expect("burn");
    assert_eq!(
        gas.total_supply_snapshot(snapshot.as_ref()),
        BigInt::from(0)
    );
    let stored = snapshot
        .get(&StorageKey::new(gas.id(), vec![11]))
        .expect("PREFIX_TOTAL_SUPPLY must remain present after burning to zero");
    assert!(
        stored.value_bytes().is_empty(),
        "zero total supply must be encoded as empty byte slice []"
    );
}
