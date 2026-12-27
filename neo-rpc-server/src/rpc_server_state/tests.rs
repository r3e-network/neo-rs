use base64::{Engine as _, engine::general_purpose::STANDARD};
use neo_execution::contract_management::ContractManagement;
use neo_execution::{ContractState, NefFile, manifest::ContractManifest};
use neo_mpt::{MptResult, MptStoreSnapshot, Trie};
use neo_primitives::{UInt160, UInt256};
use neo_protocol::ProtocolSettings;
use neo_protocol::witness::Witness;
use neo_storage::types::{StorageItem, StorageKey};
use neo_system::NeoSystem;
use neo_system::state_service::{StateRoot, StateServiceSettings, UnhandledExceptionPolicy};
use neo_vm::{BinarySerializer, ExecutionEngineLimits, OpCode};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use super::{RpcError, RpcServer, RpcServerState};
use crate::test_support::test_system;

/// Id recorded for the deployed test contract.
const TOKEN_ID: i32 = 7;
/// Balance value as a NEP-17 contract stores it (minimal signed integer).
const BALANCE: &[u8] = &[0xd2, 0x04];

fn make_server() -> (Arc<NeoSystem>, RpcServer, tempfile::TempDir) {
    let temp = tempfile::tempdir().expect("temporary state directory");
    let settings = ProtocolSettings::default();
    let state_settings = StateServiceSettings {
        full_state: true,
        path: temp.path().to_string_lossy().into_owned(),
        network: settings.network,
        auto_verify: false,
        max_find_result_items: 100,
        exception_policy: UnhandledExceptionPolicy::StopPlugin,
    };
    let system = NeoSystem::new_with_state_service(settings, None, None, Some(state_settings))
        .expect("state service should initialise");
    let mut server = RpcServer::new(system.clone(), Default::default());
    server.register_handlers(RpcServerState::register_handlers());
    (system, server, temp)
}

fn token_hash() -> UInt160 {
    UInt160::from_bytes(&[0x42; 20]).expect("script hash")
}

fn balance_key() -> Vec<u8> {
    let mut key = vec![20];
    key.extend_from_slice(&UInt160::zero().as_bytes());
    key
}

#[derive(Default)]
struct MemoryNodes(Mutex<HashMap<Vec<u8>, Vec<u8>>>);

impl MptStoreSnapshot for MemoryNodes {
    fn try_get(&self, key: &[u8]) -> MptResult<Option<Vec<u8>>> {
        Ok(self.0.lock().unwrap().get(key).cloned())
    }

    fn put(&self, key: Vec<u8>, value: Vec<u8>) -> MptResult<()> {
        self.0.lock().unwrap().insert(key, value);
        Ok(())
    }

    fn delete(&self, key: Vec<u8>) -> MptResult<()> {
        self.0.lock().unwrap().remove(&key);
        Ok(())
    }
}

/// Persists a state trie holding one deployed contract and one balance into
/// the system's chain store, the way the state service does, and returns its
/// root. The root record for height 1 is written so `getstateroot` agrees.
fn seed_state(system: &Arc<NeoSystem>) -> UInt256 {
    let nodes = Arc::new(MemoryNodes::default());
    let mut trie = Trie::new(nodes.clone(), None, false);
    let state = ContractState::new(
        TOKEN_ID,
        token_hash(),
        NefFile::new("neo-rs-test".to_string(), vec![OpCode::RET.byte()]),
        ContractManifest::new("proof-token".to_string()),
    );
    let contract = BinarySerializer::serialize_stack_value(
        &state.to_stack_value(),
        &ExecutionEngineLimits::default(),
    )
    .expect("serialize contract state");
    trie.put(
        &StorageKey::new(-1, ContractManagement::contract_storage_key(&token_hash())).to_array(),
        contract.as_slice(),
    )
    .expect("put contract");
    trie.put(
        &StorageKey::new(TOKEN_ID, balance_key()).to_array(),
        BALANCE,
    )
    .expect("put balance");
    trie.commit().expect("commit");
    let root = trie.root_hash().expect("root");

    let mut cache = system.context().store_cache();
    for (mpt_key, value) in nodes.0.lock().unwrap().clone() {
        cache
            .try_add(
                neo_system::state_service::record_schema::trie_node_key(&mpt_key),
                StorageItem::from_bytes(value),
            )
            .expect("stage trie node");
    }
    let record = StateRoot::new_current(1, root);
    cache
        .try_add(
            neo_system::state_service::record_schema::state_root_record_key(1),
            StorageItem::from_bytes(
                neo_system::state_service::record_schema::encode_state_root_record(&record),
            ),
        )
        .expect("stage root record");
    cache.try_commit().expect("persist seeded state");
    root
}

