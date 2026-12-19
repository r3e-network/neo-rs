#![allow(unused_imports)]

use super::super::*;
use super::*;
use crate::client::models::RpcRawMemPool;
use crate::rpc_server_settings::RpcServerConfig;
use neo_cryptography::Hex;
use neo_protocol::witness::Witness as LedgerWitness;
// `TrimmedBlock::try_from_block` and the RPC converters operate on the execution block
// representation owned by `neo-protocol`, matching the native `LedgerContract` API.
use crate::test_support::{
    build_signed_transaction, encode_transaction_record, find_handler, mint_gas, parse_object,
    store_contract_state, test_system, test_system_with,
};
use neo_execution::contract_state::{ContractState, NefFile};
use neo_execution::manifest::ContractManifest;
use neo_execution::native::LedgerContract;
use neo_execution::native::trimmed_block::TrimmedBlock;
use neo_primitives::VerifyResult;
use neo_primitives::codec::SerializableExtensions as SerializableExt;
use neo_primitives::codec::{MemoryReader, Serializable};
use neo_primitives::{UInt160, UInt256, WitnessScope};
use neo_protocol::ProtocolSettings;
use neo_protocol::payloads::Block as LedgerBlock;
use neo_protocol::payloads::Header as LedgerBlockHeader;
use neo_protocol::payloads::Signer;
use neo_protocol::payloads::block::Block;
use neo_protocol::payloads::transaction::Transaction;
use neo_protocol::witness::Witness;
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
    use neo_execution::native::NativeContract;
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
                StackItem::from_byte_string(pt.to_bytes()),
                StackItem::from_int(1_000 - i as i64),
            ])
        })
        .collect();
    let encoded = BinarySerializer::serialize(
        &StackItem::from_array(items),
        &ExecutionEngineLimits::default(),
    )
    .expect("serialize committee cache");

    let neo_id = neo_execution::native::NeoToken::new().id();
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

#[tokio::test(flavor = "multi_thread")]
async fn zero_dom_raw_callbacks_match_dom_json_byte_for_byte() {
    let system = test_system();
    let server = RpcServer::new(system, RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let cases: &[(&str, Vec<Value>)] = &[
        ("getbestblockhash", vec![]),
        ("getblockcount", vec![]),
        ("getblockheadercount", vec![]),
        ("getblockhash", vec![json!(0)]),
        ("getblocksysfee", vec![json!(0)]),
        ("getblockheader", vec![json!(0), json!(false)]),
        ("getblockheader", vec![json!(0), json!(true)]),
        ("getblock", vec![json!(0), json!(false)]),
        ("getblock", vec![json!(0), json!(true)]),
    ];

    for (name, params) in cases {
        let handler = find_handler(&handlers, name);
        let dom = (handler.callback())(&server, params)
            .unwrap_or_else(|e| panic!("{name} DOM failed: {e:?}"));
        let expected = serde_json::to_vec(&dom).expect("serialize dom");
        let raw_cb = handler
            .raw_callback()
            .unwrap_or_else(|| panic!("{name} missing raw_callback"));
        let actual = (raw_cb)(&server, params)
            .unwrap_or_else(|e| panic!("{name} raw failed: {e:?}"));
        assert_eq!(
            String::from_utf8(actual).expect("utf8 raw"),
            String::from_utf8(expected).expect("utf8 dom"),
            "raw_callback mismatch for {name} params={params:?}"
        );
    }
}
