//! Exercise the same locked wallet, policy, VM and mempool preflight used by
//! operators. Everything, including committee membership, is local to this test.
use super::*;
use crate::admin::council::CouncilBridge;
use crate::keystore::signing_provider::initialize_council_signer;
use neo_execution::{Contract, native::NeoToken};
use neo_rpc_server::admin::AdminSigning;

const PASSWORD: &str = "isolated approval fixture";
const FEE_CAP: u64 = 12_000_000;

#[test]
fn council_wizard_pins_exactly_one_key_and_preserves_conflicting_profiles() {
    use crate::admin::tests::console_validator;
    use crate::config::NodeRole;
    let dir = tempfile::tempdir().unwrap();
    let profile = dir.path().join("council.toml");
    std::fs::write(&profile, "role='council'\n").unwrap();
    let cli = || NodeCli {
        web: true,
        admin_bind: "127.0.0.1".into(),
        config: Some(profile.clone()),
        ..Default::default()
    };
    let validator = console_validator(cli());
    let roots = build_admin_allowed_roots(&profile, None);
    let file = dir.path().join("council.json");
    let settings = Arc::new(ProtocolSettings::mainnet());
    let wallet = Nep6Wallet::from_json(
        r#"{"version":"1.0","scrypt":{"n":2,"r":1,"p":1},"accounts":[]}"#,
        settings.clone(),
    )
    .unwrap();
    assert!(wallet.unlock(PASSWORD).unwrap());
    let first = KeyPair::generate().unwrap();
    let second = KeyPair::generate().unwrap();
    wallet.create_account(first.private_key()).unwrap();
    wallet.create_account(second.private_key()).unwrap();
    wallet.export(file.to_str().unwrap(), PASSWORD).unwrap();
    wallet.lock();
    let attach = attach_node_wallet_action(
        json!({"path":file,"password":PASSWORD}),
        &settings,
        &profile,
        &validator,
        &roots,
        &Default::default(),
    )
    .unwrap();
    assert!(attach["note"].as_str().unwrap().contains("locked"));
    let attached = std::fs::read_to_string(&profile).unwrap();
    let first_key = Hex::encode(first.compressed_public_key());
    let second_key = Hex::encode(second.compressed_public_key());
    let setup = |purpose: &str, pinned: Option<String>| {
        configure_signer_service_action(
            json!({"path":file,"password":PASSWORD,"account":first.get_script_hash().to_string(),"max_fee_units":FEE_CAP,
        "state_path":dir.path().join("audit.jsonl"),"purposes":[purpose]}),
            &settings,
            &profile,
            &validator,
            &roots,
            &identity::Identity {
                pinned,
                role: Some(NodeRole::Council),
                ..Default::default()
            },
        )
    };
    assert!(setup("consensus", None).is_err());
    assert!(setup("transaction", Some(second_key.clone())).is_err());
    assert_eq!(std::fs::read_to_string(&profile).unwrap(), attached);
    let conflict = format!("role_public_key='{second_key}'\n{attached}");
    std::fs::write(&profile, &conflict).unwrap();
    assert!(setup("transaction", None).is_err());
    assert_eq!(std::fs::read_to_string(&profile).unwrap(), conflict);
    std::fs::write(&profile, &attached).unwrap();
    let approved = setup("transaction", None).unwrap();
    let saved = std::fs::read_to_string(&profile).unwrap();
    assert!(!saved.contains(PASSWORD));
    assert_eq!(
        approved["applied"],
        json!(["signer_service", "role_public_key"])
    );
    let config = NodeConfig::load_deployment(None, Some(&profile), None, None).unwrap();
    assert_eq!(config.role_public_key.as_deref(), Some(first_key.as_str()));
    crate::admin::validate_signing_profile(&config, None).unwrap();
    let mut launch = cli();
    launch.admin_signing = true;
    launch.admin_token = Some(Hex::encode(neo_primitives::random::random_array::<32>()));
    assert!(
        crate::admin::prepare_admin(&launch, &config, None)
            .unwrap()
            .is_some()
    );
    assert!(!dir.path().join("audit.jsonl").exists());
}

