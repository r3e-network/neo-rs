//! Fully signed transactions are evidence for inspection, never an approval input.
use super::*;
use crate::test_support::{persist_transaction_record, test_system_with};
use neo_protocol::ProtocolSettings;

fn manual(payload: String) -> Value {
    json!({"kind":"council","source":"manual","payload":payload})
}

// Build the two standard representations independently of the packet parser.
// The context holds signature parameters in reverse witness order.
fn signed(
    committee: &Committee,
    keys: &[KeyPair],
    network: u32,
    expiry: u32,
) -> (Transaction, Value) {
    let mut tx = Transaction::new();
    tx.set_valid_until_block(expiry);
    tx.set_network_fee(10_000_000);
    tx.set_system_fee(2_000_000);
    tx.set_signers(vec![Signer::new(
        committee.contract.script_hash(),
        WitnessScope::CALLED_BY_ENTRY,
    )]);
    let mut script = ScriptBuilder::new();
    script
        .emit_push_int(100_000_000)
        .emit_push_int(1)
        .emit_pack();
    crate::rpc_helpers::emit_contract_invocation(
        &mut script,
        &NeoToken::new().hash(),
        "setGasPerBlock",
        CallFlags::ALL,
    )
    .unwrap();
    tx.set_script(script.to_array());

    let payload = get_sign_data_vec(&tx, network).unwrap();
    let mut signatures = Map::new();
    let mut invocation = Vec::new();
    let mut parameters = Vec::new();
    for index in [0, 2, 3] {
        let key = &keys[index];
        let signature = key.sign(&payload).unwrap();
        invocation.extend_from_slice(&[0x0c, 0x40]);
        invocation.extend_from_slice(&signature);
        let encoded = Base64::encode(&signature);
        signatures.insert(Hex::encode(key.compressed_public_key()), json!(encoded));
        parameters.push(json!({"type":"Signature","value":encoded}));
    }
    parameters.reverse();
    tx.set_witnesses(vec![Witness::new_with_scripts(
        invocation,
        committee.contract.script.clone(),
    )]);
    let mut context = unsigned(network, &tx.try_get_hash_data().unwrap());
    context["hash"] = json!(tx.hash().to_string());
    context["items"][committee.contract.script_hash().to_string()] = json!({
        "script":Base64::encode(&committee.contract.script),
        "signatures":signatures, "parameters":parameters,
    });
    (tx, context)
}

fn fixture() -> (Committee, Vec<KeyPair>, ProtocolSettings) {
    let mut keys: Vec<_> = (0..4).map(|_| KeyPair::generate().unwrap()).collect();
    keys.sort_by_key(|key| key.get_public_key_point().unwrap());
    let settings = ProtocolSettings {
        validators_count: 4,
        standby_committee: keys
            .iter()
            .map(|k| k.get_public_key_point().unwrap())
            .collect(),
        network: 99102612,
        seed_list: Vec::new(),
        ..ProtocolSettings::default_settings()
    };
    (
        Committee::new(&settings.standby_committee, 4).unwrap(),
        keys,
        settings,
    )
}

#[tokio::test]
async fn complete_manual_transaction_is_inspectable_only_while_valid_and_uncommitted() {
    let (committee, keys, settings) = fixture();
    let system = test_system_with(settings);
    let settings = system.settings();
    let (tx, context) = signed(&committee, &keys, settings.network, 200);
    let bytes = tx.try_to_bytes().unwrap();
    let inspect = |packet: &Value| RpcServerWallet::inspect_council(&system, packet, 100_000_000);
    let base64 = manual(Base64::encode(&bytes));
    let expected = inspect(&base64).unwrap();
    assert_eq!(expected["signature_count"], 3);
    assert_eq!(expected["threshold"], 3);
    assert_eq!(expected["hash"], context["hash"]);
    assert_eq!(expected["simulation"]["vmstate"], "HALT");
    let signers = [0usize, 2, 3].map(|i| Hex::encode(keys[i].compressed_public_key()));
    assert_eq!(expected["verified_signers"], json!(signers));
    let cache = PersistenceDataCache::new(false);
    // The fourth member has not signed this transaction, but approval must
    // still fail because the other three already met the threshold.
    for packet in [
        base64.clone(),
        manual(Hex::encode(&bytes)),
        manual(tx.to_json(settings).to_string()),
        manual(context.to_string()),
    ] {
        assert_eq!(inspect(&packet).unwrap(), expected);
        assert!(
            committee
                .parse(&packet, settings, &cache, Some(&committee.keys[1]))
                .is_err()
        );
    }
    assert!(RpcServerWallet::inspect_council(&system, &base64, 0).is_err());
    let (expired, _) = signed(&committee, &keys, settings.network, 0);
    assert!(
        inspect(&manual(Hex::encode(expired.try_to_bytes().unwrap())))
            .unwrap_err()
            .contains("expired")
    );
    assert_eq!(system.mempool().lock().count(), 0);
    persist_transaction_record(&mut system.context().store_snapshot_cache(), &tx, 0);
    assert!(inspect(&base64).unwrap_err().contains("already committed"));
    system.shutdown().await.unwrap();
}

#[test]
fn complete_context_requires_matching_verified_map_and_reversed_slots() {
    let (committee, keys, settings) = fixture();
    let (tx, context) = signed(&committee, &keys, settings.network, 200);
    let hash = committee.contract.script_hash().to_string();
    let key = Hex::encode(&committee.keys[0]);
    let cache = PersistenceDataCache::new(false);
    let accepts = |text| {
        committee
            .parse(&manual(text), &settings, &cache, None)
            .is_ok()
    };
    assert!(accepts(context.to_string()));
    for case in ["empty", "clear", "swap", "missing", "wrong", "extra"] {
        let mut damaged = context.clone();
        let item = &mut damaged["items"][&hash];
        match case {
            "empty" => item["signatures"] = json!({}),
            "clear" => item["parameters"] = json!(vec![json!({"type":"Signature"}); 3]),
            "swap" => item["parameters"].as_array_mut().unwrap().swap(0, 2),
            "missing" => item["parameters"][1]["value"] = Value::Null,
            "wrong" => {
                // The map and parameters agree with each other but the signature is invalid.
                let invalid = json!(Base64::encode([0u8; 64]));
                item["signatures"][&key] = invalid.clone();
                item["parameters"][2]["value"] = invalid;
            }
            _ => {
                let data = get_sign_data_vec(&tx, settings.network).unwrap();
                item["signatures"][Hex::encode(&committee.keys[1])] =
                    json!(Base64::encode(keys[1].sign(&data).unwrap()));
            }
        }
        assert!(!accepts(damaged.to_string()), "{case}");
    }
    let script = tx.witnesses()[0].invocation_script();
    let mut reordered = script.to_vec();
    reordered.rotate_left(SIGNATURE_INVOCATION_SCRIPT_LENGTH);
    let extra = [script, &script[..SIGNATURE_INVOCATION_SCRIPT_LENGTH]].concat();
    for malformed in [reordered, extra] {
        let mut wrong = tx.clone();
        wrong.set_witnesses(vec![Witness::new_with_scripts(
            malformed,
            committee.contract.script.clone(),
        )]);
        assert!(!accepts(Base64::encode(wrong.try_to_bytes().unwrap())));
        assert!(!accepts(wrong.to_json(&settings).to_string()));
    }
}
