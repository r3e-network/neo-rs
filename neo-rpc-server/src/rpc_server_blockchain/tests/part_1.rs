#![allow(unused_imports)]

use super::super::*;
use super::*;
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
async fn get_raw_mem_pool_defaults_to_verified_hashes() {
    let system = test_system();
    let server = RpcServer::new(system, RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getrawmempool");

    let result = (handler.callback())(&server, &[]).expect("getrawmempool");
    let array = result.as_array().expect("array result");
    assert!(array.is_empty());
}

#[tokio::test]
async fn get_raw_mem_pool_preserves_numeric_flags_and_verified_only_default() {
    let system = test_system();
    let tx = make_transaction(7);
    assert!(system.mempool().lock().insert_unverified(tx.clone()));
    let server = RpcServer::new(system, RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getrawmempool");
    assert!(!handler.is_inline_safe());
    let raw = handler.raw_callback().expect("direct pool response");
    let read = |params: &[Value]| {
        let value = RpcServerBlockchain::get_raw_mem_pool(&server, params);
        let bytes = raw(&server, params);
        match &value {
            Ok(payload) => assert_eq!(bytes.unwrap(), serde_json::to_vec(payload).unwrap()),
            Err(error) => assert_eq!(bytes.unwrap_err().code(), error.code()),
        }
        value
    };
    for params in [
        vec![],
        vec![json!(0)],
        vec![json!(false)],
        vec![Value::Null],
        vec![json!("")],
    ] {
        assert_eq!(read(&params).unwrap(), json!([]));
    }
    let expected = json!({"height":0,"verified":[],"unverified":[tx.hash().to_string()]});
    for flag in [
        json!(true),
        json!(1),
        json!(-1),
        json!(2),
        json!(1.5),
        json!("1"),
        json!("false"),
        json!([]),
        json!({}),
    ] {
        assert_eq!(read(&[flag]).unwrap(), expected);
    }
    store_storage_item(
        &mut server.system().context().store_snapshot_cache(),
        LedgerContract::ID,
        &[neo_execution::native::ledger_contract::PREFIX_CURRENT_BLOCK],
        &[0xff],
    );
    assert!(read(&[json!(true)]).is_err());
    assert_eq!(read(&[]).unwrap(), json!([]));
}

#[test]
fn get_raw_mem_pool_bytes_preserve_verified_order_and_max_height() {
    let first = UInt256::from_bytes(&[0x17; 32]).unwrap();
    let second = UInt256::from_bytes(&[0x03; 32]).unwrap();
    for verbose in [false, true] {
        let view = || MemPoolSnapshot {
            verified: vec![first, second],
            verbose: verbose.then(|| (u32::MAX, vec![UInt256::zero()])),
        };
        let expected = view().into_value();
        let bytes = view().into_raw().unwrap();
        assert_eq!(bytes, serde_json::to_vec(&expected).unwrap());
        let verified = if verbose {
            &expected["verified"]
        } else {
            &expected
        };
        assert_eq!(verified, &json!([first.to_string(), second.to_string()]));
    }
}

#[test]
fn get_raw_mem_pool_bytes_match_uint256_across_batch_edges() {
    // Every byte position differs. Reversing the whole batch, or forgetting
    // to reverse one hash, must produce a different response.
    let hashes: Vec<UInt256> = (0u8..=u8::MAX)
        .map(|n| UInt256::from(std::array::from_fn(|i| n.wrapping_add(i as u8))))
        .collect();
    for hash in &hashes {
        assert_eq!(
            json_hash(*hash),
            serde_json::to_vec(&hash.to_string()).unwrap()
        );
    }
    for len in [0, 1, 2, 31, 32, 33, 63, 64, 65, 255, 256] {
        for verbose in [false, true] {
            let view = || MemPoolSnapshot {
                verified: hashes[..len].to_vec(),
                verbose: verbose.then(|| (0, hashes[..len].iter().rev().copied().collect())),
            };
            let expected = serde_json::to_vec(&view().into_value()).unwrap();
            assert_eq!(view().into_raw().unwrap(), expected);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "local value and raw getrawmempool serialization timings"]
async fn measure_mempool_rpc_callbacks() {
    use std::{hint::black_box, time::Instant};
    let system = test_system();
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getrawmempool");
    let value = handler.callback();
    let raw = handler.raw_callback();
    let params = [json!(true)];
    let encode = |direct| {
        if direct && let Some(raw) = &raw {
            return raw(&server, &params).unwrap();
        }
        serde_json::to_vec(&value(&server, &params).unwrap()).unwrap()
    };
    let pool = system.mempool();
    let mut last = 0;
    for (count, iterations) in [(0, 1000), (2, 1000), (512, 32), (4096, 7), (50000, 2)] {
        {
            let mut guard = pool.lock();
            for nonce in last..count {
                let mut tx = make_transaction(nonce);
                tx.set_valid_until_block(42);
                assert!(guard.insert_unverified(tx));
            }
        }
        last = count;
        let expected = encode(false);
        assert!(expected == encode(true));
        let mut timings = [Vec::new(), Vec::new()];
        for _ in 0..4 {
            for direct in [false, true, true, false] {
                let started = Instant::now();
                for _ in 0..iterations {
                    assert_eq!(black_box(encode(direct)).len(), expected.len());
                }
                timings[usize::from(direct)].push(started.elapsed().as_nanos() / iterations);
            }
        }
        for group in &mut timings {
            group.sort_unstable();
        }
        let median = |group: &Vec<u128>| (group[3] + group[4]) / 2;
        eprintln!(
            "items={count} bytes={} raw={} value_ns={} selected_ns={}",
            expected.len(),
            raw.is_some(),
            median(&timings[0]),
            median(&timings[1])
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn get_raw_mem_pool_verbose_roundtrips_into_client_model() {
    let system = test_system();
    let server = RpcServer::new(system, RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getrawmempool");

    let params = [Value::Bool(true)];
    let result = (handler.callback())(&server, &params).expect("getrawmempool verbose");
    let parsed = parse_object(&result);
    assert!(parsed["height"].as_u64().is_some());
    assert!(parsed["verified"].as_array().expect("verified").is_empty());
    assert!(
        parsed["unverified"]
            .as_array()
            .expect("unverified")
            .is_empty()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn get_raw_mem_pool_mixed_verified_and_unverified() {
    let settings = ProtocolSettings::default();
    let system = test_system_with(settings.clone());
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getrawmempool");

    let keypair_a = KeyPair::from_private_key(&[0x11u8; 32]).expect("keypair a");
    let keypair_b = KeyPair::from_private_key(&[0x22u8; 32]).expect("keypair b");
    let keypair_c = KeyPair::from_private_key(&[0x33u8; 32]).expect("keypair c");

    let account_a = keypair_a.get_script_hash();
    let account_b = keypair_b.get_script_hash();
    let account_c = keypair_c.get_script_hash();

    let mut store = system.context().store_snapshot_cache();
    let funded = BigInt::from(50_0000_0000i64);
    mint_gas(&mut store, &settings, account_a, funded.clone());
    mint_gas(&mut store, &settings, account_b, funded.clone());
    mint_gas(&mut store, &settings, account_c, funded);
    store.commit();

    let tx1 = build_signed_transaction(&settings, &keypair_a, 1, 0);
    let tx2 = build_signed_transaction(&settings, &keypair_b, 2, 0);
    let tx3 = build_signed_transaction(&settings, &keypair_c, 3, 0);

    let pool_arc = system.mempool();
    {
        let mut pool = pool_arc.lock();
        assert_eq!(
            pool.try_add(tx1.clone(), store.data_cache(), &settings),
            VerifyResult::Succeed
        );
        assert_eq!(
            pool.try_add(tx2.clone(), store.data_cache(), &settings),
            VerifyResult::Succeed
        );

        let mut block = Block::new();
        block.header.set_index(1);
        pool.update_pool_for_block_persisted(&block, store.data_cache(), &settings, true);

        assert_eq!(
            pool.try_add(tx3.clone(), store.data_cache(), &settings),
            VerifyResult::Succeed
        );
    }

    let params = [Value::Bool(true)];
    let result = (handler.callback())(&server, &params).expect("getrawmempool verbose");
    let parsed = parse_object(&result);

    let verified_hashes: HashSet<String> = parsed["verified"]
        .as_array()
        .expect("verified")
        .iter()
        .map(|v| v.as_str().expect("tx hash").to_string())
        .collect();
    let unverified_hashes: HashSet<String> = parsed["unverified"]
        .as_array()
        .expect("unverified")
        .iter()
        .map(|v| v.as_str().expect("tx hash").to_string())
        .collect();

    assert!(verified_hashes.contains(&tx3.hash().to_string()));
    assert!(unverified_hashes.contains(&tx1.hash().to_string()));
    assert!(unverified_hashes.contains(&tx2.hash().to_string()));
    assert_eq!(verified_hashes.len(), 1);
    assert_eq!(unverified_hashes.len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn get_best_block_hash_reflects_current_state() {
    let system = test_system();
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getbestblockhash");

    let mut store = system.context().store_snapshot_cache();
    let hash = UInt256::zero();
    let index = 100u32;
    let mut current_bytes = Vec::with_capacity(36);
    current_bytes.extend_from_slice(&hash.to_bytes());
    current_bytes.extend_from_slice(&index.to_le_bytes());
    let key = StorageKey::new(LedgerContract::ID, vec![0x0c]);
    store.add(key, StorageItem::from_bytes(current_bytes));
    store.commit();

    let result = (handler.callback())(&server, &[]).expect("get best block hash");
    assert_eq!(result.as_str().expect("hash"), hash.to_string());
}

#[tokio::test(flavor = "multi_thread")]
async fn get_block_count_defaults_to_one() {
    let system = test_system();
    let server = RpcServer::new(system, RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getblockcount");

    let result = (handler.callback())(&server, &[]).expect("get block count");
    assert_eq!(result.as_u64().unwrap_or_default(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn get_block_header_count_defaults_to_one() {
    let system = test_system();
    let server = RpcServer::new(system, RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getblockheadercount");

    let result = (handler.callback())(&server, &[]).expect("get block header count");
    assert_eq!(result.as_u64().unwrap_or_default(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn get_block_hash_reports_hash_for_height() {
    let system = test_system();
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getblockhash");

    let block = make_ledger_block(
        &system.context().store_cache(),
        1,
        vec![make_transaction(1)],
    );
    let mut store = system.context().store_snapshot_cache();
    store_block(&mut store, &block);

    let params = [Value::Number(1u32.into())];
    let result = (handler.callback())(&server, &params).expect("get block hash");
    assert_eq!(result.as_str().expect("hash"), block.hash().to_string());
}

#[tokio::test]
async fn missing_index_below_tip_distinguishes_height_from_block_errors() {
    let system = test_system();
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let block = make_ledger_block(&system.store_cache(), 2, vec![]);
    store_block(&mut system.context().store_snapshot_cache(), &block);
    let args = [json!(1)];
    for (name, code) in [
        ("getblockhash", -109),
        ("getblock", -101),
        ("getblockheader", -101),
    ] {
        let handler = find_handler(&handlers, name);
        let raw = handler.raw_callback().unwrap();
        let error = (handler.callback())(&server, &args).unwrap_err();
        assert_eq!(error.code(), code);
        assert_eq!(raw(&server, &args).unwrap_err().code(), code);
    }
}

#[tokio::test]
async fn get_block_hash_converts_uint32_like_parameter_converter() {
    let system = test_system();
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getblockhash");
    let raw = handler.raw_callback().unwrap();
    let block = make_ledger_block(&system.store_cache(), 1, vec![]);
    store_block(&mut system.context().store_snapshot_cache(), &block);

    for (height, forms) in [
        (
            0,
            vec![
                json!("0"),
                json!("0000"),
                json!(0.0),
                json!(-0.0),
                json!(""),
                json!(false),
                json!("  +0 \0"),
                json!("-0"),
                json!("-.0"),
                json!("0e0"),
                json!("5e-324"),
                json!(f64::from_bits(1)),
            ],
        ),
        (
            1,
            vec![
                json!("1"),
                json!("001"),
                json!(1.0),
                json!(true),
                json!("+1.0"),
                json!(" 10e-1\n"),
            ],
        ),
    ] {
        let expected = (handler.callback())(&server, &[json!(height)]).unwrap();
        let expected_bytes = serde_json::to_vec(&expected).unwrap();
        for form in forms {
            let args = &[form];
            assert_eq!((handler.callback())(&server, args).unwrap(), expected);
            assert_eq!(raw(&server, args).unwrap(), expected_bytes);
        }
    }
    for form in [
        json!("4294967295"),
        json!(4294967295.0),
        json!("+4294967295.0"),
        json!(1e5),
    ] {
        let args = &[form];
        let err = (handler.callback())(&server, args).unwrap_err();
        assert_eq!(err.code(), -109);
        assert_eq!(raw(&server, args).unwrap_err().code(), -109);
    }
}

#[tokio::test]
async fn block_reads_reject_invalid_parameters_before_snapshot() {
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

    let system = test_system();
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let snapshots = std::sync::Arc::new(AtomicUsize::new(0));
    let count = snapshots.clone();
    system.store().on_new_snapshot(Box::new(move |_, _| {
        count.fetch_add(1, SeqCst);
    }));

    for (name, parameter, label) in [
        ("getblockhash", "height", "Invalid System.UInt32 value"),
        (
            "getblock",
            "blockHashOrIndex",
            "Invalid block hash or index format",
        ),
        (
            "getblockheader",
            "blockHashOrIndex",
            "Invalid block hash or index format",
        ),
        ("getrawtransaction", "hash", "Invalid UInt256"),
        ("gettransactionheight", "hash", "Invalid UInt256"),
    ] {
        let handler = find_handler(&handlers, name);
        let raw = handler.raw_callback().unwrap();
        let check = |args: &[Value], expected: &str| {
            let err = (handler.callback())(&server, args).unwrap_err();
            assert_eq!(err.code(), -32602, "{name} {args:?}");
            assert_eq!(err.data(), Some(expected), "{name} {args:?}");
            assert_eq!(raw(&server, args).unwrap_err(), err);
        };
        let missing = format!("Required parameter '{parameter}' is missing");
        check(&[], &missing);
        check(&[Value::Null], &missing);
        check(&[json!("bad")], &format!("{label}: \"bad\""));
        check(&[json!("0".repeat(129) + "x")], label);
        check(
            &[json!({"nested": 1})],
            &format!(r#"{label}: {{"nested":1}}"#),
        );
    }
    assert_eq!(snapshots.load(SeqCst), 0);
}

#[tokio::test]
async fn block_hash_and_index_apply_different_number_styles() {
    let server = RpcServer::new(test_system(), RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    for name in ["getblock", "getblockheader"] {
        let handler = find_handler(&handlers, name);
        let raw = handler.raw_callback().unwrap();
        let expected = (handler.callback())(&server, &[json!(0)]).unwrap();
        let bytes = serde_json::to_vec(&expected).unwrap();
        for form in [
            json!(0.0),
            json!(-0.0),
            json!("-00"),
            json!(" \x0b+0\x0c\0"),
            json!("0".repeat(64)),
        ] {
            let args = &[form];
            assert_eq!((handler.callback())(&server, args).unwrap(), expected);
            assert_eq!(raw(&server, args).unwrap(), bytes);
        }
        for form in [
            json!("0.0"),
            json!("0e0"),
            json!(""),
            json!(true),
            json!(false),
            json!(f64::from_bits(1)),
            json!("-1"),
            json!(format!(" {}", "a".repeat(64))),
        ] {
            let args = &[form];
            assert_eq!(
                (handler.callback())(&server, args).unwrap_err().code(),
                -32602
            );
            assert_eq!(raw(&server, args).unwrap_err().code(), -32602);
        }
    }
    let digits = "1".repeat(64);
    assert_eq!(
        RpcBlockHashOrIndex::try_parse(&digits),
        Some(RpcBlockHashOrIndex::from_hash(
            UInt256::parse(&digits).unwrap()
        ))
    );
}

#[tokio::test]
async fn get_block_hash_rejects_ambiguous_or_out_of_range_heights() {
    let server = RpcServer::new(test_system(), RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getblockhash");
    let raw = handler.raw_callback().unwrap();
    let cases: Vec<Value> = serde_json::from_str(
        r#"[[],{},-1,0.1,1.0000000000000002,4294967296,4294967296.0,4294967295.25,
            "4294967296"," ","-1","0x00","０","0\u0000 ","0\u00000","\u00a00",
            "-5e-324","1e-323","1e9999","+ 0"]"#,
    )
    .unwrap();
    for value in cases {
        let args = &[value];
        let err = (handler.callback())(&server, args).unwrap_err();
        assert_eq!(err.code(), -32602, "{args:?}");
        assert!(
            err.data()
                .unwrap()
                .starts_with("Invalid System.UInt32 value: ")
        );
        assert_eq!(raw(&server, args).unwrap_err(), err);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn get_block_roundtrips_by_hash_and_index() {
    let system = test_system();
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getblock");

    let block = make_ledger_block(
        &system.context().store_cache(),
        1,
        vec![make_transaction(1)],
    );
    let mut store = system.context().store_snapshot_cache();
    store_block(&mut store, &block);

    let hash_params = [Value::String(block.hash().to_string())];
    let result = (handler.callback())(&server, &hash_params).expect("get block by hash");
    let bytes = Base64::decode(result.as_str().expect("base64")).expect("decode");
    let mut reader = MemoryReader::new(&bytes);
    let decoded = <Block as Serializable>::deserialize(&mut reader).expect("deserialize block");
    assert_eq!(decoded.hash(), block.hash());

    let index_params = [Value::Number(1u32.into())];
    let result = (handler.callback())(&server, &index_params).expect("get block by index");
    let bytes = Base64::decode(result.as_str().expect("base64")).expect("decode");
    let mut reader = MemoryReader::new(&bytes);
    let decoded = <Block as Serializable>::deserialize(&mut reader).expect("deserialize block");
    assert_eq!(decoded.hash(), block.hash());
}

#[tokio::test]
async fn get_block_raw_preserves_transactions_header_and_binary_encoding() {
    for len in [0, 1, 2, 3, 252, 253, 254, 8192] {
        let bytes = vec![0xfb; len];
        let expected = serde_json::to_vec(&Base64::encode(&bytes)).unwrap();
        assert_eq!(json_base64_string(bytes).unwrap(), expected);
    }

    let system = test_system();
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let transactions = (0..253)
        .map(|n| {
            let mut tx = make_transaction(n);
            tx.set_attributes(vec![
                neo_protocol::payloads::TransactionAttribute::HighPriority,
            ]);
            tx.set_script(vec![OpCode::PUSH1.byte(); n as usize + 1]);
            tx.set_witnesses(vec![Witness::new_with_scripts(
                vec![0xfb; 3],
                vec![0xef; 4],
            )]);
            tx
        })
        .collect();
    let block = make_ledger_block(&system.context().store_cache(), 1, transactions);
    store_block(&mut system.context().store_snapshot_cache(), &block);

    for method in ["getblock", "getblockheader"] {
        let handler = find_handler(&handlers, method);
        let raw = handler.raw_callback().unwrap();
        for id in [json!(0), json!(1), json!(block.hash().to_string())] {
            for verbose in [json!(0), json!(true)] {
                let params = [id.clone(), verbose];
                let value = handler.callback()(&server, &params).unwrap();
                let bytes = raw(&server, &params).unwrap();
                assert_eq!(bytes, serde_json::to_vec(&value).unwrap(), "{method} {id}");
            }
        }
        for params in [[json!(2), json!(true)], [json!("bad"), json!(true)]] {
            let err = handler.callback()(&server, &params).unwrap_err();
            assert_eq!(raw(&server, &params).unwrap_err(), err);
        }
    }
}

#[tokio::test]
async fn get_block_and_header_use_csharp_verbose_truthiness() {
    let server = RpcServer::new(test_system(), RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    for method in ["getblock", "getblockheader"] {
        let handler = find_handler(&handlers, method);
        let raw = handler.raw_callback().unwrap();
        let call = |flag: Value| {
            let params = [json!(0), flag];
            let value = (handler.callback())(&server, &params).unwrap();
            let bytes = raw(&server, &params).unwrap();
            assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap(), value);
            value
        };
        let binary = call(json!(false));
        let verbose = call(json!(true));
        assert!(binary.is_string() && verbose.is_object());
        for flag in [Value::Null, json!(0), json!(-0.0), json!("")] {
            assert_eq!(call(flag), binary);
        }
        // JToken.AsBoolean treats every nonempty string and container as true.
        for flag in [
            json!(-1),
            json!(0.5),
            json!("false"),
            json!("0"),
            json!(" "),
            json!([]),
            json!({}),
        ] {
            assert_eq!(call(flag), verbose);
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn get_block_genesis_roundtrips_and_reports_empty_txs() {
    let system = test_system();
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getblock");

    let genesis = system.genesis_block();
    let genesis_hash = genesis.hash();

    let params = [Value::Number(0u32.into())];
    let result = (handler.callback())(&server, &params).expect("get genesis block");
    let bytes = Base64::decode(result.as_str().expect("base64")).expect("decode");
    let mut reader = MemoryReader::new(&bytes);
    let decoded = <Block as Serializable>::deserialize(&mut reader).expect("deserialize block");
    assert_eq!(decoded.hash(), genesis_hash);
    assert!(decoded.transactions.is_empty());

    let params = [Value::Number(0u32.into()), Value::Bool(true)];
    let result = (handler.callback())(&server, &params).expect("get genesis verbose");
    let obj = result.as_object().expect("object");
    assert_eq!(
        obj.get("hash").and_then(Value::as_str).unwrap(),
        genesis_hash.to_string()
    );
    let txs = obj.get("tx").and_then(Value::as_array).expect("tx array");
    assert!(txs.is_empty());
    assert_eq!(
        obj.get("confirmations")
            .and_then(Value::as_u64)
            .unwrap_or_default(),
        1
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn get_block_no_transactions_reports_empty_txs() {
    let system = test_system();
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getblock");

    let block = make_ledger_block(&system.context().store_cache(), 1, Vec::new());
    let mut store = system.context().store_snapshot_cache();
    store_block(&mut store, &block);

    let params = [Value::Number(1u32.into())];
    let result = (handler.callback())(&server, &params).expect("get block");
    let bytes = Base64::decode(result.as_str().expect("base64")).expect("decode");
    let mut reader = MemoryReader::new(&bytes);
    let decoded = <Block as Serializable>::deserialize(&mut reader).expect("deserialize block");
    assert_eq!(decoded.hash(), block.hash());
    assert!(decoded.transactions.is_empty());

    let params = [Value::Number(1u32.into()), Value::Bool(true)];
    let result = (handler.callback())(&server, &params).expect("get block verbose");
    let obj = result.as_object().expect("object");
    assert_eq!(
        obj.get("hash").and_then(Value::as_str).unwrap(),
        block.hash().to_string()
    );
    let txs = obj.get("tx").and_then(Value::as_array).expect("tx array");
    assert!(txs.is_empty());
    assert_eq!(
        obj.get("confirmations")
            .and_then(Value::as_u64)
            .unwrap_or_default(),
        1
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn get_block_verbose_reports_confirmations() {
    let system = test_system();
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getblock");

    let block = make_ledger_block(
        &system.context().store_cache(),
        1,
        vec![make_transaction(2)],
    );
    let mut store = system.context().store_snapshot_cache();
    store_block(&mut store, &block);

    let params = [Value::Number(1u32.into()), Value::Bool(true)];
    let result = (handler.callback())(&server, &params).expect("get block verbose");
    let obj = result.as_object().expect("object");
    assert_eq!(
        obj.get("hash").and_then(Value::as_str).unwrap(),
        block.hash().to_string()
    );
    assert_eq!(
        obj.get("confirmations")
            .and_then(Value::as_u64)
            .unwrap_or_default(),
        1
    );
    let txs = obj.get("tx").and_then(Value::as_array).expect("tx array");
    assert_eq!(txs.len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn get_block_rejects_null_identifier() {
    let system = test_system();
    let server = RpcServer::new(system, RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getblock");

    let params = [Value::Null];
    let err = (handler.callback())(&server, &params).expect_err("null params");
    let rpc_error: RpcError = err;
    assert_eq!(rpc_error.code(), RpcError::invalid_params().code());
}

#[tokio::test(flavor = "multi_thread")]
async fn get_block_header_roundtrips() {
    let system = test_system();
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getblockheader");

    let block = make_ledger_block(
        &system.context().store_cache(),
        1,
        vec![make_transaction(3)],
    );
    let mut store = system.context().store_snapshot_cache();
    store_block(&mut store, &block);

    let params = [Value::String(block.hash().to_string())];
    let result = (handler.callback())(&server, &params).expect("get block header");
    let bytes = Base64::decode(result.as_str().expect("base64")).expect("decode");
    let mut reader = MemoryReader::new(&bytes);
    let decoded = <Header as Serializable>::deserialize(&mut reader).expect("header");
    assert_eq!(decoded.index(), 1);

    let params = [Value::String(block.hash().to_string()), Value::Bool(true)];
    let result = (handler.callback())(&server, &params).expect("get block header verbose");
    let obj = result.as_object().expect("object");
    assert_eq!(
        obj.get("hash").and_then(Value::as_str).unwrap(),
        block.hash().to_string()
    );
    assert_eq!(
        obj.get("confirmations")
            .and_then(Value::as_u64)
            .unwrap_or_default(),
        1
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn get_block_header_rejects_null_identifier() {
    let system = test_system();
    let server = RpcServer::new(system, RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getblockheader");

    let params = [Value::Null];
    let err = (handler.callback())(&server, &params).expect_err("null params");
    let rpc_error: RpcError = err;
    assert_eq!(rpc_error.code(), RpcError::invalid_params().code());
}

#[test]
fn get_contract_state_direct_manifest_preserves_strict_parser_results() {
    use neo_primitives::codec::json::{ParseLimits, parse_strict_str};

    let mut contract = make_contract_state(42, UInt160::zero(), "fixture");
    let manifest = &mut contract.manifest;
    manifest
        .features
        .insert("z".into(), json!({"flag":true,"nested":[null,1]}));
    manifest.features.insert("a".into(), json!("λ\\\"\n///*"));
    manifest.supported_standards = vec!["test".into(), "escaped\\\u{1}".into()];
    let compare = |contract: &ContractState| {
        let previous = contract.manifest.to_json().unwrap().to_string();
        assert_eq!(
            serde_json::to_vec(&contract.manifest).unwrap(),
            previous.as_bytes()
        );
        let output = contract_state_to_json(contract);
        match parse_strict_str(&previous, 128) {
            Ok(expected) => {
                assert_eq!(
                    serde_json::to_vec(&output["manifest"]).unwrap(),
                    serde_json::to_vec(&expected).unwrap()
                );
                true
            }
            Err(err) => {
                assert_eq!(output, json!({"error":err.to_string()}));
                false
            }
        }
    };
    contract.manifest.extra = Some(json!({
        "num": [u64::MAX, i64::MIN, 9_007_199_254_740_993u64, -0.0, 1.25e-17],
        "s": "\"\\\t\r\nλ///* */".repeat(2048),
        "object": {"nested":[false,{"s":null}]},
    }));
    assert!(compare(&contract));
    for depth in [1, 64, 125, 126, 127, 128] {
        let mut value = Value::Null;
        for _ in 0..depth {
            value = Value::Array(vec![value]);
        }
        contract.manifest.extra = Some(value);
        let accepted = compare(&contract);
        if depth == 128 {
            assert!(!accepted);
        }
    }
    contract.manifest.extra = Some(Value::String(
        "x".repeat(ParseLimits::default().max_string_length + 1),
    ));
    assert!(!compare(&contract));
}

#[tokio::test(flavor = "multi_thread")]
async fn get_contract_state_roundtrips_hash_and_id() {
    let system = test_system();
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getcontractstate");

    let hash = UInt160::from_bytes(&[0x01u8; 20]).expect("hash");
    let contract = make_contract_state(42, hash, "TestContract");
    let mut store = system.context().store_snapshot_cache();
    store_contract_state(&mut store, &contract);

    let params = [Value::String(hash.to_string())];
    let result = (handler.callback())(&server, &params).expect("get contract");
    assert_eq!(result, contract_state_to_json(&contract));

    let params = [Value::Number(42i64.into())];
    let result = (handler.callback())(&server, &params).expect("get contract by id");
    assert_eq!(result, contract_state_to_json(&contract));
}

#[tokio::test(flavor = "multi_thread")]
async fn get_contract_state_roundtrips_native_name_and_id() {
    let settings = ProtocolSettings::default();
    let system = test_system_with(settings.clone());
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getcontractstate");

    let registry = neo_execution::native::composition::standard_registry();
    let contract = registry
        .get_by_name("ContractManagement")
        .expect("contract management");
    let state = contract
        .contract_state(&settings, 0)
        .expect("contract state");

    let mut store = system.context().store_snapshot_cache();
    store_contract_state(&mut store, &state);

    let params = [Value::Number(state.id.into())];
    let result_by_id = (handler.callback())(&server, &params).expect("get by id");

    let params = [Value::String("ContractManagement".to_string())];
    let result_by_name = (handler.callback())(&server, &params).expect("get by name");
    assert_eq!(result_by_id, result_by_name);
}

#[tokio::test(flavor = "multi_thread")]
async fn get_contract_state_resolves_native_case_insensitive() {
    let system = test_system();
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getcontractstate");

    let registry = neo_execution::native::composition::standard_registry();
    let gas_contract = registry.get_by_name("GasToken").expect("gas token");
    let gas_state = gas_contract
        .contract_state(system.settings(), 0)
        .expect("gas state");
    let gas_hash = gas_state.hash;

    let mut store = system.context().store_snapshot_cache();
    store_contract_state(&mut store, &gas_state);

    for name in ["gastoken", "GASTOKEN", "GasToken"] {
        let params = [Value::String(name.to_string())];
        let result = (handler.callback())(&server, &params).expect("get gas state");
        let obj = result.as_object().expect("object");
        assert_eq!(
            obj.get("hash").and_then(Value::as_str).unwrap_or_default(),
            gas_hash.to_string()
        );
    }
}

#[tokio::test]
async fn contract_selectors_use_integer_then_hash_then_native_name() {
    let system = test_system();
    let server = RpcServer::new(system, RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    for method in ["getcontractstate", "getstorage", "findstorage"] {
        let handler = find_handler(&handlers, method);
        let read = |value: Value| {
            (handler.callback())(&server, &[value, json!("DA==")]).map_err(|err| err.code())
        };
        let ledger = read(json!(-4)).unwrap();
        for selector in [json!(-4.0), json!(" \t-004\r\n\0"), json!("LEDGERCONTRACT")] {
            assert_eq!(read(selector).unwrap(), ledger, "{method}");
        }
        assert_eq!(read(json!("0".repeat(40))), read(json!(0)));
        assert_eq!(read(json!(-0.0)), read(json!(0)));
        assert_eq!(read(json!(" -0")), read(json!(0)));

        let neo = read(json!("NeoToken"));
        assert_ne!(neo, Err(-32602));
        for name in [
            "NEOTO\u{212a}EN",
            "Neo\0Token",
            "Neo\u{ad}Token",
            "Neo\u{200d}Token",
            "Neo\u{e0100}Token",
        ] {
            assert_eq!(read(json!(name)), neo, "{method} {name:?}");
        }
        for invalid in [
            json!(" -4.0"),
            json!(-4.1),
            json!("-\x004"),
            json!("-4\u{ad}"),
            json!("Ga\u{17f}Token"),
            json!("Neo\tToken"),
            json!("Neo\u{85}Token"),
            json!("Neo\u{0301}Token"),
            json!(format!("{} ", UInt160::zero())),
        ] {
            assert_eq!(read(invalid), Err(-32602), "{method}");
        }
    }
}

#[tokio::test]
async fn contract_binding_preserves_lookup_order_and_bounded_errors() {
    let server = RpcServer::new(test_system(), RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let long = "x".repeat(129);
    for (method, args, detail) in [
        (
            "getcontractstate",
            json!([]),
            "Required parameter 'contractNameOrHashOrId' is missing",
        ),
        (
            "getstorage",
            json!([null]),
            "Required parameter 'contractNameOrHashOrId' is missing",
        ),
        (
            "findstorage",
            json!(["", null, "?"]),
            "Invalid contract hash or id format: \"\"",
        ),
        (
            "getstorage",
            json!(["bad"]),
            "Required parameter 'base64Key' is missing",
        ),
        (
            "getstorage",
            json!(["bad", "?"]),
            "Invalid contract hash or name: bad",
        ),
        (
            "findstorage",
            json!(["bad", "", "?"]),
            "Invalid Base64-encoded bytes: \"?\"",
        ),
        (
            "getcontractstate",
            json!([true]),
            "Invalid contract hash or name: true",
        ),
        (
            "getcontractstate",
            json!([-4.1]),
            "Invalid contract hash or name: -4.1",
        ),
        (
            "getcontractstate",
            json!([long]),
            "Invalid contract hash or name",
        ),
        (
            "getcontractstate",
            json!([{"foo": 1}]),
            r#"Invalid contract hash or name: {"foo":1}"#,
        ),
    ] {
        let handler = find_handler(&handlers, method);
        let err = (handler.callback())(&server, args.as_array().unwrap()).unwrap_err();
        assert_eq!(err.code(), -32602);
        assert_eq!(err.data(), Some(detail), "{method} {args}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn get_contract_state_rejects_unknown_contract() {
    let system = test_system();
    let server = RpcServer::new(system, RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getcontractstate");

    let params = [Value::String(
        UInt160::from_bytes(&[0x22u8; 20])
            .expect("hash")
            .to_string(),
    )];
    let err = (handler.callback())(&server, &params).expect_err("unknown contract");
    let rpc_error: RpcError = err;
    assert_eq!(rpc_error.code(), RpcError::unknown_contract().code());
}

#[tokio::test(flavor = "multi_thread")]
async fn get_contract_state_rejects_invalid_identifier() {
    let system = test_system();
    let server = RpcServer::new(system, RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getcontractstate");

    let params = [Value::String("0xInvalidHashString".to_string())];
    let err = (handler.callback())(&server, &params).expect_err("invalid hash");
    let rpc_error: RpcError = err;
    assert_eq!(rpc_error.code(), RpcError::invalid_params().code());

    let params = [Value::String("InvalidContractName".to_string())];
    let err = (handler.callback())(&server, &params).expect_err("invalid name");
    let rpc_error: RpcError = err;
    assert_eq!(rpc_error.code(), RpcError::invalid_params().code());
}

#[tokio::test(flavor = "multi_thread")]
async fn get_contract_state_rejects_null_identifier() {
    let system = test_system();
    let server = RpcServer::new(system, RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getcontractstate");

    let params = [Value::Null];
    let err = (handler.callback())(&server, &params).expect_err("null params");
    let rpc_error: RpcError = err;
    assert_eq!(rpc_error.code(), RpcError::invalid_params().code());
}

fn assert_transaction_response(
    server: &RpcServer,
    handler: &RpcHandler,
    params: &[Value],
) -> Value {
    let result = (handler.callback())(server, params).expect("get raw tx");
    let raw = handler.raw_callback().expect("raw transaction handler");
    assert_eq!(
        raw(server, params).expect("raw getrawtransaction"),
        serde_json::to_vec(&result).expect("serialize transaction response")
    );
    result
}

#[tokio::test(flavor = "multi_thread")]
async fn get_raw_transaction_from_mempool() {
    let settings = ProtocolSettings::default();
    let system = test_system_with(settings.clone());
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getrawtransaction");

    let keypair = KeyPair::from_private_key(&[0x21u8; 32]).expect("keypair");
    let account = keypair.get_script_hash();
    let mut store = system.context().store_snapshot_cache();
    mint_gas(
        &mut store,
        &settings,
        account,
        BigInt::from(50_0000_0000i64),
    );
    store.commit();

    let tx = build_signed_transaction(&settings, &keypair, 1, 0);
    let pool = system.mempool();
    {
        let mut pool = pool.lock();
        assert_eq!(
            pool.try_add(tx.clone(), store.data_cache(), &settings),
            VerifyResult::Succeed
        );
    }

    let params = [Value::String(tx.hash().to_string()), Value::Bool(false)];
    let result = assert_transaction_response(&server, handler, &params);
    let bytes = Base64::decode(result.as_str().expect("base64")).expect("decode");
    let mut reader = MemoryReader::new(&bytes);
    let decoded = <Transaction as Serializable>::deserialize(&mut reader).expect("tx");
    assert_eq!(decoded.hash(), tx.hash());

    let params = [Value::String(tx.hash().to_string()), Value::Bool(true)];
    let result = assert_transaction_response(&server, handler, &params);
    let obj = result.as_object().expect("object");
    assert_eq!(
        obj.get("hash").and_then(Value::as_str).unwrap_or_default(),
        tx.hash().to_string()
    );
    assert!(obj.get("blockhash").is_none());
    assert!(obj.get("sysfee").is_some());
    assert!(obj.get("netfee").is_some());
}

#[tokio::test]
async fn verbose_confirmations_follow_the_resolved_header_and_tip() {
    let system = test_system();
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let ledger = LedgerContract::new();
    let tx = make_transaction(17);
    let block = make_ledger_block(&system.store_cache(), 2, vec![tx.clone()]);
    store_block(&mut system.context().store_snapshot_cache(), &block);
    // The transaction points at height 1, whose index resolves to the header at 2.
    let mut store = system.context().store_snapshot_cache();
    let (key, item) = ledger.encode_block_hash_entry(1, &block.hash());
    store.add(key, item);
    store.update(
        ledger.transaction_storage_key(&tx.hash()),
        StorageItem::from_bytes(encode_transaction_record(&tx, 1)),
    );
    store.commit();

    for (tip, expected) in [(0, 0), (1, 0), (2, 1), (3, 2), (u32::MAX, u32::MAX - 1)] {
        let mut store = system.context().store_snapshot_cache();
        ledger
            .set_current_block_state(store.data_cache(), &block.hash(), tip)
            .unwrap();
        store.commit();
        for (name, id) in [
            ("getblock", json!(1)),
            ("getblockheader", json!(block.hash().to_string())),
            ("getrawtransaction", json!(tx.hash().to_string())),
        ] {
            let handler = find_handler(&handlers, name);
            let args = [id, json!(1)];
            let value = (handler.callback())(&server, &args).unwrap();
            let raw = (handler.raw_callback().unwrap())(&server, &args).unwrap();
            assert_eq!(value["confirmations"], expected, "{name} tip={tip}");
            assert_eq!(serde_json::from_slice::<Value>(&raw).unwrap(), value);
        }
    }
}

#[tokio::test]
async fn verbose_transaction_uses_the_resolved_header_hash_and_time() {
    let system = test_system();
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let tx = make_transaction(19);
    let block = make_ledger_block(&system.store_cache(), 1, vec![tx.clone()]);
    store_block(&mut system.context().store_snapshot_cache(), &block);
    // Leave the index unchanged but store a different header under its lookup key.
    let mut header = block.header.clone();
    header.set_timestamp(42);
    assert_ne!(header.hash(), block.hash());
    let (_, (key, item)) = LedgerContract::new()
        .encode_block_entries(&header, &block.hash(), &[tx.hash()])
        .unwrap();
    let mut store = system.context().store_snapshot_cache();
    store.update(key, item);
    store.commit();

    let handler = find_handler(&handlers, "getrawtransaction");
    let args = [json!(tx.hash().to_string()), json!(true)];
    let result = assert_transaction_response(&server, handler, &args);
    assert_eq!(result["blockhash"], header.hash().to_string());
    assert_eq!(result["blocktime"], header.timestamp());
    assert_eq!(result["confirmations"], 1);
}

#[tokio::test]
async fn verbose_transaction_requires_both_block_index_and_header() {
    let ledger = LedgerContract::new();
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getrawtransaction");
    let tx = make_transaction(18);
    for remove_index in [true, false] {
        let system = test_system();
        let server = RpcServer::new(system.clone(), RpcServerConfig::default());
        let block = make_ledger_block(&system.store_cache(), 1, vec![tx.clone()]);
        store_block(&mut system.context().store_snapshot_cache(), &block);
        let ((index, _), (header, _)) = ledger
            .encode_block_entries(&block.header, &block.hash(), &[tx.hash()])
            .unwrap();
        let mut store = system.context().store_snapshot_cache();
        store.delete(if remove_index { index } else { header });
        store.commit();

        let args = [json!(tx.hash().to_string()), json!(true)];
        for error in [
            (handler.callback())(&server, &args).unwrap_err(),
            (handler.raw_callback().unwrap())(&server, &args).unwrap_err(),
        ] {
            assert_eq!(error.code(), -32603);
            let reference = error
                .data()
                .unwrap()
                .strip_prefix("Internal error. Reference: ")
                .unwrap();
            assert_eq!(reference.len(), 16);
            assert!(reference.bytes().all(|b| b.is_ascii_hexdigit()));
        }
        let binary = assert_transaction_response(&server, handler, &args[..1]);
        assert_eq!(binary, serialize_to_base64(&tx).unwrap());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn get_raw_transaction_confirmed_in_block() {
    let system = test_system();
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getrawtransaction");

    let tx = make_transaction(7);
    let block = make_ledger_block(&system.context().store_cache(), 1, vec![tx.clone()]);
    let block_hash = block.hash();
    let mut store = system.context().store_snapshot_cache();
    store_block(&mut store, &block);

    let params = [Value::String(tx.hash().to_string()), Value::Bool(false)];
    let result = assert_transaction_response(&server, handler, &params);
    let bytes = Base64::decode(result.as_str().expect("base64")).expect("decode");
    let mut reader = MemoryReader::new(&bytes);
    let decoded = <Transaction as Serializable>::deserialize(&mut reader).expect("tx");
    assert_eq!(decoded.hash(), tx.hash());

    let params = [Value::String(tx.hash().to_string()), json!(1)];
    let result = assert_transaction_response(&server, handler, &params);
    let obj = result.as_object().expect("object");
    assert_eq!(
        obj.get("blockhash")
            .and_then(Value::as_str)
            .unwrap_or_default(),
        block_hash.to_string()
    );
    assert_eq!(
        obj.get("confirmations")
            .and_then(Value::as_u64)
            .unwrap_or_default(),
        1
    );
    assert_eq!(
        obj.get("blocktime")
            .and_then(Value::as_u64)
            .unwrap_or_default(),
        1
    );
    assert!(obj.get("sysfee").is_some());
    assert!(obj.get("netfee").is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn get_raw_transaction_rejects_unknown_hash() {
    let system = test_system();
    let server = RpcServer::new(system, RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getrawtransaction");

    let hash = Value::String(UInt256::from([0x99u8; 32]).to_string());
    let raw = handler.raw_callback().expect("raw transaction handler");
    for params in [vec![hash.clone()], vec![hash, json!(1)]] {
        let err = (handler.callback())(&server, &params).expect_err("unknown tx");
        assert_eq!(err.code(), RpcError::unknown_transaction().code());
        assert_eq!(
            raw(&server, &params).expect_err("unknown tx").code(),
            err.code()
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn get_raw_transaction_rejects_null_identifier() {
    let system = test_system();
    let server = RpcServer::new(system, RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getrawtransaction");

    let params = [Value::Null];
    let err = (handler.callback())(&server, &params).expect_err("null params");
    let rpc_error: RpcError = err;
    assert_eq!(rpc_error.code(), RpcError::invalid_params().code());
}

#[tokio::test]
async fn get_raw_transaction_parameter_compatibility() {
    let system = test_system();
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getrawtransaction");
    let raw = handler.raw_callback().unwrap();
    let tx = make_transaction(17);
    let hash = json!(tx.hash().to_string());
    assert!(system.mempool().lock().insert_unverified(tx.clone()));
    let plain = assert_transaction_response(&server, handler, std::slice::from_ref(&hash));
    assert_eq!(plain, serialize_to_base64(&tx).unwrap());
    for flag in [Value::Null, json!(0), json!(false), json!("")] {
        assert_eq!(
            assert_transaction_response(&server, handler, &[hash.clone(), flag]),
            plain
        );
    }
    for flag in [
        json!(true),
        json!(1),
        json!(-1),
        json!(0.5),
        json!("TRUE"),
        json!("FaLsE"),
        json!("1"),
        json!({}),
        json!([]),
    ] {
        let result = assert_transaction_response(&server, handler, &[hash.clone(), flag]);
        assert_eq!(result["hash"], hash);
    }
    // Exercise all padding lengths and the canonical attribute serializer.
    for size in [252, 253, 254, 255] {
        let mut attributed = tx.clone();
        attributed.set_attributes(vec![
            neo_protocol::payloads::TransactionAttribute::HighPriority,
        ]);
        attributed.set_script(vec![OpCode::PUSH1.byte(); size]);
        assert!(
            system
                .mempool()
                .lock()
                .insert_unverified(attributed.clone())
        );
        let result =
            assert_transaction_response(&server, handler, &[json!(attributed.hash().to_string())]);
        assert_eq!(result, serialize_to_base64(&attributed).unwrap());
    }
    for params in [
        vec![],
        vec![json!("not a hash"), json!([])],
        vec![Value::Null, json!([])],
    ] {
        let err = (handler.callback())(&server, &params).unwrap_err();
        assert_eq!(err.code(), RpcError::invalid_params().code());
        assert_eq!(raw(&server, &params).unwrap_err(), err, "{params:?}");
    }
}

#[tokio::test]
#[ignore = "local getrawtransaction timing fixture"]
async fn measure_raw_transaction_callbacks() {
    use std::{hint::black_box, time::Instant};
    let system = test_system();
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let raw = find_handler(&handlers, "getrawtransaction")
        .raw_callback()
        .unwrap();
    for (nonce, source, size, iterations) in [
        (1, "pool", 128, 50_000),
        (2, "ledger", 128, 20_000),
        (3, "pool", 32_768, 2_000),
        (4, "ledger", 32_768, 1_000),
    ] {
        let mut tx = make_transaction(nonce);
        tx.set_script(vec![OpCode::PUSH1.byte(); size]);
        let params = [json!(tx.hash().to_string()), json!(0)];
        if source == "pool" {
            assert!(system.mempool().lock().insert_unverified(tx.clone()));
        } else {
            crate::test_support::persist_transaction_record(
                &mut system.context().store_snapshot_cache(),
                &tx,
                1,
            );
        }
        let expected = serde_json::to_vec(&serialize_to_base64(&tx).unwrap()).unwrap();
        assert_eq!(raw(&server, &params).unwrap(), expected);
        let mut times = [0u128; 9];
        for time in &mut times {
            let start = Instant::now();
            for _ in 0..iterations {
                black_box(raw(&server, black_box(&params)).unwrap());
            }
            *time = start.elapsed().as_nanos() / iterations;
        }
        times.sort_unstable();
        eprintln!(
            "{source} {size} bytes {iterations} calls per round, median {} ns/call {times:?}",
            times[4]
        );
    }
}

#[tokio::test]
async fn governance_reads_use_the_committed_order_and_current_candidate_votes() {
    let mut settings = ProtocolSettings::mainnet();
    settings.seed_list.clear();
    settings.validators_count = 2;
    let mut points = settings.standby_committee[..3].to_vec();
    points.sort_unstable();
    let system = test_system_with(settings);
    let mut server = RpcServer::new(system.clone(), RpcServerConfig::default());
    server.register_handlers(RpcServerBlockchain::register_handlers());
    let call = |method| server.dispatch_registered_call(method, &[]);
    let hex = |i: usize| Hex::encode(points[i].as_bytes());
    for (point, votes) in points.iter().zip([11, 12, 13]) {
        let mut store = system.context().store_snapshot_cache();
        store_candidate_state(&mut store, point, true, BigInt::from(votes));
    }
    let key = StorageKey::create(NeoToken::ID, 0x0e);
    let set = |value| {
        let mut store = system.context().store_snapshot_cache();
        let item = StorageItem::from_bytes(serialize_test_stack_value(&value));
        store.update(key.clone(), item);
        store.commit();
    };
    let row = |i: usize| {
        StackValue::Struct(vec![
            StackValue::ByteString(points[i].as_bytes().to_vec()),
            StackValue::Integer(0),
        ])
    };
    set(StackValue::Array(vec![row(2), row(1), row(0)]));
    assert_eq!(
        call("getcommittee").unwrap(),
        json!([hex(0), hex(1), hex(2)])
    );
    assert_eq!(
        call("getnextblockvalidators").unwrap(),
        json!([{"publickey": hex(1), "votes": 12}, {"publickey": hex(2), "votes": 13}])
    );
    let candidates = call("getcandidates").unwrap();
    assert_eq!(candidates.as_array().unwrap().len(), 3);
    for item in candidates.as_array().unwrap() {
        assert_eq!(item["active"], item["publickey"] != hex(0));
    }

    // A bad row after the validator prefix still invalidates the entire record.
    let no_vote = StackValue::Struct(vec![StackValue::ByteString(points[0].as_bytes().to_vec())]);
    set(StackValue::Array(vec![row(2), row(1), no_vote]));
    for method in ["getcommittee", "getnextblockvalidators", "getcandidates"] {
        assert_eq!(call(method).unwrap_err().code(), -32603);
    }

    set(StackValue::Array(vec![]));
    assert_eq!(call("getcommittee").unwrap(), json!([]));
    assert_eq!(call("getnextblockvalidators").unwrap(), json!([]));
    let candidates = call("getcandidates").unwrap();
    assert_eq!(candidates.as_array().unwrap().len(), 3);
    for item in candidates.as_array().unwrap() {
        assert_eq!(item["active"], false);
    }
    // A record larger than the cache bound is still returned in full.
    set(StackValue::Array(vec![row(0); 64]));
    assert_eq!(call("getcommittee").unwrap(), json!(vec![hex(0); 64]));
    set(StackValue::Array(vec![row(0)]));
    assert_eq!(call("getcommittee").unwrap(), json!([hex(0)]));
    let mut store = system.context().store_snapshot_cache();
    store.delete(key);
    store.commit();
    for method in ["getcommittee", "getnextblockvalidators", "getcandidates"] {
        assert_eq!(call(method).unwrap_err().code(), -32603);
    }
}

#[test]
fn stored_committee_requires_struct_rows_and_integer_compatible_votes() {
    let settings = ProtocolSettings::mainnet();
    let public_key = StackValue::ByteString(settings.standby_committee[0].as_bytes().to_vec());
    let decode = |value| RpcServerBlockchain::decode_committee(&serialize_test_stack_value(&value));
    for vote in [
        StackValue::Integer(-1),
        StackValue::Boolean(true),
        StackValue::ByteString(vec![]),
        StackValue::ByteString(vec![1; 32]),
    ] {
        let row = StackValue::Struct(vec![public_key.clone(), vote, StackValue::Null]);
        let members = decode(StackValue::Struct(vec![row.clone(), row])).unwrap();
        assert_eq!(members.len(), 2);
        assert_eq!(members[0], members[1]);
    }
    for row in [
        StackValue::Array(vec![public_key.clone(), StackValue::Integer(0)]),
        StackValue::Struct(vec![public_key.clone(), StackValue::Null]),
        StackValue::Struct(vec![public_key.clone(), StackValue::Array(vec![])]),
        StackValue::Struct(vec![public_key, StackValue::ByteString(vec![1; 33])]),
        StackValue::Struct(vec![
            StackValue::ByteString(vec![0; 32]),
            StackValue::Integer(0),
        ]),
    ] {
        assert!(decode(StackValue::Array(vec![row])).is_none());
    }
}

#[tokio::test]
async fn storage_id_cache_checks_the_current_deployment_on_every_snapshot() {
    let system = test_system();
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let hash = UInt160::from_bytes(&[0xa1; 20]).unwrap();
    let key = StorageKey::create_with_uint160(ContractManagement::ID, PREFIX_CONTRACT, &hash);
    let params = [json!(hash.to_string()), json!(Base64::encode([0xaa]))];
    let get = || RpcServerBlockchain::get_storage(&server, &params);
    let find = || RpcServerBlockchain::find_storage(&server, &params);
    let deployment = |id| {
        make_contract_state(id, hash, "Fixture")
            .serialize_binary_stack_value(&ExecutionEngineLimits::default())
            .unwrap()
    };
    let mut store = system.context().store_snapshot_cache();
    for (id, byte) in [(4501, 1), (4502, 2)] {
        store.add(
            StorageKey::new(id, vec![0xaa]),
            StorageItem::from_bytes(vec![byte]),
        );
    }
    store.add(key.clone(), StorageItem::from_bytes(deployment(4501)));
    store.commit();
    assert_eq!(get().unwrap(), "AQ==");
    assert_eq!(server.storage_contract_id.read().as_ref().unwrap().id, 4501);
    assert_eq!(find().unwrap()["results"][0]["value"], "AQ==");

    let mut invalid = deployment(4501);
    invalid.pop();
    let mut store = system.context().store_snapshot_cache();
    store.update(key.clone(), StorageItem::from_bytes(invalid));
    store.commit();
    assert_eq!(find().unwrap_err().code(), -32603);
    let mut store = system.context().store_snapshot_cache();
    store.delete(key.clone());
    store.commit();
    assert_eq!(get().unwrap_err().code(), -102);
    assert_eq!(server.storage_contract_id.read().as_ref().unwrap().id, 4501);

    let mut store = system.context().store_snapshot_cache();
    store.add(key.clone(), StorageItem::from_bytes(deployment(4502)));
    store.commit();
    std::thread::scope(|scope| {
        let busy = server.storage_contract_id.write();
        let (tx, rx) = std::sync::mpsc::channel();
        scope.spawn(move || tx.send(get()).unwrap());
        let result = rx.recv_timeout(std::time::Duration::from_secs(2));
        drop(busy);
        assert_eq!(result.unwrap().unwrap(), "Ag==");
    });
    assert_eq!(find().unwrap()["results"][0]["value"], "Ag==");
    let mut store = system.context().store_snapshot_cache();
    store.update(key, StorageItem::from_bytes(deployment(4501)));
    store.commit();
    assert_eq!(get().unwrap(), "AQ==");
}

#[tokio::test]
async fn storage_id_cache_retains_only_bounded_shared_deployments() {
    let system = test_system();
    let hash = UInt160::from_bytes(&[0xa2; 20]).unwrap();
    let key = StorageKey::create_with_uint160(ContractManagement::ID, PREFIX_CONTRACT, &hash);
    let legacy = make_contract_state(4501, hash, "Fixture")
        .to_array()
        .unwrap();
    let limit = MAX_CACHED_CONTRACT_BYTES;
    for (length, shared) in [
        (limit - 1, true),
        (limit, true),
        (limit + 1, true),
        (limit, false),
    ] {
        let server = RpcServer::new(system.clone(), RpcServerConfig::default());
        let mut bytes = legacy.clone();
        // The legacy decoder tolerates trailing bytes.
        bytes.resize(length, 0);
        let item = if shared {
            StorageItem::from_slice(&bytes)
        } else {
            StorageItem::from_bytes(bytes)
        };
        let expected = item.as_shared_arc();
        assert_eq!(expected.is_some(), shared);
        let mut store = system.context().store_snapshot_cache();
        store.add(key.clone(), item);
        let id =
            RpcServerBlockchain::resolve_contract_id(&server, &store, ContractLookup::Hash(hash));
        assert_eq!(id.unwrap(), 4501);
        let slot = server.storage_contract_id.read();
        if let Some(bytes) = expected.filter(|_| length <= limit) {
            assert!(Arc::ptr_eq(&slot.as_ref().unwrap().bytes, &bytes));
        } else {
            assert!(slot.is_none());
        }
    }
}

#[tokio::test]
async fn storage_decode_errors_follow_parameter_and_contract_order() {
    let mut server = RpcServer::new(test_system(), RpcServerConfig::default());
    server.register_handlers(RpcServerBlockchain::register_handlers());
    let unknown = UInt160::zero().to_string();
    let at_limit = "?".repeat(128);
    let expected = format!("Invalid Base64 string: {at_limit}");
    for (method, params, detail) in [
        (
            "getstorage",
            json!([-4]),
            "Required parameter 'base64Key' is missing",
        ),
        ("getstorage", json!([-4, "q?== "]), "Invalid storage key"),
        (
            "findstorage",
            json!([-4, null, "?"]),
            "Required parameter 'base64KeyPrefix' is missing",
        ),
        (
            "findstorage",
            json!([-4, "q?== "]),
            "Invalid Base64 string: q?== ",
        ),
        ("findstorage", json!([-4, at_limit]), expected.as_str()),
        (
            "findstorage",
            json!([-4, "?".repeat(129)]),
            "Invalid Base64 string",
        ),
        (
            "findstorage",
            json!([-4, {"nested":1}]),
            r#"Invalid Base64 string: {"nested":1}"#,
        ),
        (
            "findstorage",
            json!([-4, "", true]),
            "Invalid base64-encoded bytes: true",
        ),
        (
            "findstorage",
            json!([unknown, "?", "?"]),
            "Invalid Base64-encoded bytes: \"?\"",
        ),
    ] {
        let error = server
            .dispatch_registered_call(method, params.as_array().unwrap())
            .unwrap_err();
        assert_eq!(error.code(), -32602);
        assert_eq!(error.data(), Some(detail));
    }
    for method in ["getstorage", "findstorage"] {
        let error = server
            .dispatch_registered_call(method, &[json!(unknown), json!("?")])
            .unwrap_err();
        assert_eq!(error.code(), -102);
    }
}

#[tokio::test]
async fn storage_accepts_dotnet_base64_and_string_coercion_without_changing_cursors() {
    let system = test_system();
    let mut store = system.context().store_snapshot_cache();
    let id = 4242;
    store.add(
        StorageKey::new(id, vec![0xaa]),
        StorageItem::from_bytes(vec![1]),
    );
    store.commit();
    drop(store);
    let mut server = RpcServer::new(system, RpcServerConfig::default());
    server.register_handlers(RpcServerBlockchain::register_handlers());
    let get = |key| server.dispatch_registered_call("getstorage", &[json!(id), key]);
    assert_eq!(get(json!("q \tg=\n=\r")).unwrap(), json!("AQ=="));
    assert_eq!(get(json!("qh==")).unwrap(), json!("AQ=="));
    for key in [json!(true), json!(1234), json!(Base64::encode([0u8; 129]))] {
        assert_eq!(get(key).unwrap_err().code(), -104);
    }
    let find = |prefix, start| {
        server
            .dispatch_registered_call("findstorage", &[json!(id), prefix, start])
            .unwrap()
    };
    assert_eq!(find(json!("q h=="), json!("qh= ="))["next"], json!("qg=="));
    assert_eq!(
        find(json!("q h=="), Value::Null)["results"][0]["value"],
        json!("AQ==")
    );
    assert_eq!(
        find(json!(true), Value::Null),
        find(json!("true"), Value::Null)
    );
    assert_eq!(
        find(json!(1234), Value::Null),
        find(json!("1234"), Value::Null)
    );
}

#[tokio::test]
async fn find_storage_uses_the_returned_key_or_preserves_the_input_cursor() {
    let system = test_system();
    let mut store = system.context().store_snapshot_cache();
    let id = 4242;
    for i in [0, 2, 4] {
        store.add(
            StorageKey::new(id, vec![0xaa, i]),
            StorageItem::from_bytes(vec![i]),
        );
    }
    store.commit();

    let handlers = RpcServerBlockchain::register_handlers();
    let find = find_handler(&handlers, "findstorage").callback();
    let prefix = Base64::encode([0xaa]);
    let key = |i| Base64::encode([0xaa, i]);
    let item = |i, value: &str| json!([{"key": key(i), "value": value}]);
    for (limit, start, next, truncated, results) in [
        (1, key(1), key(2), true, item(2, "Ag==")),
        (1, key(2), key(4), false, item(4, "BA==")),
        (1, key(5), key(5), false, json!([])),
        (0, key(1), key(1), true, json!([])),
        (0, String::new(), String::new(), true, json!([])),
    ] {
        let config = RpcServerConfig {
            find_storage_page_size: limit,
            ..Default::default()
        };
        let server = RpcServer::new(system.clone(), config);
        let result = find(&server, &[json!(id), json!(prefix), json!(start)]).unwrap();
        let expected = json!({"truncated": truncated, "next": next, "results": results});
        assert_eq!(result.to_string(), expected.to_string());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn get_storage_roundtrips_value() {
    let system = test_system();
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getstorage");

    let hash = UInt160::from_bytes(&[0x10u8; 20]).expect("hash");
    let contract = make_contract_state(100, hash, "StorageTest");
    let mut store = system.context().store_snapshot_cache();
    store_contract_state(&mut store, &contract);
    store_storage_item(&mut store, contract.id, &[0x01], &[0x02]);

    let key_b64 = Base64::encode([0x01u8]);
    let params = [Value::String(hash.to_string()), Value::String(key_b64)];
    let result = (handler.callback())(&server, &params).expect("get storage");
    assert_eq!(
        result.as_str().unwrap_or_default(),
        Base64::encode([0x02u8])
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn get_storage_accepts_native_contract_name() {
    let system = test_system();
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getstorage");

    let registry = neo_execution::native::composition::standard_registry();
    let gas_contract = registry.get_by_name("GasToken").expect("gas token");
    let gas_state = gas_contract
        .contract_state(system.settings(), 0)
        .expect("gas state");

    let mut store = system.context().store_snapshot_cache();
    store_contract_state(&mut store, &gas_state);
    store_storage_item(&mut store, gas_state.id, &[0x01], &[0x02]);

    let key_b64 = Base64::encode([0x01u8]);
    let params = [
        Value::String("GasToken".to_string()),
        Value::String(key_b64),
    ];
    let result = (handler.callback())(&server, &params).expect("get storage");
    assert_eq!(
        result.as_str().unwrap_or_default(),
        Base64::encode([0x02u8])
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn find_storage_accepts_native_contract_name() {
    let system = test_system();
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "findstorage");

    let registry = neo_execution::native::composition::standard_registry();
    let gas_contract = registry.get_by_name("GasToken").expect("gas token");
    let gas_state = gas_contract
        .contract_state(system.settings(), 0)
        .expect("gas state");

    let mut store = system.context().store_snapshot_cache();
    store_contract_state(&mut store, &gas_state);
    store_storage_item(&mut store, gas_state.id, &[0x01], &[0x02]);

    let key_b64 = Base64::encode([0x01u8]);
    let params = [
        Value::String("GasToken".to_string()),
        Value::String(key_b64),
    ];
    let result = (handler.callback())(&server, &params).expect("find storage");
    let obj = result.as_object().expect("object");
    let results = obj
        .get("results")
        .and_then(Value::as_array)
        .expect("results");
    let first = results.first().and_then(Value::as_object).expect("entry");
    assert_eq!(
        first
            .get("value")
            .and_then(Value::as_str)
            .unwrap_or_default(),
        Base64::encode([0x02u8])
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn get_storage_rejects_unknown_contract_or_key() {
    let system = test_system();
    let server = RpcServer::new(system.clone(), RpcServerConfig::default());
    let handlers = RpcServerBlockchain::register_handlers();
    let handler = find_handler(&handlers, "getstorage");

    let params = [
        Value::String(
            UInt160::from_bytes(&[0x11u8; 20])
                .expect("hash")
                .to_string(),
        ),
        Value::String(Base64::encode([0x01u8])),
    ];
    let err = (handler.callback())(&server, &params).expect_err("unknown contract");
    let rpc_error: RpcError = err;
    assert_eq!(rpc_error.code(), RpcError::unknown_contract().code());

    let hash = UInt160::from_bytes(&[0x12u8; 20]).expect("hash");
    let contract = make_contract_state(101, hash, "StorageTest2");
    let mut store = system.context().store_snapshot_cache();
    store_contract_state(&mut store, &contract);

    let params = [
        Value::String(hash.to_string()),
        Value::String(Base64::encode([0x01u8])),
    ];
    let err = (handler.callback())(&server, &params).expect_err("unknown storage item");
    let rpc_error: RpcError = err;
    assert_eq!(rpc_error.code(), RpcError::unknown_storage_item().code());
}