fn expect_code(result: Result<Value, RpcError>, expected: RpcError) {
    let error = result.expect_err("request must fail");
    assert_eq!(error.code(), expected.code(), "{error}");
}

#[test]
fn registers_only_canonically_supported_state_methods() {
    let handlers = RpcServerState::register_handlers();
    let names: Vec<&str> = handlers
        .iter()
        .map(|handler| handler.descriptor().name.as_str())
        .collect();
    assert_eq!(
        names,
        [
            "getstateroot",
            "getstateheight",
            "getproof",
            "verifyproof",
            "getstate",
            "findstates",
            "experimental_getstoragewithproof",
        ]
    );
}

#[tokio::test]
async fn reports_real_local_and_validated_heights() {
    let (system, server, _temp) = make_server();
    let height = RpcServerState::get_state_height(&server, &[]).expect("state height");
    assert_eq!(height["localrootindex"], 0);
    assert_eq!(height["validatedrootindex"], Value::Null);
    assert_eq!(
        RpcServerState::get_state_height(&server, &[Value::Null, json!(false)]).unwrap(),
        height
    );
    system.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn state_root_binds_the_first_uint32_like_state_service() {
    let (system, server, _temp) = make_server();
    seed_state(&system);
    for (height, inputs) in [
        (0, [json!(false), json!(""), json!("-0"), json!("5e-324")]),
        (1, [json!(true), json!(1.0), json!(" +01 "), json!("1e0\0")]),
    ] {
        let expected = RpcServerState::get_state_root(&server, &[json!(height)]).unwrap();
        assert_eq!(expected["index"], height);
        for input in inputs {
            let actual = RpcServerState::get_state_root(&server, &[input, Value::Null]).unwrap();
            assert_eq!(actual, expected);
        }
    }
    expect_code(
        RpcServerState::get_state_root(&server, &[json!("4294967295.0")]),
        RpcError::unknown_state_root(),
    );
    system.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn state_root_rejects_missing_and_invalid_indices_before_lookup() {
    let (system, server, _temp) = make_server();
    for params in [&[][..], &[Value::Null, json!(1)]] {
        let error = RpcServerState::get_state_root(&server, params).unwrap_err();
        assert_eq!(error.code(), RpcError::invalid_params().code());
        assert_eq!(error.data(), Some("Required parameter 'index' is missing"));
    }
    for input in [
        json!(-1),
        json!(4294967296_u64),
        json!(0.5),
        json!("1e-323"),
        json!(" "),
        json!([1]),
        json!({"index": 1}),
    ] {
        expect_code(
            RpcServerState::get_state_root(&server, &[input, json!(0)]),
            RpcError::invalid_params(),
        );
    }
    let error = RpcServerState::get_state_root(&server, &[json!("9".repeat(4096))]).unwrap_err();
    assert_eq!(error.data(), Some("Invalid System.UInt32 value"));
    system.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn missing_state_root_is_not_fabricated() {
    let (system, server, _temp) = make_server();
    let error = RpcServerState::get_state_root(&server, &[Value::from(9_999)])
        .expect_err("unknown root must fail");
    assert_eq!(error.code(), RpcError::unknown_state_root().code());
    system.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn getproof_serves_a_proof_that_verifies_to_the_stored_value() {
    let (system, server, _temp) = make_server();
    let root = seed_state(&system);
    let root_text = root.to_string();
    let token_text = token_hash().to_string();
    let key_text = STANDARD.encode(balance_key());

    let served_root = RpcServerState::get_state_root(&server, &[Value::from(1)]).expect("root");
    assert_eq!(served_root["roothash"], json!(root_text));
    assert_eq!(
        served_root["witnesses"],
        json!([]),
        "a local root is not signed"
    );

    let proof_text = RpcServerState::get_proof(
        &server,
        &[json!(root_text), json!(token_text), json!(key_text)],
    )
    .expect("proof")
    .as_str()
    .expect("base64 proof")
    .to_string();
    assert!(!proof_text.is_empty());

    let verified =
        RpcServerState::verify_proof(&server, &[json!(root_text), json!(proof_text.clone())])
            .expect("proof verifies");
    assert_eq!(verified, json!(STANDARD.encode(BALANCE)));

    let state = RpcServerState::get_state(
        &server,
        &[json!(root_text), json!(token_text), json!(key_text)],
    )
    .expect("state");
    assert_eq!(state, json!(STANDARD.encode(BALANCE)));

    // The served proof is bound to its root: another root must not accept it.
    expect_code(
        RpcServerState::verify_proof(
            &server,
            &[
                json!(UInt256::from([0x11; 32]).to_string()),
                json!(proof_text),
            ],
        ),
        RpcError::invalid_proof(),
    );
    system.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn getstateroot_serves_the_signed_root_once_accepted() {
    let (system, server, _temp) = make_server();
    let root = seed_state(&system);
    let local = RpcServerState::get_state_root(&server, &[Value::from(1)]).expect("local root");
    assert_eq!(local["witnesses"], json!([]));

    // The store files an accepted signed root under the validated key and
    // leaves the local record as it is; `getstateroot` answers with the signed one.
    let mut signed = StateRoot::new_current(1, root);
    signed.witness = Some(Witness::new_with_scripts(
        vec![0x4c, 0x02, 0xaa, 0xbb],
        vec![OpCode::PUSH1.byte()],
    ));
    let mut cache = system.context().store_cache();
    cache
        .try_add(
            neo_system::state_service::record_schema::validated_state_root_record_key(1),
            StorageItem::from_bytes(
                neo_system::state_service::record_schema::encode_state_root_record(&signed),
            ),
        )
        .expect("stage signed root record");
    cache.try_commit().expect("persist signed root");

    let served = RpcServerState::get_state_root(&server, &[Value::from(1)]).expect("root");
    assert_eq!(served["roothash"], json!(root.to_string()));
    assert_eq!(served["index"], 1);
    let witnesses = served["witnesses"].as_array().expect("one witness");
    assert_eq!(witnesses.len(), 1);
    assert_eq!(
        witnesses[0],
        // `PUSHDATA1 0x02 0xaa 0xbb` / `PUSH1` (0x51), as the record stores them.
        json!({ "invocation": "TAKquw==", "verification": "EQ==" })
    );
    system.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn proof_methods_report_the_canonical_errors() {
    let (system, server, _temp) = make_server();
    let root = seed_state(&system);
    let root_text = root.to_string();
    let unknown_root = UInt256::from([0x22; 32]).to_string();
    let unknown_contract = UInt160::from_bytes(&[0x99; 20]).expect("hash").to_string();
    let key_text = STANDARD.encode(balance_key());
    let absent_key = STANDARD.encode([0x77; 20]);

    expect_code(
        RpcServerState::get_proof(
            &server,
            &[
                json!(unknown_root.clone()),
                json!(token_hash().to_string()),
                json!(key_text.clone()),
            ],
        ),
        RpcError::unknown_state_root(),
    );
    expect_code(
        RpcServerState::get_state(
            &server,
            &[
                json!(unknown_root),
                json!(token_hash().to_string()),
                json!(key_text.clone()),
            ],
        ),
        RpcError::unknown_state_root(),
    );
    expect_code(
        RpcServerState::get_proof(
            &server,
            &[
                json!(root_text.clone()),
                json!(unknown_contract.clone()),
                json!(key_text.clone()),
            ],
        ),
        RpcError::unknown_contract(),
    );
    expect_code(
        RpcServerState::get_proof(
            &server,
            &[
                json!(root_text.clone()),
                json!(token_hash().to_string()),
                json!(absent_key.clone()),
            ],
        ),
        RpcError::unknown_storage_item(),
    );
    expect_code(
        RpcServerState::get_state(
            &server,
            &[
                json!(root_text),
                json!(token_hash().to_string()),
                json!(absent_key),
            ],
        ),
        RpcError::invalid_params(),
    );
    expect_code(
        RpcServerState::get_proof(&server, &[json!(unknown_contract), json!(key_text)]),
        RpcError::invalid_params(),
    );

    expect_code(
        RpcServerState::verify_proof(
            &server,
            &[json!(UInt256::zero().to_string()), json!("not base64!")],
        ),
        RpcError::invalid_params(),
    );
    expect_code(
        RpcServerState::verify_proof(
            &server,
            &[json!(UInt256::zero().to_string()), json!("////")],
        ),
        RpcError::invalid_params(),
    );
    let real_proof = RpcServerState::get_proof(
        &server,
        &[
            json!(root.to_string()),
            json!(token_hash().to_string()),
            json!(key_text),
        ],
    )
    .expect("valid proof");
    expect_code(
        RpcServerState::verify_proof(&server, &[json!(UInt256::zero().to_string()), real_proof]),
        RpcError::invalid_proof(),
    );
    expect_code(
        RpcServerState::verify_proof(&server, &[json!(UInt256::zero().to_string())]),
        RpcError::invalid_params(),
    );
    system.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn verifyproof_needs_no_state_service() {
    let (seeded, _seeded_server, _temp) = make_server();
    let root = seed_state(&seeded);
    let proof = RpcServerState::get_proof(
        &_seeded_server,
        &[
            json!(root.to_string()),
            json!(token_hash().to_string()),
            json!(STANDARD.encode(balance_key())),
        ],
    )
    .expect("proof")
    .as_str()
    .expect("base64 proof")
    .to_string();

    let bare = test_system();
    assert!(
        bare.state_store_typed().expect("lookup").is_none(),
        "bare system has no state service"
    );
    let server = RpcServer::new(bare.clone(), Default::default());
    let value = RpcServerState::verify_proof(&server, &[json!(root.to_string()), json!(proof)])
        .expect("proof verifies without a state service");
    assert_eq!(value, json!(STANDARD.encode(BALANCE)));
    bare.shutdown().await.expect("shutdown");
    seeded.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn proof_methods_require_the_state_service() {
    let bare = test_system();
    let server = RpcServer::new(bare.clone(), Default::default());
    expect_code(
        RpcServerState::get_state_root(&server, &[]),
        RpcError::method_not_found(),
    );
    expect_code(
        RpcServerState::get_state_height(&server, &[json!(1)]),
        RpcError::method_not_found(),
    );
    let params = [
        json!(UInt256::zero().to_string()),
        json!(token_hash().to_string()),
        json!(STANDARD.encode(balance_key())),
    ];
    expect_code(
        RpcServerState::get_proof(&server, &params),
        RpcError::method_not_found(),
    );
    expect_code(
        RpcServerState::get_state(&server, &params),
        RpcError::method_not_found(),
    );
    expect_code(
        RpcServerState::find_states(&server, &params),
        RpcError::method_not_found(),
    );
    bare.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn findstates_paginates_and_matches_verifyproof() {
    let (system, server, _temp) = make_server();
    let nodes = Arc::new(MemoryNodes::default());
    let mut trie = Trie::new(nodes.clone(), None, false);
    let state = ContractState::new(
        TOKEN_ID,
        token_hash(),
        NefFile::new("neo-rs-test".to_string(), vec![OpCode::RET.byte()]),
        ContractManifest::new("proof-token".to_string()),
    );
    let contract = BinarySerializer::serialize_stack_value(
        &state.to_stack_value(),
        &ExecutionEngineLimits::default(),
    )
    .expect("serialize contract state");
    trie.put(
        &StorageKey::new(-1, ContractManagement::contract_storage_key(&token_hash())).to_array(),
        contract.as_slice(),
    )
    .expect("put contract");
    for suffix in [b"\x20a".as_slice(), b"\x20b", b"\x20c"] {
        trie.put(
            &StorageKey::new(TOKEN_ID, suffix.to_vec()).to_array(),
            &[suffix[1]],
        )
        .expect("put item");
    }
    trie.commit().expect("commit");
    let root = trie.root_hash().expect("root");
    let mut cache = system.context().store_cache();
    for (mpt_key, value) in nodes.0.lock().unwrap().clone() {
        cache
            .try_add(
                neo_system::state_service::record_schema::trie_node_key(&mpt_key),
                StorageItem::from_bytes(value),
            )
            .expect("stage trie node");
    }
    cache.try_commit().expect("persist seeded state");

    let page1 = RpcServerState::find_states(
        &server,
        &[
            json!(root.to_string()),
            json!(token_hash().to_string()),
            json!(STANDARD.encode([0x20u8])),
            Value::Null,
            json!(2),
        ],
    )
    .expect("page1");
    assert_eq!(page1.get("truncated"), Some(&json!(true)));
    let results = page1
        .get("results")
        .and_then(Value::as_array)
        .expect("results");
    assert_eq!(results.len(), 2);
    let first_proof = page1
        .get("firstProof")
        .and_then(Value::as_str)
        .expect("firstProof");
    let verified =
        RpcServerState::verify_proof(&server, &[json!(root.to_string()), json!(first_proof)])
            .expect("verify firstProof");
    assert_eq!(verified, json!(STANDARD.encode(b"a")));

    let cursor_key = results[1]
        .get("key")
        .and_then(Value::as_str)
        .expect("cursor key");
    let page2 = RpcServerState::find_states(
        &server,
        &[
            json!(root.to_string()),
            json!(token_hash().to_string()),
            json!(STANDARD.encode([0x20u8])),
            json!(cursor_key),
            json!(2),
        ],
    )
    .expect("page2");
    assert_eq!(page2.get("truncated"), Some(&json!(false)));
    assert!(page2.get("lastProof").is_none());

    // C# StatePlugin.FindStates parity: count <= 0 defaults to MaxFindResultItems.
    let zero_count = RpcServerState::find_states(
        &server,
        &[
            json!(root.to_string()),
            json!(token_hash().to_string()),
            json!(STANDARD.encode([0x20u8])),
            Value::Null,
            json!(0),
        ],
    )
    .expect("count=0 defaults to MAX_FIND_STATES_RESULTS");
    assert_eq!(zero_count["results"].as_array().unwrap().len(), 3);
    let neg_count = RpcServerState::find_states(
        &server,
        &[
            json!(root.to_string()),
            json!(token_hash().to_string()),
            json!(STANDARD.encode([0x20u8])),
            Value::Null,
            json!(-1),
        ],
    )
    .expect("count=-1 defaults to MAX_FIND_STATES_RESULTS");
    assert_eq!(neg_count["results"].as_array().unwrap().len(), 3);
    system.shutdown().await.expect("shutdown");
}

#[tokio::test(flavor = "multi_thread")]
async fn experimental_getstoragewithproof_returns_self_verifiable_proof() {
    let (system, server, _temp) = make_server();
    let root = seed_state(&system);
    let resp = RpcServerState::get_storage_with_proof(
        &server,
        &[
            json!(token_hash().to_string()),
            json!(STANDARD.encode(balance_key())),
            json!(1),
        ],
    )
    .expect("get_storage_with_proof");
    assert_eq!(resp["rootIndex"], json!(1));
    assert_eq!(resp["rootHash"], json!(root.to_string()));
    assert_eq!(resp["value"], json!(STANDARD.encode(BALANCE)));
    let verified =
        RpcServerState::verify_proof(&server, &[resp["rootHash"].clone(), resp["proof"].clone()])
            .expect("verify returned proof");
    assert_eq!(verified, resp["value"]);
    system.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn state_proof_methods_match_csharp_parameter_binding_and_bound_error_details() {
    let (system, server, _temp) = make_server();
    let root = seed_state(&system);
    let root_text = root.to_string();
    let token_text = token_hash().to_string();
    let key_b64 = STANDARD.encode(balance_key());
    let key_ws = format!("{} {}", &key_b64[..4], &key_b64[4..]);

    // Missing / null params produce C# Required parameter diagnostics.
    let err = RpcServerState::get_proof(&server, &[]).unwrap_err();
    assert_eq!(err.data(), Some("Required parameter 'rootHash' is missing"));
    let err =
        RpcServerState::get_proof(&server, &[json!(root_text), json!(token_text), Value::Null])
            .unwrap_err();
    assert_eq!(err.data(), Some("Required parameter 'key' is missing"));
    let err = RpcServerState::verify_proof(&server, &[]).unwrap_err();
    assert_eq!(err.data(), Some("Required parameter 'rootHash' is missing"));

    // Oversized invalid params are bounded (no unbounded error reflection).
    let huge = "!".repeat(4096);
    let err = RpcServerState::get_proof(
        &server,
        &[json!(huge.clone()), json!(token_text), json!(key_b64)],
    )
    .unwrap_err();
    assert_eq!(err.data(), Some("Invalid UInt256"));
    let err = RpcServerState::get_proof(
        &server,
        &[json!(root_text), json!(token_text), json!(huge.clone())],
    )
    .unwrap_err();
    assert_eq!(err.data(), Some("Invalid key"));
    let err =
        RpcServerState::get_state(&server, &[json!(root_text), json!(token_text), json!(huge)])
            .unwrap_err();
    assert_eq!(err.data(), Some("Invalid Base64-encoded bytes"));

    // .NET Convert.FromBase64String internal whitespace + extra trailing params accepted.
    let proof = RpcServerState::get_proof(
        &server,
        &[
            json!(root_text),
            json!(token_text),
            json!(key_ws.clone()),
            json!("extra"),
        ],
    )
    .expect("getproof with internal whitespace and extra param");
    let verified =
        RpcServerState::verify_proof(&server, &[json!(root_text), proof, json!("extra")])
            .expect("verifyproof with extra param");
    assert_eq!(verified, json!(STANDARD.encode(BALANCE)));
    let state = RpcServerState::get_state(
        &server,
        &[
            json!(root_text),
            json!(token_text),
            json!(key_ws),
            json!("extra"),
        ],
    )
    .expect("getstate with internal whitespace and extra param");
    assert_eq!(state, json!(STANDARD.encode(BALANCE)));

    // getstate rejects non-string byte[] with C# error message; findstates accepts string/float int count.
    let err =
        RpcServerState::get_state(&server, &[json!(root_text), json!(token_text), json!(123)])
            .unwrap_err();
    assert_eq!(err.data(), Some("Invalid base64-encoded bytes: 123"));
    let found = RpcServerState::find_states(
        &server,
        &[
            json!(root_text),
            json!(token_text),
            json!(STANDARD.encode([20u8])),
            Value::Null,
            json!("10"),
            json!("extra"),
        ],
    )
    .expect("findstates with string count and extra param");
    assert_eq!(found["results"].as_array().unwrap().len(), 1);
    let err = RpcServerState::find_states(
        &server,
        &[
            json!(root_text),
            json!(token_text),
            json!(STANDARD.encode([20u8])),
            Value::Null,
            json!(10.5),
        ],
    )
    .unwrap_err();
    assert_eq!(err.data(), Some("Invalid System.Int32 value: 10.5"));

    system.shutdown().await.expect("shutdown");
}
