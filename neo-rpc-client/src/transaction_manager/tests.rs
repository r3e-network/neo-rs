use super::*;
use crate::test_helpers::{
    localhost_binding_permitted, mock_block_count, mock_calculate_network_fee_exactly,
    mock_invokescript_any, rpc_response,
};
use mockito::Server;
use neo_json::{JArray, JObject, JToken};
use neo_primitives::WitnessScope;
use neo_protocol::ProtocolSettings;
use neo_protocol::signing_data::get_sign_data_vec;
use neo_smart_contract::helper::Helper as ContractHelper;
use neo_smart_contract::witness_verification::verify_witness_multi_signature;
use reqwest::Url;

fn invoke_result_payload(gas_consumed: i64, balance: &str) -> JObject {
    let mut result = JObject::new();
    result.insert("script".to_string(), JToken::String("AA==".to_string()));
    result.insert("state".to_string(), JToken::String("HALT".to_string()));
    result.insert(
        "gasconsumed".to_string(),
        JToken::String(gas_consumed.to_string()),
    );

    let mut stack_item = JObject::new();
    stack_item.insert("type".to_string(), JToken::String("Integer".to_string()));
    stack_item.insert("value".to_string(), JToken::String(balance.to_string()));
    let stack = JArray::from(vec![JToken::Object(stack_item)]);
    result.insert("stack".to_string(), JToken::Array(stack));
    result
}

#[tokio::test]
async fn make_transaction_preserves_signer_scope() {
    if !localhost_binding_permitted() {
        return;
    }
    let mut server = Server::new_async().await;
    mock_block_count(&mut server, 100);
    let response_body = rpc_response(JToken::Object(invoke_result_payload(
        100,
        "10000000000000000",
    )));
    mock_invokescript_any(&mut server, &response_body);

    let url = Url::parse(&server.url()).unwrap();
    let client = Arc::new(RpcClient::builder(url).build().unwrap());
    let key = KeyPair::from_private_key(&[1u8; 32]).expect("key");
    let sender = key.get_script_hash();
    let signers = vec![Signer::new(sender, WitnessScope::GLOBAL)];

    let manager = TransactionManager::make_transaction(client, &[0x01], Some(signers), None)
        .await
        .expect("manager");

    assert_eq!(manager.tx().signers()[0].scopes(), WitnessScope::GLOBAL);
}

#[tokio::test]
async fn make_transaction_preserves_attributes() {
    if !localhost_binding_permitted() {
        return;
    }
    let mut server = Server::new_async().await;
    mock_block_count(&mut server, 100);
    let response_body = rpc_response(JToken::Object(invoke_result_payload(
        100,
        "10000000000000000",
    )));
    mock_invokescript_any(&mut server, &response_body);

    let url = Url::parse(&server.url()).unwrap();
    let client = Arc::new(RpcClient::builder(url).build().unwrap());
    let manager = TransactionManager::make_transaction(
        client,
        &[0x01],
        None,
        Some(vec![TransactionAttribute::HighPriority]),
    )
    .await
    .expect("manager");

    assert_eq!(manager.tx().attributes().len(), 1);
    assert!(matches!(
        manager.tx().attributes()[0],
        TransactionAttribute::HighPriority
    ));
}

#[tokio::test]
async fn make_transaction_without_attributes_uses_empty_list() {
    if !localhost_binding_permitted() {
        return;
    }
    let mut server = Server::new_async().await;
    mock_block_count(&mut server, 100);
    let response_body = rpc_response(JToken::Object(invoke_result_payload(
        100,
        "10000000000000000",
    )));
    mock_invokescript_any(&mut server, &response_body);

    let url = Url::parse(&server.url()).unwrap();
    let client = Arc::new(RpcClient::builder(url).build().unwrap());
    let manager = TransactionManager::make_transaction(client, &[0x01], None, None)
        .await
        .expect("manager");

    assert!(manager.tx().attributes().is_empty());
}

#[tokio::test]
async fn sign_adds_signature_and_sets_fees() {
    if !localhost_binding_permitted() {
        return;
    }
    let mut server = Server::new_async().await;
    mock_block_count(&mut server, 100);
    mock_calculate_network_fee_exactly(&mut server, 100_000_000, 1);
    let response_body = rpc_response(JToken::Object(invoke_result_payload(
        100,
        "10000000000000000",
    )));
    mock_invokescript_any(&mut server, &response_body);

    let url = Url::parse(&server.url()).unwrap();
    let client = Arc::new(
        RpcClient::builder(url)
            .protocol_settings(ProtocolSettings::default_settings())
            .build()
            .unwrap(),
    );
    let key = KeyPair::from_private_key(&[2u8; 32]).expect("key");
    let sender = key.get_script_hash();
    let signers = vec![Signer::new(sender, WitnessScope::GLOBAL)];

    let mut manager =
        TransactionManager::make_transaction(Arc::clone(&client), &[0x01], Some(signers), None)
            .await
            .expect("manager");
    manager.add_signature(&key).expect("add signature");
    let tx = manager.sign().await.expect("sign");

    assert_eq!(tx.network_fee(), 100_000_000);
    assert_eq!(tx.system_fee(), 100);
    assert_eq!(tx.witnesses().len(), 1);

    let invocation = tx.witnesses()[0].invocation_script();
    assert_eq!(invocation.len(), 66);
    let signature = &invocation[2..];
    let sign_data = get_sign_data_vec(&tx, client.protocol_settings.network).expect("sign data");
    assert!(key.verify(&sign_data, signature).expect("verify signature"));
}

