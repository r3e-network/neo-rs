//! Integration tests for Treasury native contract.

mod common;

use common::make_test_engine;
use neo_native_contracts::{NativeContract, TreasuryContract};
use neo_protocol::{Hardfork, ProtocolSettings};
use neo_storage::persistence::PersistenceDataCache;
use std::sync::Arc;

#[test]
fn treasury_has_correct_id() {
    let treasury = TreasuryContract::new();
    assert_eq!(treasury.id(), -11);
}

#[test]
fn treasury_has_correct_name() {
    let treasury = TreasuryContract::new();
    assert_eq!(treasury.name(), "Treasury");
}

#[test]
fn treasury_hash_is_deterministic() {
    let treasury1 = TreasuryContract::new();
    let treasury2 = TreasuryContract::new();
    assert_eq!(treasury1.hash(), treasury2.hash());
}

#[test]
fn treasury_activates_at_hf_faun() {
    let treasury = TreasuryContract::new();
    assert_eq!(treasury.active_in(), Some(Hardfork::HfFaun));
}

#[test]
fn treasury_has_required_methods() {
    let treasury = TreasuryContract::new();
    let methods = treasury.methods();

    let method_names: Vec<&str> = methods.iter().map(|m| m.name.as_str()).collect();
    assert!(method_names.contains(&"verify"));
    assert!(method_names.contains(&"onNEP17Payment"));
    assert!(method_names.contains(&"onNEP11Payment"));
}

#[test]
fn treasury_supports_nep_standards() {
    let treasury = TreasuryContract::new();
    let settings = ProtocolSettings::default();
    let standards = treasury.supported_standards(&settings, 0);

    assert!(standards.contains(&"NEP-26".to_string()));
    assert!(standards.contains(&"NEP-27".to_string()));
    assert!(standards.contains(&"NEP-30".to_string()));
}

#[test]
fn treasury_verify_rejects_a_call_without_committee_witness() {
    let treasury = TreasuryContract::new();
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let mut engine = make_test_engine(snapshot);

    let result = treasury.invoke(&mut engine, "verify", &[]).expect("verify");
    assert_eq!(result, vec![0]);
}

#[test]
fn treasury_accepts_nep17_payment() {
    let treasury = TreasuryContract::new();
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let mut engine = make_test_engine(snapshot);

    let result = treasury.invoke(&mut engine, "onNEP17Payment", &[]);

    assert!(result.is_ok());
    assert_eq!(result.unwrap(), Vec::<u8>::new());
}

#[test]
fn treasury_accepts_nep11_payment() {
    let treasury = TreasuryContract::new();
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let mut engine = make_test_engine(snapshot);

    let result = treasury.invoke(&mut engine, "onNEP11Payment", &[]);

    assert!(result.is_ok());
    assert_eq!(result.unwrap(), Vec::<u8>::new());
}

#[test]
fn treasury_rejects_unknown_method() {
    let treasury = TreasuryContract::new();
    let snapshot = Arc::new(PersistenceDataCache::new(false));
    let mut engine = make_test_engine(snapshot);

    let result = treasury.invoke(&mut engine, "unknownMethod", &[]);
    assert!(result.is_err());
}