fn member(
    directory: &Path,
    system: &Arc<NeoSystem>,
    key: &KeyPair,
) -> (AdminSigning, Arc<Nep6Wallet>) {
    let account = key.get_script_hash();
    let public = Hex::encode(key.compressed_public_key());
    let path = directory.join(format!("{account}.json"));
    let journal = directory.join(format!("{account}.jsonl"));
    let settings = system.settings();
    let wallet = Nep6Wallet::from_json(
        r#"{"version":"1.0","scrypt":{"n":2,"r":1,"p":1},"accounts":[]}"#,
        Arc::new(settings.clone()),
    )
    .unwrap();
    assert!(wallet.unlock(PASSWORD).unwrap());
    wallet.create_account(key.private_key()).unwrap();
    wallet.export(path.to_str().unwrap(), PASSWORD).unwrap();
    wallet.lock();
    let wallet = Arc::new(
        Nep6Wallet::open_locked(path.to_str().unwrap(), Arc::new(settings.clone())).unwrap(),
    );
    let config: NodeConfig = toml::from_str(&format!(
        r#"
role="council"
role_public_key="{public}"
[signer_service]
enabled=true
state_path='{}'
max_fee_units={FEE_CAP}
quota_limit_units=10
[[signer_service.providers]]
id="local"
type="nep6"
enabled=true
default=true
security_level="software"
purposes=["transaction"]
canonical_encodings=["neo-n3-sign-data-v1"]
algorithms=["ecdsa-p256-sha256"]
[[signer_service.providers.keys]]
key_id="manual"
version=1
account="{account}"
public_key_hex="{public}"
purposes=["transaction"]
"#,
        journal.display()
    ))
    .unwrap();
    let service = initialize_council_signer(&config, settings.network, &wallet).unwrap();
    let provider = Arc::new(NodeWalletProvider::new());
    provider.set_wallet(Some(wallet.clone()));
    let bridge = CouncilBridge::new(config.role_key().unwrap(), None);
    (
        manual_signer(
            system.clone(),
            Some(provider),
            Some(&service),
            FEE_CAP,
            Some(bridge),
        ),
        wallet,
    )
}

fn transaction(contract: &Contract) -> Transaction {
    let mut script = ScriptBuilder::new();
    script.emit_push_int(100_000_000);
    script.emit_push_int(1);
    script.emit_opcode(OpCode::PACK);
    script.emit_push_int(15);
    script.emit_push(b"setGasPerBlock");
    script.emit_push(&NeoToken::new().hash().to_bytes());
    script.emit_syscall("System.Contract.Call").unwrap();
    let mut tx = Transaction::new();
    tx.set_script(script.to_array());
    tx.set_signers(vec![Signer::new(
        contract.script_hash(),
        WitnessScope::CALLED_BY_ENTRY,
    )]);
    tx.set_valid_until_block(200);
    tx.set_system_fee(2_000_000);
    tx.set_network_fee(10_000_000);
    tx
}

fn manual(payload: impl Into<String>) -> JsonValue {
    json!({"kind":"council","payload":payload.into()})
}