#[tokio::test]
async fn sign_rejects_mismatched_key() {
    if !localhost_binding_permitted() {
        return;
    }
    let mut server = Server::new_async().await;
    mock_block_count(&mut server, 100);
    mock_calculate_network_fee_exactly(&mut server, 100_000_000, 1);
    let response_body = rpc_response(JToken::Object(invoke_result_payload(
        100,
        "10000000000000000",
    )));
    mock_invokescript_any(&mut server, &response_body);

    let url = Url::parse(&server.url()).unwrap();
    let client = Arc::new(RpcClient::builder(url).build().unwrap());
    let key = KeyPair::from_private_key(&[3u8; 32]).expect("key");
    let wrong_key = KeyPair::from_private_key(&[4u8; 32]).expect("wrong key");
    let sender = key.get_script_hash();
    let signers = vec![Signer::new(sender, WitnessScope::GLOBAL)];

    let mut manager =
        TransactionManager::make_transaction(Arc::clone(&client), &[0x01], Some(signers), None)
            .await
            .expect("manager");
    let err = manager
        .add_signature(&wrong_key)
        .expect_err("mismatched key");
    assert!(err.to_string().contains("Mismatch ScriptHash"));
}

#[tokio::test]
async fn sign_rejects_duplicate_signature() {
    if !localhost_binding_permitted() {
        return;
    }

    let mut server = Server::new_async().await;
    mock_block_count(&mut server, 100);
    mock_calculate_network_fee_exactly(&mut server, 100_000_000, 2);
    let response_body = rpc_response(JToken::Object(invoke_result_payload(
        100,
        "10000000000000000",
    )));
    mock_invokescript_any(&mut server, &response_body);

    let url = Url::parse(&server.url()).unwrap();
    let client = Arc::new(
        RpcClient::builder(url)
            .protocol_settings(ProtocolSettings::default_settings())
            .build()
            .unwrap(),
    );
    let key = KeyPair::from_private_key(&[9u8; 32]).expect("key");
    let sender = key.get_script_hash();
    let signers = vec![Signer::new(sender, WitnessScope::GLOBAL)];

    let mut manager =
        TransactionManager::make_transaction(Arc::clone(&client), &[0x01], Some(signers), None)
            .await
            .expect("manager");
    manager.add_signature(&key).expect("add signature");
    manager.sign().await.expect("sign");

    manager.add_signature(&key).expect("add signature again");
    let err = manager.sign().await.expect_err("duplicate signature");
    assert!(err.to_string().contains("AddSignature failed"));
    assert!(manager.tx().witnesses().is_empty());
}

#[tokio::test]
async fn sign_rejects_insufficient_gas() {
    if !localhost_binding_permitted() {
        return;
    }

    let mut server = Server::new_async().await;
    mock_block_count(&mut server, 100);
    mock_calculate_network_fee_exactly(&mut server, 100_000_000, 1);
    let response_body = rpc_response(JToken::Object(invoke_result_payload(100, "1")));
    mock_invokescript_any(&mut server, &response_body);

    let url = Url::parse(&server.url()).unwrap();
    let client = Arc::new(
        RpcClient::builder(url)
            .protocol_settings(ProtocolSettings::default_settings())
            .build()
            .unwrap(),
    );
    let key = KeyPair::from_private_key(&[8u8; 32]).expect("key");
    let sender = key.get_script_hash();
    let signers = vec![Signer::new(sender, WitnessScope::GLOBAL)];

    let mut manager =
        TransactionManager::make_transaction(Arc::clone(&client), &[0x01], Some(signers), None)
            .await
            .expect("manager");
    manager.add_signature(&key).expect("add signature");

    let err = manager.sign().await.expect_err("insufficient gas");
    assert!(err.to_string().contains("Insufficient GAS"));
}

