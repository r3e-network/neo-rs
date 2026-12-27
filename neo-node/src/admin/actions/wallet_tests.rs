use super::*;
mod council;
use crate::admin::manual_signer;
use crate::config::SignerProviderKind;
use crate::keystore::signing_provider::{ActiveSignerBackend, initialize_signer_service};
use crate::keystore::wallet_provider::NodeWalletProvider;
use neo_cryptography::Base64;
use neo_execution::{GasToken, NativeContract, application_engine::ApplicationEngine};
use neo_keystore::signing::SecurityLevel;
use neo_primitives::{TriggerType, UInt160, WitnessScope, codec::BinaryWriter};
use neo_protocol::payloads::{Signer, Transaction, Witness};
use neo_rpc_server::admin::SigningStage;
use neo_storage::persistence::transaction::apply_tracked_items;
use neo_vm::{OpCode, ScriptBuilder};
use neo_wallets::Wallet;

#[test]
fn web_signer_account_requires_a_unique_or_explicit_key() {
    use crate::admin::tests::console_validator;
    use neo_rpc_server::admin::config_api::{backup_path, profile_revision};

    let dir = tempfile::tempdir().unwrap();
    let settings = Arc::new(ProtocolSettings::default());
    let profile = dir.path().join("node.toml");
    let roots = build_admin_allowed_roots(&profile, None);
    let file = dir.path().join("accounts.json");
    let password = "temporary test password";
    // Use the same small test-wallet parameters as the startup tests. Each
    // action reopens the file independently, like a separate Web request.
    let wallet = Nep6Wallet::from_json(
        r#"{"version":"1.0","scrypt":{"n":2,"r":1,"p":1},"accounts":[]}"#,
        settings.clone(),
    )
    .unwrap();
    assert!(wallet.unlock(password).unwrap());
    let add_key = || {
        wallet
            .create_account(KeyPair::generate().unwrap().private_key())
            .unwrap()
    };
    let first = add_key();
    let second = add_key();
    let watch = wallet
        .create_account_watch_only(UInt160::from([0x99; 20]))
        .unwrap();
    let mut document: JsonValue = serde_json::from_str(&wallet.to_json(password).unwrap()).unwrap();
    let entries = document["accounts"].take();
    let entry = |address: String| {
        entries
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["address"] == address)
            .unwrap()
            .clone()
    };
    let mut a = entry(first.address());
    let mut b = entry(second.address());
    let mut observer = entry(watch.address());
    let hash = first.script_hash().to_string();
    let other = second.script_hash().to_string();
    let original = format!(
        "role='dev'\n[unlock_wallet]\nis_active=true\npath='{}'\n",
        file.display()
    );
    std::fs::write(&profile, &original).unwrap();
    let validator = console_validator(NodeCli {
        config: Some(profile.clone()),
        network_magic: Some(99102612),
        ..Default::default()
    });
    let configure = |accounts: JsonValue, account: Option<JsonValue>| {
        let mut wallet_file = document.clone();
        wallet_file["accounts"] = accounts;
        std::fs::write(&file, serde_json::to_vec(&wallet_file).unwrap()).unwrap();
        std::fs::write(&profile, &original).unwrap();
        let backup = backup_path(&profile);
        std::fs::write(&backup, "previous backup").unwrap();
        let mut params = json!({"path":file, "password":password, "revision":profile_revision(&original),
            "state_path":dir.path().join("signer.jsonl")});
        if let Some(account) = account {
            params["account"] = account;
        }
        let result = configure_signer_service_action(
            params,
            &settings,
            &profile,
            &validator,
            &roots,
            &identity::Identity::default(),
        );
        let saved = std::fs::read_to_string(&profile).unwrap();
        let backup = std::fs::read_to_string(backup).unwrap();
        if let Ok(response) = &result {
            let service = load_profile_text(&saved).unwrap().signer_service.unwrap();
            assert_eq!(
                response["account"]["script_hash"],
                service.providers[0].keys[0].account
            );
            assert_eq!(
                response["account"]["public_key_hex"],
                service.providers[0].keys[0].public_key_hex
            );
            assert_eq!(backup, original);
        } else {
            assert_eq!(saved, original);
            assert_eq!(backup, "previous backup");
        }
        result.map(|response| response["account"]["script_hash"].clone())
    };

    assert!(
        configure(json!([a, b]), None)
            .unwrap_err()
            .contains("account")
    );
    observer["isDefault"] = json!(true);
    assert!(configure(json!([a, b, observer]), None).is_err());
    assert_eq!(configure(json!([a, observer]), None).unwrap(), hash);
    a["isDefault"] = json!(true);
    assert_eq!(configure(json!([a, b]), None).unwrap(), hash);
    assert_eq!(configure(json!([a, b]), Some(json!(other))).unwrap(), other);
    assert!(configure(json!([a, observer]), None).is_err());
    b["isDefault"] = json!(true);
    assert!(configure(json!([a, b]), None).is_err());
    assert_eq!(configure(json!([a, b]), Some(json!(hash))).unwrap(), hash);
    b["isDefault"] = json!(false);
    observer["isDefault"] = json!(false);
    for invalid in [
        JsonValue::Null,
        json!(0),
        json!(""),
        json!(format!(" {hash}")),
        json!(&hash[2..]),
        json!(hash.to_uppercase()),
        json!(format!("0x{}", "A".repeat(40))),
        json!(format!("{hash}0")),
        json!("0xnot-a-hash"),
    ] {
        assert!(
            configure(json!([a, b, observer]), Some(invalid))
                .unwrap_err()
                .contains("40 lowercase")
        );
    }
    for missing in [UInt160::default(), watch.script_hash()] {
        assert!(
            configure(json!([a, b, observer]), Some(json!(missing.to_string())))
                .unwrap_err()
                .contains("no key")
        );
    }
    let mut no_contract = a.clone();
    no_contract["contract"] = JsonValue::Null;
    assert!(
        configure(json!([no_contract, b]), Some(json!(hash)))
            .unwrap_err()
            .contains("signature contract")
    );
    a["lock"] = json!(true);
    for requested in [None, Some(json!(hash))] {
        assert!(
            configure(json!([a, b]), requested)
                .unwrap_err()
                .contains("locked")
        );
    }
    assert_eq!(configure(json!([a, b]), Some(json!(other))).unwrap(), other);
    let report =
        open_wallet_action(json!({"path":file,"password":password}), &settings, &roots).unwrap();
    assert_eq!(report["accounts"][0]["script_hash"], hash);
    assert_eq!(report["accounts"][0]["is_locked"], true);
    assert_eq!(report["accounts"][1]["is_locked"], false);
    assert_eq!(report["accounts"][1]["has_key"], true);
}