fn check_manual_wire_forms(
    sign: &AdminSigning,
    tx: &Transaction,
    settings: &ProtocolSettings,
    reviewed: &JsonValue,
) {
    let body = tx.try_get_hash_data().unwrap();
    // C# SerializeUnsigned, Serialize with Witnesses = [], and one empty witness.
    let empty_array = tx.try_to_bytes().unwrap();
    assert_eq!(empty_array.strip_suffix(&[0]), Some(body.as_slice()));
    assert!(Transaction::from_bytes(&empty_array).is_err());
    let mut placeholder = tx.clone();
    placeholder.set_witnesses(vec![Witness::new_with_scripts(Vec::new(), Vec::new())]);
    let one_empty = placeholder.try_to_bytes().unwrap();
    for bytes in [&body, &empty_array, &one_empty] {
        for text in [Hex::encode(bytes), Base64::encode(bytes)] {
            let preview = sign(SigningStage::Preview, &manual(text), None).unwrap();
            assert_eq!(&preview, reviewed);
        }
    }
    let mut minimal = tx.to_json(settings);
    for field in ["hash", "sender", "size", "witnesses"] {
        minimal.as_object_mut().unwrap().remove(field).unwrap();
    }
    for doc in [tx.to_json(settings), minimal, placeholder.to_json(settings)] {
        let preview = sign(SigningStage::Preview, &manual(doc.to_string()), None).unwrap();
        assert_eq!(&preview, reviewed);
    }
    let reject = |bytes: Vec<u8>| {
        let draft = manual(Base64::encode(bytes));
        assert!(sign(SigningStage::Preview, &draft, None).is_err());
    };
    for mut bytes in [empty_array, one_empty] {
        bytes.push(0);
        reject(bytes);
    }
    reject([&body[..body.len() - 2], &[0]].concat());
    for tail in [&[1][..], &[1, 0], &[0xfd, 0, 0]] {
        reject([body.as_slice(), tail].concat());
    }
    // A zero count cannot normalize a noncanonical script-length prefix.
    let at = body.len() - tx.script().len() - 1;
    assert_eq!(usize::from(body[at]), tx.script().len());
    reject([&body[..at], &[0xfd, body[at], 0], tx.script(), &[0]].concat());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn council_offline_proposal_matches_manual_bytes_and_binds_submission_to_the_site() {
    // Synthetic committee and closed local system. Exercise the site packet
    // shape without contacting a network or submitting a signature.
    let dir = tempfile::tempdir().unwrap();
    let members = (0..4)
        .map(|_| KeyPair::generate().unwrap())
        .collect::<Vec<_>>();
    let keys = members
        .iter()
        .map(|k| k.get_public_key_point().unwrap())
        .collect::<Vec<_>>();
    let contract = Contract::create_multi_sig_contract(3, &keys);
    let settings = ProtocolSettings {
        network: neo_primitives::constants::TESTNET_MAGIC,
        validators_count: 4,
        standby_committee: keys,
        seed_list: Vec::new(),
        ..ProtocolSettings::default_settings()
    };
    let system = NeoSystem::new(settings, None, None).unwrap();
    let settings = system.settings();
    fund_test_wallet(&system, contract.script_hash());
    let tx = transaction(&contract);
    let raw = Hex::encode(tx.try_get_hash_data().unwrap());
    let data = neo_protocol::get_sign_data_vec(&tx, settings.network).unwrap();
    let existing = &members[2];
    let sig = existing.sign(&data).unwrap();
    let request = json!({"kind":"council","source":"neo3scan","proposal":{
        "id":41,"network":"testnet","status":"PENDING","signers_required":3,"unsigned_tx":raw,
        "title":"Untrusted label, do not use it for authorization",
        "params":{"network_magic":settings.network,"hash":tx.hash().to_string(),"governance_mode":"official",
          "unsigned_tx":raw,"scriptHash":contract.script_hash().to_string().trim_start_matches("0x"),
          "committee_pubkeys":members.iter().map(|m|Hex::encode(m.compressed_public_key())).collect::<Vec<_>>(),
          "committee_verification_script":Hex::encode(&contract.script)},
        "signatures":[{"request_id":"41","public_key":Hex::encode(existing.compressed_public_key()),
          "signature":Hex::encode(sig),"signer_address":existing.get_script_hash().to_address_with_version(settings.address_version)}]
    }});
    let (sign, _) = member(dir.path(), &system, &members[0]);
    let external = sign(SigningStage::Preview, &request, None).unwrap();
    let local = sign(SigningStage::Preview, &manual(raw.clone()), None).unwrap();
    for field in [
        "commitment",
        "hash",
        "unsigned_tx",
        "calls",
        "threshold",
        "members",
        "network_magic",
    ] {
        assert_eq!(external[field], local[field], "{field}");
    }
    assert_eq!(external["signature_count"], 1);
    assert_eq!(
        external["verified_signers"],
        json!([Hex::encode(existing.compressed_public_key())])
    );
    assert_eq!(local["verified_signers"], json!([]));
    assert!(!external.to_string().contains("Untrusted label"));
    for (path, bad) in [
        ("/proposal/status", json!("EXECUTED")),
        ("/proposal/params/hash", json!("0x00")),
        ("/proposal/params/committee_pubkeys/0", json!("00")),
        ("/proposal/params/scriptHash", json!("00")),
        ("/proposal/params/network_magic", json!(99102612)),
        ("/proposal/unsigned_tx", json!("00")),
        ("/proposal/signers_required", json!(1)),
        ("/proposal/signatures/0/signature", json!("ff".repeat(64))),
        ("/proposal/signatures/0/request_id", json!(42)),
        ("/proposal/network", json!("mainnet")),
    ] {
        let mut changed = request.clone();
        *changed.pointer_mut(path).unwrap() = bad;
        assert!(
            sign(SigningStage::Preview, &changed, None).is_err(),
            "{path}"
        );
    }
    let mut mixed = request.clone();
    mixed["payload"] = json!(raw);
    assert!(sign(SigningStage::Preview, &mixed, None).is_err());
    let mut with_count = request.clone();
    with_count["proposal"]["unsigned_tx"] = json!(format!("{raw}00"));
    with_count["proposal"]["params"]["unsigned_tx"] = json!(format!("{raw}00"));
    assert!(sign(SigningStage::Preview, &with_count, None).is_err());
    let stage = SigningStage::approved(&external);
    // Same N3 bytes do not transfer authority across sources or signer lists.
    assert!(
        sign(SigningStage::approved(&local), &request, Some(PASSWORD))
            .unwrap_err()
            .contains("transaction details or policy changed")
    );
    let approved = tokio::task::spawn_blocking(move || sign(stage, &request, Some(PASSWORD)))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(approved["transaction"]["request_id"], 41);
    assert_eq!(approved["submission_ticket"].as_str().unwrap().len(), 64);
    assert_eq!(approved["transaction"]["signature_count"], 2);
    assert_eq!(approved["relayed"], false);
    assert!(
        members[0]
            .verify(
                &data,
                &Hex::try_decode(approved["signature"].as_str().unwrap()).unwrap()
            )
            .unwrap()
    );
    assert_eq!(system.mempool().lock().count(), 0);
    system.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn council_transaction_round_trip_accepts_hex_context_and_partial_witness() {
    let dir = tempfile::tempdir().unwrap();
    let mut members = (0..4)
        .map(|_| KeyPair::generate().unwrap())
        .collect::<Vec<_>>();
    members.sort_by_key(|key| key.get_public_key_point().unwrap());
    let keys = members
        .iter()
        .map(|k| k.get_public_key_point().unwrap())
        .collect::<Vec<_>>();
    let contract = Contract::create_multi_sig_contract(3, &keys);
    let settings = ProtocolSettings {
        network: 99102612,
        validators_count: 4,
        standby_committee: keys,
        seed_list: Vec::new(),
        ..ProtocolSettings::default_settings()
    };
    let system = NeoSystem::new(settings, None, None).unwrap();
    fund_test_wallet(&system, contract.script_hash());
    let tx = transaction(&contract);
    let unsigned = tx.try_get_hash_data().unwrap();
    let hash = tx.hash().to_string();
    let base64 = manual(Base64::encode(&unsigned));
    let mut input = manual(format!("0x{}", Hex::encode(&unsigned)));
    let (other, _) = member(dir.path(), &system, &KeyPair::generate().unwrap());
    assert!(
        other(SigningStage::Preview, &base64, None)
            .unwrap_err()
            .contains("not a current committee member")
    );
    let mut confirmed = Vec::<String>::new();
    for (index, idx) in [3, 0, 2].into_iter().enumerate() {
        let key = &members[idx];
        let (sign, wallet) = member(dir.path(), &system, key);
        let locked = || {
            wallet
                .get_account(&key.get_script_hash())
                .unwrap()
                .get_key()
                .is_none()
        };
        assert!(locked());
        let reviewed = sign(SigningStage::Preview, &input, None).unwrap();
        assert_eq!(reviewed["hash"], hash);
        assert_eq!(reviewed["source"], "manual");
        assert_eq!(reviewed["threshold"], 3);
        assert_eq!(reviewed["signature_count"], index);
        assert_eq!(reviewed["verified_signers"], json!(confirmed));
        assert_eq!(reviewed["calls"][0]["method"], "setGasPerBlock");
        assert_eq!(reviewed["simulation"]["vmstate"], "HALT");
        assert!(reviewed["request_id"].is_null());
        assert!(locked());
        if index == 0 {
            check_manual_wire_forms(&sign, &tx, system.settings(), &reviewed);
            input = manual(Base64::encode(tx.try_to_bytes().unwrap()));
            for case in ["expired", "global", "price", "cheap", "wrong", "script"] {
                let mut bad = tx.clone();
                match case {
                    "expired" => bad.set_valid_until_block(0),
                    "global" => bad.set_signers(vec![Signer::new(
                        contract.script_hash(),
                        WitnessScope::GLOBAL,
                    )]),
                    "price" => bad.set_network_fee(10_000_001),
                    "cheap" => bad.set_network_fee(1),
                    "wrong" => bad.set_signers(vec![Signer::new(
                        key.get_script_hash(),
                        WitnessScope::CALLED_BY_ENTRY,
                    )]),
                    _ => bad.set_script(vec![OpCode::PUSH1 as u8]),
                }
                let pasted = manual(bad.to_json(system.settings()).to_string());
                assert!(
                    sign(SigningStage::Preview, &pasted, None).is_err(),
                    "{case}"
                );
                for wire in [
                    bad.try_get_hash_data().unwrap(),
                    bad.try_to_bytes().unwrap(),
                ] {
                    let body = manual(Hex::encode(wire));
                    assert!(sign(SigningStage::Preview, &body, None).is_err(), "{case}");
                }
            }
            let mut changed = reviewed.clone();
            changed["calls"][0]["current"] = json!("499999999");
            assert!(
                sign(SigningStage::approved(&changed), &input, Some(PASSWORD))
                    .unwrap_err()
                    .contains("transaction details or policy changed")
            );
            assert!(locked());
            assert!(sign(SigningStage::approved(&reviewed), &input, Some("incorrect")).is_err());
            assert!(locked());
        }
        let call = sign.clone();
        let approval = SigningStage::approved(&reviewed);
        let response = tokio::task::spawn_blocking(move || call(approval, &input, Some(PASSWORD)))
            .await
            .unwrap()
            .unwrap();
        assert!(locked());
        assert_eq!(response["relayed"], false);
        assert!(response["submission_ticket"].is_null());
        assert_eq!(response["complete"], index == 2);
        assert_eq!(response["transaction"]["signature_count"], index + 1);
        confirmed.push(Hex::encode(key.compressed_public_key()));
        confirmed.sort_by_key(|signer| {
            reviewed["members"]
                .as_array()
                .unwrap()
                .iter()
                .position(|k| k == signer)
                .unwrap()
        });
        assert_eq!(
            response["transaction"]["verified_signers"],
            json!(confirmed)
        );
        assert_eq!(response["context"]["hash"], hash);
        let context = &response["context"];
        let mut damaged = context.clone();
        damaged["network"] = json!(42);
        assert!(sign(SigningStage::Preview, &manual(damaged.to_string()), None).is_err());
        input = manual(context.to_string());
        assert!(sign(SigningStage::Preview, &input, None).is_err());
        if index < 2 {
            assert!(response["raw_transaction"].is_null());
            let raw = response["partial_transaction"].as_str().unwrap();
            let next = &members[1];
            if index == 0 {
                let (check, _) = member(dir.path(), &system, next);
                let by_context = check(SigningStage::Preview, &input, None).unwrap();
                let mut wire = Base64::try_decode(raw).unwrap();
                let partial = Transaction::from_bytes(&wire)
                    .unwrap()
                    .to_json(system.settings());
                let pasted = manual(partial.to_string());
                assert!(sign(SigningStage::Preview, &pasted, None).is_err());
                for body in [manual(raw), manual(Hex::encode(&wire)), pasted.clone()] {
                    let preview = check(SigningStage::Preview, &body, None).unwrap();
                    assert_eq!(preview, by_context);
                }
                let mut damaged_json = partial;
                // Preserve the script length and every derived field. The common
                // witness parser must still reject an invalid invocation.
                damaged_json["witnesses"][0]["invocation"] = json!(Base64::encode([0u8; 66]));
                assert!(
                    check(
                        SigningStage::Preview,
                        &manual(damaged_json.to_string()),
                        None
                    )
                    .is_err()
                );
                let mut broken = context.clone();
                broken["items"][contract.script_hash().to_string()]["signatures"]
                    [Hex::encode(key.compressed_public_key())] = json!(Base64::encode([0u8; 64]));
                assert!(check(SigningStage::Preview, &manual(broken.to_string()), None).is_err());
                wire.push(0);
                assert!(check(SigningStage::Preview, &manual(Hex::encode(wire)), None).is_err());
                let approved = tokio::task::spawn_blocking(move || {
                    check(SigningStage::approved(&by_context), &pasted, Some(PASSWORD))
                })
                .await
                .unwrap()
                .unwrap();
                assert_eq!(approved["transaction"]["hash"], hash);
                assert_eq!(approved["transaction"]["signature_count"], 2);
                assert_eq!(approved["relayed"], false);
            } else {
                input = manual(raw);
            }
        } else {
            assert!(response["partial_transaction"].is_null());
            let data = Base64::try_decode(response["raw_transaction"].as_str().unwrap()).unwrap();
            let signed = Transaction::from_bytes(&data).unwrap();
            assert_eq!(signed.try_get_hash_data().unwrap(), unsigned);
            let check = system.mempool().lock().prepare_preflight(&signed).unwrap();
            let snapshot = system.try_read_snapshot().unwrap();
            assert_eq!(
                check.verify(snapshot.data_cache(), system.settings()),
                neo_primitives::VerifyResult::Succeed
            );
        }
    }
    assert_eq!(system.mempool().lock().count(), 0);
    system.shutdown().await.unwrap();
}