#[tokio::test]
async fn sign_multi_sig_witness_follows_verification_script_order() {
    if !localhost_binding_permitted() {
        return;
    }
    let mut server = Server::new_async().await;
    mock_block_count(&mut server, 100);
    mock_calculate_network_fee_exactly(&mut server, 100_000_000, 1);
    let response_body = rpc_response(JToken::Object(invoke_result_payload(
        100,
        "10000000000000000",
    )));
    mock_invokescript_any(&mut server, &response_body);

    let url = Url::parse(&server.url()).unwrap();
    let client = Arc::new(RpcClient::builder(url).build().unwrap());
    let keys: Vec<KeyPair> = [5u8, 6u8, 7u8]
        .into_iter()
        .map(|seed| KeyPair::from_private_key(&[seed; 32]).expect("key"))
        .collect();
    let points: Vec<ECPoint> = keys
        .iter()
        .map(|key| key.get_public_key_point().expect("point"))
        .collect();
    // 2-of-3 contract: only two of the three script keys sign.
    let contract = Contract::create_multi_sig_contract(2, &points);
    let signers = vec![Signer::new(contract.script_hash(), WitnessScope::GLOBAL)];

    let mut manager =
        TransactionManager::make_transaction(Arc::clone(&client), &[0x01], Some(signers), None)
            .await
            .expect("manager");
    // Register the signers in an order unrelated to the verification script.
    manager
        .add_multi_sig(&keys[2], 2, points.clone())
        .expect("add multisig signer c");
    manager
        .add_multi_sig(&keys[0], 2, points)
        .expect("add multisig signer a");
    let tx = manager.sign().await.expect("sign");

    let witness = &tx.witnesses()[0];
    assert_eq!(witness.verification_script(), contract.script.as_slice());
    let signatures: Vec<Vec<u8>> = witness
        .invocation_script()
        .chunks(66)
        .map(|chunk| chunk[2..].to_vec())
        .collect();
    assert_eq!(
        signatures.len(),
        2,
        "a 2-of-3 witness pushes exactly two signatures"
    );

    let sign_data = get_sign_data_vec(&tx, client.protocol_settings.network).expect("sign data");
    let (_, script_keys) =
        ContractHelper::parse_multi_sig_contract(&contract.script).expect("canonical script");
    assert!(
        verify_witness_multi_signature(
            &sign_data,
            &contract.script_hash(),
            2,
            &script_keys,
            &signatures
        )
        .expect("verifier must not fault"),
        "signatures must line up with the verification-script key order"
    );
}

#[tokio::test]
async fn sign_multi_sig_contract() {
    if !localhost_binding_permitted() {
        return;
    }
    let mut server = Server::new_async().await;
    mock_block_count(&mut server, 100);
    mock_calculate_network_fee_exactly(&mut server, 100_000_000, 1);
    let response_body = rpc_response(JToken::Object(invoke_result_payload(
        100,
        "10000000000000000",
    )));
    mock_invokescript_any(&mut server, &response_body);

    let url = Url::parse(&server.url()).unwrap();
    let client = Arc::new(RpcClient::builder(url).build().unwrap());
    let key_a = KeyPair::from_private_key(&[5u8; 32]).expect("key a");
    let key_b = KeyPair::from_private_key(&[6u8; 32]).expect("key b");
    let pub_a = key_a.get_public_key_point().expect("pub a");
    let pub_b = key_b.get_public_key_point().expect("pub b");
    let contract = Contract::create_multi_sig_contract(2, &[pub_a.clone(), pub_b.clone()]);
    let signers = vec![Signer::new(contract.script_hash(), WitnessScope::GLOBAL)];

    let mut manager =
        TransactionManager::make_transaction(Arc::clone(&client), &[0x01], Some(signers), None)
            .await
            .expect("manager");
    manager
        .add_multi_sig(&key_a, 2, vec![pub_a.clone(), pub_b.clone()])
        .expect("add multisig a");
    manager
        .add_multi_sig(&key_b, 2, vec![pub_a, pub_b])
        .expect("add multisig b");
    let tx = manager.sign().await.expect("sign");
    assert_eq!(tx.witnesses().len(), 1);
}

#[tokio::test]
async fn add_witness_by_hash_adds_second_witness() {
    if !localhost_binding_permitted() {
        return;
    }
    let mut server = Server::new_async().await;
    mock_block_count(&mut server, 100);
    mock_calculate_network_fee_exactly(&mut server, 100_000_000, 1);
    let response_body = rpc_response(JToken::Object(invoke_result_payload(
        100,
        "10000000000000000",
    )));
    mock_invokescript_any(&mut server, &response_body);

    let url = Url::parse(&server.url()).unwrap();
    let client = Arc::new(RpcClient::builder(url).build().unwrap());
    let key = KeyPair::from_private_key(&[7u8; 32]).expect("key");
    let sender = key.get_script_hash();
    let signers = vec![
        Signer::new(sender, WitnessScope::GLOBAL),
        Signer::new(UInt160::zero(), WitnessScope::GLOBAL),
    ];

    let mut manager =
        TransactionManager::make_transaction(Arc::clone(&client), &[0x01], Some(signers), None)
            .await
            .expect("manager");
    manager
        .add_witness_with_hash(&UInt160::zero())
        .expect("add witness");
    manager.add_signature(&key).expect("add signature");
    let tx = manager.sign().await.expect("sign");
    assert_eq!(tx.witnesses().len(), 2);
    assert_eq!(tx.witnesses()[0].verification_script().len(), 40);
    assert_eq!(tx.witnesses()[0].invocation_script().len(), 66);
}