#[test]
fn web_signer_account_preview_is_stable_and_reports_the_total() {
    let dir = tempfile::tempdir().unwrap();
    let settings = Arc::new(ProtocolSettings::default());
    let roots = build_admin_allowed_roots(&dir.path().join("node.toml"), None);
    let file = dir.path().join("accounts.json");
    let password = "temporary test password";
    let wallet = Nep6Wallet::create(None, None, settings.clone());
    let hashes: Vec<_> = (0..=ACCOUNT_LISTING_CAP)
        .map(|i| UInt160::from([i as u8; 20]))
        .collect();
    for hash in &hashes {
        wallet.create_account_watch_only(*hash).unwrap();
    }
    wallet.set_default_account(hashes.last().unwrap()).unwrap();
    wallet.export(file.to_str().unwrap(), password).unwrap();
    for _ in 0..2 {
        let report =
            open_wallet_action(json!({"path":file,"password":password}), &settings, &roots)
                .unwrap();
        let accounts = report["accounts"].as_array().unwrap();
        assert_eq!(report["account_count"], hashes.len());
        assert_eq!(accounts.len(), ACCOUNT_LISTING_CAP);
        assert_eq!(
            accounts[0]["script_hash"],
            hashes.last().unwrap().to_string()
        );
        assert_eq!(accounts[0]["has_key"], false);
        for (account, hash) in accounts[1..].iter().zip(&hashes) {
            assert_eq!(account["script_hash"], hash.to_string());
        }
    }
}

#[test]
fn signer_journal_path_cannot_replace_profile_with_a_directory() {
    use crate::admin::tests::console_validator;
    use neo_rpc_server::admin::config_api::{backup_path, profile_revision};

    let dir = tempfile::tempdir().unwrap();
    let settings = Arc::new(ProtocolSettings::default());
    let profile = dir.path().join("node.toml");
    let roots = build_admin_allowed_roots(&profile, None);
    let file = dir.path().join("account.json");
    let password = "temporary test password";
    create_wallet_action(json!({"path":file,"password":password}), &settings, &roots).unwrap();
    let original = format!(
        "[unlock_wallet]\nis_active=true\npath='{}'\n",
        file.display()
    );
    std::fs::write(&profile, &original).unwrap();
    let backup = backup_path(&profile);
    std::fs::write(&backup, "previous backup").unwrap();
    let validator = console_validator(NodeCli {
        config: Some(profile.clone()),
        role: Some(crate::config::NodeRole::Dev),
        network_magic: Some(99102612),
        ..Default::default()
    });
    validator(&original).unwrap();
    let error = configure_signer_service_action(
        json!({"path":file, "password":password, "purposes":["transaction"],
            "revision":profile_revision(&original), "state_path":dir.path()}),
        &settings,
        &profile,
        &validator,
        &roots,
        &identity::Identity::default(),
    )
    .unwrap_err();
    assert!(error.contains("signer_service.state_path"), "{error}");
    assert_eq!(std::fs::read_to_string(&profile).unwrap(), original);
    assert_eq!(std::fs::read_to_string(backup).unwrap(), "previous backup");
}

