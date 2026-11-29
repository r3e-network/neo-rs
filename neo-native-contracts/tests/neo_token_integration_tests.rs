//! Integration tests for NEO token native contract.

mod common;

use common::make_test_engine;
use neo_native_contracts::{NativeContract, NeoToken};
use neo_protocol::ProtocolSettings;
use neo_storage::persistence::PersistenceDataCache;
use num_bigint::BigInt;
use std::sync::Arc;

#[test]
fn neo_token_has_correct_id() {
    let neo = NeoToken::new();
    assert_eq!(neo.id(), -5);
}

#[test]
fn neo_token_has_correct_name() {
    let neo = NeoToken::new();
    assert_eq!(neo.name(), "NeoToken");
}

#[test]
fn neo_token_hash_is_deterministic() {
    let neo1 = NeoToken::new();
    let neo2 = NeoToken::new();
    assert_eq!(neo1.hash(), neo2.hash());
}

#[test]
fn neo_token_symbol_is_neo() {
    let neo = NeoToken::new();
    assert_eq!(neo.symbol(), "NEO");
}

#[test]
fn neo_token_has_0_decimals() {
    let neo = NeoToken::new();
    assert_eq!(neo.decimals(), 0);
}

#[test]
fn neo_token_is_always_active() {
    let neo = NeoToken::new();
    let settings = ProtocolSettings::default();
    assert!(neo.is_active(&settings, 0));
    assert!(neo.is_active(&settings, 1000));
    assert!(neo.is_active(&settings, u32::MAX));
}

#[test]
fn neo_token_supports_nep17() {
    let neo = NeoToken::new();
    let settings = ProtocolSettings::default();
    let standards = neo.supported_standards(&settings, 0);
    assert!(standards.contains(&"NEP-17".to_string()));
}

#[test]
fn neo_token_active_in_returns_none() {
    let neo = NeoToken::new();
    assert_eq!(neo.active_in(), None);
}

#[test]
fn neo_token_has_required_methods() {
    let neo = NeoToken::new();
    let methods = neo.methods();

    let method_names: Vec<&str> = methods.iter().map(|m| m.name.as_str()).collect();
    assert!(method_names.contains(&"symbol"));
    assert!(method_names.contains(&"decimals"));
    assert!(method_names.contains(&"totalSupply"));
    assert!(method_names.contains(&"balanceOf"));
    assert!(method_names.contains(&"transfer"));
}

#[test]
fn neo_token_has_governance_methods() {
    let neo = NeoToken::new();
    let methods = neo.methods();

    let method_names: Vec<&str> = methods.iter().map(|m| m.name.as_str()).collect();
    assert!(method_names.contains(&"registerCandidate"));
    assert!(method_names.contains(&"unregisterCandidate"));
    assert!(method_names.contains(&"vote"));
    assert!(method_names.contains(&"getCandidates"));
    assert!(method_names.contains(&"getCommittee"));
}

#[test]
fn neo_token_total_supply_is_100_million() {
    let neo = NeoToken::new();
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let mut engine = make_test_engine(snapshot);

    let result = neo
        .invoke(&mut engine, "totalSupply", &[])
        .expect("totalSupply");
    assert_eq!(
        BigInt::from_signed_bytes_le(&result),
        BigInt::from(100_000_000)
    );
}

#[test]
fn neo_token_rejects_unknown_method() {
    let neo = NeoToken::new();
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let mut engine = make_test_engine(snapshot);

    let result = neo.invoke(&mut engine, "unknownMethod", &[]);
    assert!(result.is_err());
}
