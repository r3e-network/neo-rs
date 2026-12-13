#![allow(unused_imports)]

use super::super::*;
use super::*;
use crate::rpc_server_settings::RpcServerConfig;
use neo_cryptography::Hex;
use neo_protocol::witness::Witness as LedgerWitness;
use neo_rpc_client::models::RpcRawMemPool;
// `TrimmedBlock::try_from_block` and the RPC converters operate on the execution block
// representation owned by `neo-protocol`, matching the native `LedgerContract` API.
use crate::test_support::{
    build_signed_transaction, encode_transaction_record, find_handler, mint_gas, parse_object,
    store_contract_state, test_system, test_system_with,
};
use neo_codec::SerializableExtensions as SerializableExt;
use neo_codec::{MemoryReader, Serializable};
use neo_native_contracts::native::LedgerContract;
use neo_native_contracts::native::trimmed_block::TrimmedBlock;
use neo_primitives::VerifyResult;
use neo_primitives::{UInt160, UInt256, WitnessScope};
use neo_protocol::ProtocolSettings;
use neo_protocol::execution::Block as LedgerBlock;
use neo_protocol::execution::BlockHeader as LedgerBlockHeader;
use neo_protocol::payloads::Signer;
use neo_protocol::payloads::block::Block;
use neo_protocol::payloads::transaction::Transaction;
use neo_protocol::witness::Witness;
use neo_smart_contract::contract_state::{ContractState, NefFile};
use neo_smart_contract::manifest::ContractManifest;
use neo_storage::{StorageItem, StorageKey};
use neo_vm::BinarySerializer;
use neo_vm::ExecutionEngineLimits;
use neo_vm::{OpCode, StackValue};
use neo_wallets::KeyPair;
use num_bigint::BigInt;
use std::collections::{HashMap, HashSet};

#[tokio::test(flavor = "multi_thread")]
async fn get_storage_and_find_storage_accept_raw_numeric_contract_id() {
    let system = test_system();
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let get_storage = find_handler(&handlers, "getstorage");
    let find_storage = find_handler(&handlers, "findstorage");

    let contract_id = 4242i32;
    let key_bytes = vec![0xAAu8, 0x01];
    let val_bytes = vec![0xBBu8, 0x02];
    let mut store = system.context().store_snapshot_cache();
    store.add(
        neo_storage::StorageKey::new(contract_id, key_bytes.clone()),
        neo_storage::StorageItem::from_bytes(val_bytes.clone()),
    );
    store.commit();

    let res = (get_storage.callback())(
        &server,
        &[
            json!(contract_id),
            Value::String(Base64::encode(&key_bytes)),
        ],
    )
    .expect("getstorage by numeric id without ContractState");
    assert_eq!(res.as_str(), Some(Base64::encode(&val_bytes).as_str()));

    let found = (find_storage.callback())(
        &server,
        &[json!(contract_id), Value::String(Base64::encode([0xAAu8]))],
    )
    .expect("findstorage by numeric id without ContractState");
    assert_eq!(found["results"][0]["key"], Base64::encode(&key_bytes));
    assert_eq!(found["results"][0]["value"], Base64::encode(&val_bytes));
}

#[tokio::test(flavor = "multi_thread")]
async fn get_committee_returns_sorted_ecpoints_from_unsorted_cache() {
    use neo_native_contracts::native::NativeContract;
    use neo_vm::StackItem;

    let system = test_system();
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getcommittee");

    let k1 = KeyPair::from_private_key(&[0x11u8; 32])
        .expect("k1")
        .get_public_key_point()
        .expect("p1");
    let k2 = KeyPair::from_private_key(&[0x22u8; 32])
        .expect("k2")
        .get_public_key_point()
        .expect("p2");
    let k3 = KeyPair::from_private_key(&[0x33u8; 32])
        .expect("k3")
        .get_public_key_point()
        .expect("p3");

    let mut expected = vec![k1, k2, k3];
    expected.sort();
    // Deliberately store descending-by-ECPoint (like vote-ordered cache when k_max has highest votes).
    let mut unsorted = expected.clone();
    unsorted.reverse();

    let items: Vec<StackItem> = unsorted
        .iter()
        .enumerate()
        .map(|(i, pt)| {
            StackItem::from_struct(vec![
                StackItem::ByteString(pt.to_bytes()),
                StackItem::from_int(1_000 - i as i64),
            ])
        })
        .collect();
    let encoded = BinarySerializer::serialize(
        &StackItem::from_array(items),
        &ExecutionEngineLimits::default(),
    )
    .expect("serialize committee cache");

    let neo_id = neo_native_contracts::native::NeoToken::new().id();
    let mut store = system.context().store_snapshot_cache();
    store.add(
        StorageKey::new(neo_id, vec![14u8]),
        StorageItem::from_bytes(encoded),
    );
    store.commit();

    let result = (handler.callback())(&server, &[]).expect("getcommittee");
    let expected_hex: Vec<Value> = expected
        .iter()
        .map(|pt| Value::String(Hex::encode(pt.as_bytes())))
        .collect();
    assert_eq!(result, Value::Array(expected_hex));
}