#[test]
fn wallet_rotation_preserves_local_signer_or_requires_explicit_reconfiguration() {
    use crate::{admin::tests::console_validator, config::NodeRole};
    use neo_rpc_server::admin::config_api::{backup_path, profile_revision};

    let dir = tempfile::tempdir().unwrap();
    let settings = Arc::new(ProtocolSettings::default());
    let profile = dir.path().join("node.toml");
    let roots = build_admin_allowed_roots(&profile, None);
    let password = "temporary test password";
    let create = |name| {
        let file = dir.path().join(name);
        create_wallet_action(json!({"path":file,"password":password}), &settings, &roots).unwrap();
        file
    };
    let initial = create("initial.json");
    let moved = dir.path().join("moved.json");
    std::fs::copy(&initial, &moved).unwrap();
    let replacement = create("replacement.json");
    std::fs::write(&profile, "role='dev'\n").unwrap();
    let validator = console_validator(NodeCli {
        config: Some(profile.clone()),
        network_magic: Some(99102612),
        ..Default::default()
    });
    let identity = identity::Identity {
        role: Some(NodeRole::Dev),
        ..Default::default()
    };
    let saved = || std::fs::read_to_string(&profile).unwrap();
    let backup = || std::fs::read_to_string(backup_path(&profile)).unwrap();
    let attach = |path: &Path| {
        attach_node_wallet_action(
            json!({"path":path, "password":password, "revision":profile_revision(&saved())}),
            &settings,
            &profile,
            &validator,
            &roots,
            &identity,
        )
    };
    let configure = |path: &Path, replace| {
        configure_signer_service_action(
            json!({"path":path, "password":password, "purposes":["transaction"],
                "state_path":dir.path().join("signer.jsonl"), "replace_existing":replace,
                "revision":profile_revision(&saved())}),
            &settings,
            &profile,
            &validator,
            &roots,
            &identity,
        )
    };
    let toggle = |enabled| {
        config_actions::configure_role_action(
            json!({"role":"signer_service","enabled":enabled,"revision":profile_revision(&saved())}),
            &profile,
            &validator,
            &identity,
        )
    };

    attach(&initial).unwrap();
    configure(&initial, false).unwrap();
    attach(&moved).unwrap();
    let original = (saved(), backup());
    let error = attach(&replacement).unwrap_err();
    assert!(error.contains("signer"), "{error}");
    assert!(!error.contains(password) && !error.contains(".json"));
    assert_eq!((saved(), backup()), original);

    toggle(false).unwrap();
    // Re-enabling uses the file lock flag without asking for the password.
    let mut locked: JsonValue = serde_json::from_slice(&std::fs::read(&moved).unwrap()).unwrap();
    locked["accounts"][0]["lock"] = json!(true);
    std::fs::write(&moved, serde_json::to_vec(&locked).unwrap()).unwrap();
    let disabled = (saved(), backup());
    assert!(toggle(true).unwrap_err().contains("signer"));
    assert_eq!((saved(), backup()), disabled);
    std::fs::copy(&initial, &moved).unwrap();
    toggle(true).unwrap();
    toggle(false).unwrap();
    attach(&replacement).unwrap();
    let pending = (saved(), backup());
    let error = toggle(true).unwrap_err();
    assert!(error.contains("signer"), "{error}");
    assert!(!error.contains(password) && !error.contains(".json"));
    assert_eq!((saved(), backup()), pending);
    configure(&replacement, true).unwrap();
    let config = load_profile_text(&saved()).unwrap();
    assert!(config.signer_service.unwrap().enabled);
    assert_eq!(config.unlock_wallet.path.as_deref(), replacement.to_str());
    validator(&saved()).unwrap();
}

#[test]
fn replacing_a_wallet_preserves_the_role_identity_inferred_from_its_signer() {
    use crate::{admin::tests::console_validator, config::NodeRole};
    use neo_rpc_server::admin::config_api::{backup_path, profile_revision};
    let dir = tempfile::tempdir().unwrap();
    let settings = Arc::new(ProtocolSettings::default());
    let profile = dir.path().join("node.toml");
    let roots = build_admin_allowed_roots(&profile, None);
    let password = "temporary test password";
    let create = |name| {
        let file = dir.path().join(name);
        create_wallet_action(json!({"path":file,"password":password}), &settings, &roots).unwrap();
        file
    };
    let active = create("active.json");
    let other = create("unrelated.json");
    let same = dir.path().join("moved.json");
    std::fs::copy(&active, &same).unwrap();
    for (role, purpose) in [
        (NodeRole::Oracle, "oracle_response"),
        (NodeRole::StateValidator, "state_root"),
    ] {
        // The role is specified only on the command line. There is no
        // explicit role_public_key in either the arguments or the profile.
        let before = format!(
            "[unlock_wallet]\nis_active=true\npath='{}'\n",
            active.display()
        );
        std::fs::write(&profile, &before).unwrap();
        let validator = console_validator(NodeCli {
            config: Some(profile.clone()),
            role: Some(role),
            ..Default::default()
        });
        configure_signer_service_action(
            json!({"path":active, "password":password, "purposes":[purpose],
                "state_path":dir.path().join("signer.jsonl")}),
            &settings,
            &profile,
            &validator,
            &roots,
            &identity::Identity::default(),
        )
        .unwrap();
        let original = std::fs::read_to_string(&profile).unwrap();
        let identity = identity::Identity {
            role: Some(role),
            ..Default::default()
        };
        let attach = |path: &Path| {
            attach_node_wallet_action(
                json!({"path":path,"password":password,"revision":profile_revision(&original)}),
                &settings,
                &profile,
                &validator,
                &roots,
                &identity,
            )
        };
        let error = attach(&other).unwrap_err();
        assert!(error.contains("signing identity"), "{error}");
        assert!(!error.contains(password) && !error.contains("unrelated.json"));
        assert_eq!(std::fs::read_to_string(&profile).unwrap(), original);
        assert_eq!(
            std::fs::read_to_string(backup_path(&profile)).unwrap(),
            before
        );
        attach(&same).unwrap();
        let saved = std::fs::read_to_string(&profile).unwrap();
        let parsed = NodeConfig::parse_deployment(&saved, None, Some(role)).unwrap();
        assert_eq!(parsed.unlock_wallet.path.as_deref(), same.to_str());
        let old = NodeConfig::parse_deployment(&original, None, Some(role)).unwrap();
        assert_eq!(
            parsed.role_key().unwrap().unwrap(),
            old.role_key().unwrap().unwrap()
        );
        assert_eq!(
            std::fs::read_to_string(backup_path(&profile)).unwrap(),
            original
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unpinned_consensus_wallet_moves_preserve_the_selected_validator() {
    use crate::{admin::tests::console_validator, config::NodeRole};
    use neo_rpc_server::admin::config_api::{backup_path, profile_revision};

    let dir = tempfile::tempdir().unwrap();
    let profile = dir.path().join("node.toml");
    let roots = build_admin_allowed_roots(&profile, None);
    let active = dir.path().join("active.json");
    let mut members = [KeyPair::generate().unwrap(), KeyPair::generate().unwrap()];
    members.sort_by_key(|key| key.get_public_key_point().unwrap());
    let [earlier, selected] = &members;
    let unrelated = KeyPair::generate().unwrap();
    let password = "temporary test password";
    let original = format!(
        "[network]\nnetwork_type='private'\nnetwork_magic=99102612\nstandby_committee=['{}','{}']\n\
         [unlock_wallet]\nis_active=true\npath='{}'\n\
         [dbft]\nenabled=true\nauto_start=true\nrecovery_logs='{}'\n\
         [dbft.remote_signer]\nenabled = false\nendpoint='127.0.0.1:1'\npublic_key='{}'\n",
        Hex::encode(earlier.compressed_public_key()),
        Hex::encode(selected.compressed_public_key()),
        active.display(),
        dir.path().join("recovery").display(),
        Hex::encode(selected.compressed_public_key()),
    );
    std::fs::write(&profile, &original).unwrap();
    let role = Some(NodeRole::Consensus);
    let config = NodeConfig::parse_deployment(&original, None, role).unwrap();
    let settings = Arc::new(config.protocol_settings());
    let validator = console_validator(NodeCli {
        config: Some(profile.clone()),
        role,
        ..Default::default()
    });
    validator(&original).unwrap();
    let make_wallet = |path: &Path, keys: &[&KeyPair]| {
        let wallet = Arc::new(Nep6Wallet::create(None, None, settings.clone()));
        for key in keys {
            wallet.create_account(key.private_key()).unwrap();
        }
        wallet
            .set_default_account(&keys[0].get_script_hash())
            .unwrap();
        wallet.export(path.to_str().unwrap(), password).unwrap();
        wallet
    };
    // The live wallet's default account is not a validator. The controller
    // selects the second seat, the only validator present in this wallet.
    let provider = Arc::new(NodeWalletProvider::new());
    provider.set_wallet(Some(make_wallet(&active, &[&unrelated, selected])));
    let system = NeoSystem::new((*settings).clone(), None, None).unwrap();
    let mut dbft = config.dbft_settings(&settings).unwrap();
    dbft.as_mut().unwrap().auto_start = false; // No actor or network needed.
    crate::startup::services::maybe_enable_dbft_consensus(
        &dbft,
        &settings,
        &system,
        Some(&provider),
        None,
    )
    .unwrap();
    let identity = identity::Identity {
        role,
        system: Arc::downgrade(&system),
        ..Default::default()
    };
    let attach = |path: &Path, text: &str| {
        attach_node_wallet_action(
            json!({"path":path,"password":password,"revision":profile_revision(text)}),
            &settings,
            &profile,
            &validator,
            &roots,
            &identity,
        )
    };
    let authorize = |path: &Path, text: &str, account: Option<UInt160>| {
        let mut params = json!({"path":path,"password":password,"revision":profile_revision(text),
            "purposes":["consensus"], "state_path":dir.path().join("signer.jsonl")});
        if let Some(account) = account {
            params["account"] = json!(account.to_string());
        }
        configure_signer_service_action(params, &settings, &profile, &validator, &roots, &identity)
    };
    let wrong = dir.path().join("other.json");
    make_wallet(&wrong, &[&unrelated]);
    let both = dir.path().join("both.json");
    make_wallet(&both, &[selected, earlier]);
    let same = dir.path().join("moved.json");
    make_wallet(&same, &[selected]);
    let locked = dir.path().join("locked.json");
    let mut document: JsonValue = serde_json::from_slice(&std::fs::read(&same).unwrap()).unwrap();
    document["accounts"][0]["lock"] = json!(true);
    std::fs::write(&locked, serde_json::to_vec(&document).unwrap()).unwrap();
    // Adding an earlier seat would also silently change an unpinned signer.
    for rejected in [
        attach(&wrong, &original),
        attach(&both, &original),
        attach(&locked, &original),
        authorize(&active, &original, None),
        authorize(&active, &original, Some(unrelated.get_script_hash())),
    ] {
        let message = rejected.unwrap_err();
        assert!(message.contains("validator"), "{message}");
        assert!(!message.contains(password) && !message.contains(".json"));
        assert_eq!(std::fs::read_to_string(&profile).unwrap(), original);
        assert!(!backup_path(&profile).exists());
    }
    system.context().enable_fast_sync_mode();
    assert!(
        attach(&same, &original)
            .unwrap_err()
            .contains("synchronization")
    );
    assert_eq!(std::fs::read_to_string(&profile).unwrap(), original);
    assert!(!backup_path(&profile).exists());
    system.context().disable_fast_sync_mode();
    attach(&same, &original).unwrap();
    let moved = std::fs::read_to_string(&profile).unwrap();
    authorize(&same, &moved, Some(selected.get_script_hash())).unwrap();
    // The unified signer now authorizes only the second seat, so another
    // wallet account for the first one cannot change that binding.
    attach(&both, &std::fs::read_to_string(&profile).unwrap()).unwrap();
    let saved = NodeConfig::load_deployment(None, Some(&profile), role, None).unwrap();
    assert_eq!(saved.unlock_wallet.path.as_deref(), both.to_str());
    assert!(saved.role_public_key.is_none());
    // The role card has no wallet password. It cannot prove that changing
    // between unified signing and ordinary wallet selection keeps the seat.
    let bound = std::fs::read_to_string(&profile).unwrap();
    let backup = std::fs::read_to_string(backup_path(&profile)).unwrap();
    let toggle = |text: &str, enabled| {
        std::fs::write(&profile, text).unwrap();
        config_actions::configure_role_action(
            json!({"role":"signer_service","enabled":enabled,"revision":profile_revision(text)}),
            &profile,
            &validator,
            &identity,
        )
    };
    let mut disabled = bound.parse::<toml_edit::DocumentMut>().unwrap();
    disabled["signer_service"]["enabled"] = toml_edit::value(false);
    for (text, enabled) in [(&bound, false), (&disabled.to_string(), true)] {
        let error = toggle(text, enabled).unwrap_err();
        assert!(error.contains("role_public_key"), "{error}");
        assert_eq!(&std::fs::read_to_string(&profile).unwrap(), text);
        assert_eq!(
            std::fs::read_to_string(backup_path(&profile)).unwrap(),
            backup
        );
    }
    toggle(&bound, true).unwrap();
    toggle(&bound.replace("\"consensus\"", "\"transaction\""), false).unwrap();
    let pinned = format!(
        "role_public_key='{}'\n{bound}",
        Hex::encode(selected.compressed_public_key())
    );
    toggle(&pinned, false).unwrap();
    // A dedicated remote signer takes precedence. This checks the pending
    // profile only, without initializing the remote service.
    let remote = original.replace("enabled = false", "enabled = true");
    std::fs::write(&profile, &remote).unwrap();
    attach(&wrong, &remote).unwrap();
    assert_eq!(
        std::fs::read_to_string(backup_path(&profile)).unwrap(),
        remote
    );
    system.shutdown().await.unwrap();
}

#[test]
fn candidate_changes_are_atomic_role_and_account_bound() {
    use crate::{admin::profile::profile_validator, config::NodeRole};
    use clap::Parser;
    use neo_rpc_server::admin::config_api::profile_revision;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("candidate.toml");
    let file = dir.path().join("identity.json");
    let original = "role='candidate'\n[dbft]\nEnabled=false # preserve alias\nAutoStart=false\n[unlock_wallet]\nIsActive=false\n";
    std::fs::write(&path, original).unwrap();
    let cfg = NodeConfig::parse_deployment(original, None, None).unwrap();
    let settings = Arc::new(cfg.protocol_settings());
    let cli = NodeCli::try_parse_from(["neo-node", "--role", "candidate"]).unwrap();
    let validator = profile_validator(&settings, Arc::new(cli), false, Arc::default());
    let roots = build_admin_allowed_roots(&path, None);
    let password = "candidate test passphrase";
    let wallet =
        create_wallet_action(json!({"path":file,"password":password}), &settings, &roots).unwrap();
    assert_eq!(wallet["accounts"][0]["has_key"], true);
    assert_eq!(wallet["accounts"][0]["is_locked"], false);
    let key = wallet["accounts"][0]["public_key_hex"].as_str().unwrap();
    let wrong = Hex::encode(KeyPair::generate().unwrap().compressed_public_key());
    let id = identity::Identity {
        role: Some(NodeRole::Candidate),
        ..Default::default()
    };
    let attach = |public: &str| {
        attach_node_wallet_action(
            json!({"revision":profile_revision(original),"role_public_key":public,
            "candidate_standby": true,"path":file,"password":password}),
            &settings,
            &path,
            &validator,
            &roots,
            &id,
        )
    };
    assert!(
        attach(&wrong)
            .unwrap_err()
            .contains("matching role_public_key")
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    assert!(!path.with_extension("toml.bak").exists());
    attach(key).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("# preserve alias") && !text.contains(password));
    let cfg = NodeConfig::parse_deployment(&text, None, None).unwrap();
    assert_eq!(cfg.role_public_key.as_deref(), Some(key));
    assert!(cfg.unlock_wallet.is_active && cfg.dbft.unwrap().enabled);
    assert_eq!(
        std::fs::read_to_string(path.with_extension("toml.bak")).unwrap(),
        original
    );
    config_actions::configure_role_action(
        json!({"role":"consensus","auto_recover":false,"revision":profile_revision(&text)}),
        &path,
        &validator,
        &id,
    )
    .unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    let cfg = NodeConfig::parse_deployment(&text, None, None).unwrap();
    assert_eq!(cfg.dbft.unwrap().auto_recover, Some(false));
    let observe =
        json!({"revision":profile_revision(&text),"role_public_key":key,"observe_only":true});
    let mut conflicting = observe.clone();
    conflicting["auto_recover"] = json!(true);
    assert!(id.observe(conflicting, &path, &validator).is_err());
    assert!(
        identity::Identity::default()
            .observe(observe.clone(), &path, &validator)
            .is_err()
    );
    let fixed = identity::Identity {
        role: id.role,
        pinned: Some(wrong),
        ..Default::default()
    };
    assert!(fixed.observe(observe.clone(), &path, &validator).is_err());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
    let result = id.observe(observe, &path, &validator).unwrap();
    assert!(
        result["applied"]
            .as_array()
            .unwrap()
            .iter()
            .any(|field| field == "dbft.auto_recover")
    );
    assert_eq!(
        std::fs::read_to_string(path.with_extension("toml.bak")).unwrap(),
        text
    );
    let cfg =
        NodeConfig::parse_deployment(&std::fs::read_to_string(&path).unwrap(), None, None).unwrap();
    let dbft = cfg.dbft.unwrap();
    assert!(!cfg.unlock_wallet.is_active && !dbft.enabled);
    assert_eq!(dbft.auto_recover, None);
    assert!(file.exists());
}

#[test]
fn key_configuration_refuses_ambiguous_inputs() {
    for bad in [
        json!(["transaction", "transaction"]),
        json!(["transaction", true]),
        json!("transaction"),
        json!([]),
    ] {
        assert!(parse_purposes(&json!({"purposes":bad})).is_err());
    }
    let temp = tempfile::tempdir().unwrap();
    let settings = Arc::new(ProtocolSettings::default());
    let roots = build_admin_allowed_roots(&temp.path().join("node.toml"), None);
    let path = temp.path().join("test.json");
    for field in ["private_key", "key_password", "nep2", "wif"] {
        let mut request = json!({"path":path,"password":"test wallet password"});
        request[field] = json!("invalid");
        assert!(create_wallet_action(request, &settings, &roots).is_err());
        assert!(!path.exists());
    }
}

fn test_transfer(account: UInt160, settings: &ProtocolSettings) -> (Transaction, JsonValue) {
    let mut script = ScriptBuilder::new();
    script.emit_opcode(OpCode::PUSHNULL);
    script.emit_push_int(12345);
    script.emit_push(&[2u8; 20]);
    script.emit_push(&account.to_bytes());
    script.emit_push_int(4);
    script.emit_opcode(OpCode::PACK);
    script.emit_push_int(15);
    script.emit_push(b"transfer");
    script.emit_push(&GasToken::new().hash().to_bytes());
    script.emit_syscall("System.Contract.Call").unwrap();
    script.emit_opcode(OpCode::ASSERT);
    let mut tx = Transaction::new();
    tx.set_script(script.to_array());
    tx.set_signers(vec![Signer::new(account, WitnessScope::CALLED_BY_ENTRY)]);
    tx.set_valid_until_block(3);
    tx.set_system_fee(1_000_000);
    tx.set_network_fee(2_000_000);
    let mut writer = BinaryWriter::new();
    tx.serialize_unsigned(&mut writer).unwrap();
    let value = json!({"type":"Neo.Network.P2P.Payloads.Transaction","network":settings.network,
        "items":{},"hash":tx.hash().to_string(),"data":Base64::encode(writer.into_bytes())});
    (tx, value)
}

fn fund_test_wallet(system: &NeoSystem, account: UInt160) {
    let mut store = system.context().store_snapshot_cache();
    let mut container = Transaction::new();
    container.set_signers(vec![Signer::new(account, WitnessScope::GLOBAL)]);
    container.add_witness(Witness::new());
    let mut engine = ApplicationEngine::new(
        TriggerType::Application,
        Some(Arc::new(container)),
        Arc::new(store.data_cache().clone()),
        None,
        system.settings().clone(),
        400_000_000,
        None,
        neo_execution::native::composition::default_native_services(),
    )
    .unwrap();
    GasToken::new()
        .mint(&mut engine, &account, &100_000_000i64.into(), false)
        .unwrap();
    apply_tracked_items(&mut store, engine.snapshot_cache().tracked_items());
    store.commit();
}

#[test]
fn admin_signing_preflight_checks_the_selected_account_file_lock() {
    use crate::admin::tests::console_validator;

    let dir = tempfile::tempdir().unwrap();
    let profile = dir.path().join("node.toml");
    let file = dir.path().join("account.json");
    let other = dir.path().join("override.json");
    let journal = dir.path().join("signing.jsonl");
    let settings = Arc::new(ProtocolSettings::default());
    let roots = build_admin_allowed_roots(&profile, None);
    let password = "temporary test password";
    create_wallet_action(json!({"path":file,"password":password}), &settings, &roots).unwrap();
    std::fs::write(
        &profile,
        format!(
            "role='dev'\n[unlock_wallet]\nis_active=true\npath='{}'\n",
            file.display()
        ),
    )
    .unwrap();
    let launch = |wallet, admin_signing| NodeCli {
        config: Some(profile.clone()),
        network_magic: Some(99102612),
        web: true,
        wallet,
        admin_signing,
        admin_bind: "127.0.0.1".into(),
        admin_token: Some(Hex::encode(neo_primitives::random::random_array::<32>())),
        wallet_password: Some(password.to_string()),
        ..Default::default()
    };
    configure_signer_service_action(
        json!({"path":file,"password":password,"purposes":["transaction"],"state_path":journal}),
        &settings,
        &profile,
        &console_validator(launch(None, false)),
        &roots,
        &identity::Identity::default(),
    )
    .unwrap();
    let text = std::fs::read_to_string(&profile).unwrap();
    let config = load_profile_text(&text).unwrap();
    let unlocked = std::fs::read(&file).unwrap();
    let mut document: JsonValue = serde_json::from_slice(&unlocked).unwrap();
    document["accounts"][0]["lock"] = json!(true);
    let locked = serde_json::to_vec(&document).unwrap();

    for selected in [None, Some(other)] {
        let cli = launch(selected.clone(), true);
        let target = cli.wallet.as_ref().unwrap_or(&file);
        std::fs::write(target, &unlocked).unwrap();
        let preview = console_validator(launch(selected, true));
        let boot = || crate::admin::prepare_admin(&cli, &config, None);
        assert!(boot().unwrap().is_some());
        preview(&text).unwrap();
        std::fs::write(target, &locked).unwrap();
        for message in [
            boot().err().expect("locked signing account").to_string(),
            preview(&text).unwrap_err(),
        ] {
            assert!(message.contains("locked"), "{message}");
            assert!(!message.contains(password) && !message.contains(".json"));
        }
    }
    assert_eq!(std::fs::read_to_string(&profile).unwrap(), text);
    assert!(!journal.exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn imported_nep2_wallet_signs_only_the_reviewed_transfer_and_relocks() {
    let dir = tempfile::tempdir().unwrap();
    let profile = dir.path().join("node.toml");
    let file = dir.path().join("new.json");
    std::fs::write(&profile, "[rpc]\nenabled = false\n").unwrap();
    let roots = build_admin_allowed_roots(&profile, None);
    let settings = Arc::new(ProtocolSettings::default());
    let password = "   new test wallet passphrase   ";
    let key = KeyPair::generate().unwrap();
    let origin = "only for this unit test";
    let encrypted = key.to_nep2(origin, settings.address_version).unwrap();
    let params = json!({"path":file,"password":password,"nep2":encrypted,"key_password":origin});
    let created = create_wallet_action(params.clone(), &settings, &roots).unwrap();
    let hash = key.get_script_hash();
    assert_eq!(created["accounts"][0]["script_hash"], hash.to_string());
    let persisted = std::fs::read_to_string(&file).unwrap();
    for secret in [password, origin, &key.to_wif(), &encrypted] {
        assert!(!created.to_string().contains(secret));
        assert!(!persisted.contains(secret));
    }
    assert!(create_wallet_action(params, &settings, &roots).is_err());
    assert_eq!(std::fs::read_to_string(&file).unwrap(), persisted);
    let validator: ConfigValidator = Arc::new(|text| {
        toml::from_str::<NodeConfig>(text)
            .map(|_| ())
            .map_err(|e| e.to_string())
    });
    let attach = |pass: &str| {
        attach_node_wallet_action(
            json!({"path":file,"password":pass}),
            &settings,
            &profile,
            &validator,
            &roots,
            &identity::Identity::default(),
        )
    };
    assert!(attach(password.trim()).is_err());
    assert!(
        !std::fs::read_to_string(&profile)
            .unwrap()
            .contains("unlock_wallet")
    );
    attach(password).unwrap();
    let params = json!({"path":file,"password":password,"purposes":["transaction"],"max_fee_units":3_000_000,
        "state_path":dir.path().join("signing.jsonl")});
    let configured = configure_signer_service_action(
        params,
        &settings,
        &profile,
        &validator,
        &roots,
        &identity::Identity::default(),
    )
    .unwrap();
    let text = std::fs::read_to_string(&profile).unwrap();
    assert!(!text.contains(password));
    assert_eq!(configured["max_fee_units"], "3000000");
    let config: NodeConfig = toml::from_str(&text).unwrap();
    let validate = |config: &NodeConfig| {
        let cli = NodeCli {
            web: true,
            admin_signing: true,
            admin_bind: "127.0.0.1".into(),
            config: Some(profile.clone()),
            admin_token: Some(Hex::encode(neo_primitives::random::random_array::<32>())),
            wallet_password: Some(password.to_string()),
            ..Default::default()
        };
        crate::admin::prepare_admin(&cli, config, None)
    };
    validate(&config).unwrap();
    for case in [
        "zero-fees",
        "extra-provider",
        "wrong-purpose",
        "wrong-account",
        "unprefixed-account",
        "uppercase-account",
        "wrong-key",
    ] {
        let mut invalid: NodeConfig = toml::from_str(&text).unwrap();
        let service = invalid.signer_service.as_mut().unwrap();
        match case {
            "zero-fees" => service.max_fee_units = 0,
            "extra-provider" => {
                let mut extra = service.providers[0].clone();
                extra.id = "other".into();
                extra.default = false;
                service.providers.push(extra);
            }
            "wrong-purpose" => service.providers[0].keys[0]
                .purposes
                .push(neo_keystore::signing::SignPurpose::Consensus),
            "wrong-account" => {
                service.providers[0].keys[0].account = UInt160::default().to_string();
            }
            "unprefixed-account" => {
                service.providers[0].keys[0].account =
                    hash.to_string().trim_start_matches("0x").to_owned();
            }
            "uppercase-account" => {
                service.providers[0].keys[0].account = hash.to_string().to_ascii_uppercase();
            }
            _ => {
                service.providers[0].keys[0].public_key_hex =
                    Hex::encode(KeyPair::generate().unwrap().compressed_public_key());
            }
        }
        assert!(validate(&invalid).is_err(), "accepted {case}");
    }
    assert!(identity::check_replacement(&config, &json!({})).is_err());
    let approval =
        json!({"replace_existing":true,"revision":"revision checked by read_for_change"});
    identity::check_replacement(&config, &approval).unwrap();
    let mut custom: NodeConfig = toml::from_str(&text).unwrap();
    custom.signer_service.as_mut().unwrap().providers[0].kind = SignerProviderKind::Remote;
    assert!(identity::check_replacement(&custom, &approval).is_err());
    let wallet =
        Arc::new(Nep6Wallet::open(file.to_str().unwrap(), password, settings.clone()).unwrap());
    let provider = Arc::new(NodeWalletProvider::new());
    provider.set_wallet(Some(wallet.clone()));
    let service = initialize_signer_service(
        config.signer_service.as_ref(),
        settings.network,
        Some(&provider),
        Some(ActiveSignerBackend {
            kind: SignerProviderKind::Nep6,
            security_level: SecurityLevel::Software,
            hardware_attested: false,
        }),
    )
    .unwrap()
    .unwrap();
    wallet.lock();
    let locked = || wallet.get_account(&hash).unwrap().get_key().is_none();
    assert!(locked());
    let system = NeoSystem::new(settings.as_ref().clone(), None, None).unwrap();
    let call = manual_signer(
        Arc::clone(&system),
        Some(Arc::clone(&provider)),
        Some(&service),
        3_000_000,
        None,
    );
    let (tx, input) = test_transfer(hash, &settings);
    assert!(call(SigningStage::Preview, &input, None).is_err());
    fund_test_wallet(&system, hash);
    let report = call(SigningStage::Preview, &input, None).unwrap();
    assert_eq!(report["amount"], "12345");
    assert_eq!(report["asset"], "GAS");
    assert_eq!(report["total_fees"], "3000000");
    assert!(locked());
    let capped = manual_signer(
        Arc::clone(&system),
        Some(provider),
        Some(&service),
        2_999_999,
        None,
    );
    assert!(capped(SigningStage::Preview, &input, None).is_err());
    for (field, bad) in [
        ("network", json!(settings.network.wrapping_add(1))),
        ("hash", json!("0x00")),
        ("items", json!({"x":{}})),
        ("extra", json!(true)),
    ] {
        let mut changed = input.clone();
        changed[field] = bad;
        assert!(
            call(SigningStage::Preview, &changed, None).is_err(),
            "accepted invalid {field}"
        );
    }
    let stage = SigningStage::approved(&report);
    let mut changed = report.clone();
    changed["contract_recipient"] = json!(!report["contract_recipient"].as_bool().unwrap());
    assert!(
        call(SigningStage::approved(&changed), &input, Some(password))
            .unwrap_err()
            .contains("transaction details or policy changed")
    );
    assert!(locked());
    assert!(call(stage, &input, Some("wrong")).is_err());
    assert!(locked());
    let signed = tokio::task::spawn_blocking(move || call(stage, &input, Some(password)))
        .await
        .unwrap()
        .unwrap();
    assert!(locked());
    assert_eq!(signed["relayed"], false);
    assert_eq!(signed["transaction"]["hash"], tx.hash().to_string());
    let item = &signed["context"]["items"][hash.to_string()];
    let signature = Base64::try_decode(item["parameters"][0]["value"].as_str().unwrap()).unwrap();
    let message = neo_protocol::get_sign_data_vec(&tx, settings.network).unwrap();
    assert!(key.verify(&message, &signature).unwrap());
    assert_eq!(system.mempool().lock().count(), 0);
    system.shutdown().await.unwrap();
}

#[test]
fn persistent_profile_storage_and_extra_backup_root_have_different_permissions() {
    let dir = tempfile::tempdir().unwrap();
    let app = dir.path().join("profile");
    let disk = dir.path().join("node-data");
    let export = dir.path().join("backups");
    for path in [&app, &disk, &export] {
        std::fs::create_dir(path).unwrap();
    }
    let mut cli = NodeCli {
        web: true,
        admin_bind: "127.0.0.1".into(),
        config: Some(app.join("node.toml")),
        admin_backup_root: Some(export.join("missing")),
        ..Default::default()
    };
    let mut cfg = NodeConfig::default();
    cfg.storage.path = Some(disk.to_string_lossy().into_owned());
    cfg.storage.backend = Some("mdbx".into());
    let prepare = |cli: &NodeCli, cfg: &NodeConfig| {
        crate::admin::prepare_admin(cli, cfg, cfg.storage.path.as_deref())
    };
    assert!(prepare(&cli, &cfg).is_err());
    cli.web = false;
    assert!(prepare(&cli, &cfg).unwrap().is_none());
    cli.web = true;
    cli.admin_backup_root = Some(export.clone());
    let allowed = |cfg: &NodeConfig| {
        let setup = prepare(&cli, cfg).unwrap().unwrap();
        ActionPaths::new(cli.config.as_deref().unwrap(), cfg, setup.backup_root)
    };
    let permits = |dir: &Path, roots: &[PathBuf]| {
        validate_admin_path(dir.join("new").to_str().unwrap(), "test", roots).is_ok()
    };
    let paths = allowed(&cfg);
    assert!(permits(&disk, &paths.general));
    assert!(!permits(&export, &paths.general));
    assert!(permits(&export, &paths.backups));
    cfg.storage.backend = Some("MeMoRy".into());
    let paths = allowed(&cfg);
    assert!(!permits(&disk, &paths.general));
    assert!(permits(&app, &paths.general));
    assert!(permits(&export, &paths.backups));
}
