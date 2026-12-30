use super::*;
use crate::account::{Contract, StandardWalletAccount, WalletAccount};
use crate::helper::Helper;
use crate::key_pair::KeyPair;
use crate::nep2::ScryptParameters;
use crate::wallet::{Wallet, WalletError, WalletFactory};
use neo_cryptography::Base64;
use neo_primitives::ContractParameterType;
use neo_protocol::ProtocolSettings;
use std::fs;
use std::sync::Arc;

fn settings() -> Arc<ProtocolSettings> {
    Arc::new(ProtocolSettings::default_settings())
}

#[test]
fn create_and_manage_accounts() {
    let wallet = Nep6Wallet::create(Some("test".into()), None, settings());
    assert_eq!(wallet.name(), "test");
    assert!(wallet.get_accounts().is_empty());

    let key = KeyPair::generate().unwrap();
    let account = wallet.create_account(key.private_key()).unwrap();
    let hash = account.script_hash();
    assert!(wallet.contains(&hash));
    assert_eq!(wallet.get_accounts().len(), 1);

    wallet.set_default_account(&hash).unwrap();
    assert_eq!(wallet.get_default_account().unwrap().script_hash(), hash);

    assert!(wallet.delete_account(&hash).unwrap());
    assert!(!wallet.contains(&hash));
}

#[test]
fn sign_with_stored_account() {
    let wallet = Nep6Wallet::create(None, None, settings());
    let key = KeyPair::generate().unwrap();
    let account = wallet.create_account(key.private_key()).unwrap();
    let sig = wallet.sign(b"message", &account.script_hash()).unwrap();
    assert_eq!(sig.len(), 64);
}

#[test]
fn save_and_open_round_trip() {
    let dir = std::env::temp_dir();
    let path = dir.join(format!("neo-wallets-nep6-{}.json", std::process::id()));
    let path_str = path.to_string_lossy().to_string();

    let wallet = Nep6Wallet::create(Some("rt".into()), Some(path_str.clone()), settings());
    assert!(wallet.unlock("pw").unwrap());
    let key = KeyPair::generate().unwrap();
    let nep2 = key.to_nep2("pw", settings().address_version).unwrap();
    let imported = wallet.import_nep2(&nep2, "pw").unwrap();
    let hash = imported.script_hash();
    wallet.save().unwrap();

    let reopened = Nep6Wallet::open(&path_str, "pw", settings()).unwrap();
    assert!(reopened.contains(&hash));
    assert_eq!(reopened.name(), "rt");
    assert_eq!(
        reopened.get_account(&hash).unwrap().export_wif().unwrap(),
        key.to_wif()
    );
    reopened.lock();
    assert!(reopened.get_account(&hash).unwrap().export_wif().is_err());
    assert!(Nep6Wallet::open(&path_str, "wrong", settings()).is_err());

    let _ = fs::remove_file(&path);
}

/// The `scrypt` object of the wallet file is honoured: keys are decrypted and
/// re-encrypted with it, not with the NEP-2 default.
#[test]
fn the_wallet_file_scrypt_parameters_are_used() {
    let path = std::env::temp_dir().join(format!(
        "neo-wallets-nep6-scrypt-{}.json",
        std::process::id()
    ));
    let path_str = path.to_string_lossy().to_string();
    let version = settings().address_version;
    let custom = ScryptParameters {
        n: 4096,
        r: 8,
        p: 8,
    };

    let key = KeyPair::generate().unwrap();
    let nep2 = key.to_nep2_with_params("pw", version, &custom).unwrap();
    assert!(KeyPair::from_nep2_string(&nep2, "pw", version).is_err());

    // A NEP-6 wallet written by another client with its own scrypt settings.
    let document = serde_json::json!({
        "name": "scrypt",
        "version": "1.0",
        "scrypt": { "n": custom.n, "r": custom.r, "p": custom.p },
        "accounts": [{
            "address": Helper::to_address(&key.get_script_hash(), version),
            "label": null,
            "isDefault": false,
            "lock": false,
            "key": nep2,
            "contract": null,
            "extra": null
        }],
        "extra": null
    });
    fs::write(&path, serde_json::to_vec(&document).unwrap()).unwrap();

    assert!(Nep6Wallet::open(&path_str, "wrong", settings()).is_err());
    let wallet = Nep6Wallet::open(&path_str, "pw", settings()).unwrap();
    assert_eq!(wallet.scrypt, custom);
    let handle = wallet.get_account(&key.get_script_hash()).unwrap();
    assert_eq!(handle.export_wif().unwrap(), key.to_wif());
    assert!(wallet.verify_password("pw").unwrap());
    assert!(!wallet.verify_password("wrong").unwrap());

    // Re-encryption keeps the wallet's parameters.
    assert!(wallet.change_password("pw", "new").unwrap());
    let reencrypted = handle.export_nep2("new").unwrap();
    assert!(KeyPair::from_nep2_string(&reencrypted, "new", version).is_err());
    assert!(KeyPair::from_nep2_string_with_params(&reencrypted, "new", version, &custom).is_ok());

    wallet.save().unwrap();
    let reopened = Nep6Wallet::open(&path_str, "new", settings()).unwrap();
    assert_eq!(
        reopened
            .get_account(&key.get_script_hash())
            .unwrap()
            .export_wif()
            .unwrap(),
        key.to_wif()
    );

    let _ = fs::remove_file(&path);
}

/// C-5: handles issued before `lock` must lose their secret access.
#[test]
fn lock_revokes_previously_issued_account_handles() {
    let wallet = Nep6Wallet::create(None, None, settings());
    let key = KeyPair::generate().unwrap();
    let handle = wallet.create_account(key.private_key()).unwrap();
    let hash = handle.script_hash();
    assert_eq!(handle.export_wif().unwrap(), key.to_wif());
    assert_eq!(wallet.sign(b"message", &hash).unwrap().len(), 64);

    wallet.lock();

    // Every secret-revealing path fails closed on the handle obtained before
    // the wallet was locked...
    assert!(matches!(
        handle.export_wif(),
        Err(WalletError::WalletLocked)
    ));
    assert!(matches!(
        handle.create_witness(b"message"),
        Err(WalletError::WalletLocked)
    ));
    assert!(handle.get_key().is_none());
    assert!(handle.is_locked());
    // ...and on the wallet itself.
    assert!(matches!(
        wallet.sign(b"message", &hash),
        Err(WalletError::WalletLocked)
    ));
    // The account still knows it owns key material; it just cannot use it.
    assert!(handle.has_key());
}

/// C-6: a raw-key account must be encrypted before it is persisted so that a
/// save/load round trip keeps its key material.
#[test]
fn save_encrypts_raw_keys_before_persisting() {
    let path =
        std::env::temp_dir().join(format!("neo-wallets-nep6-raw-{}.json", std::process::id()));
    let path_str = path.to_string_lossy().to_string();

    let wallet = Nep6Wallet::create(Some("raw".into()), Some(path_str.clone()), settings());
    let key = KeyPair::generate().unwrap();
    let account = wallet.create_account(key.private_key()).unwrap();
    let hash = account.script_hash();

    // Without a password the wallet refuses to write (and writes nothing)
    // instead of silently turning the account into a watch-only entry.
    assert!(matches!(wallet.save(), Err(WalletError::MissingPassword)));
    assert!(!path.exists());

    assert!(wallet.unlock("pw").unwrap());
    wallet.save().unwrap();

    let reopened = Nep6Wallet::open(&path_str, "pw", settings()).unwrap();
    let reloaded = reopened
        .get_account(&hash)
        .expect("account survives reload");
    assert!(reloaded.has_key());
    assert_eq!(reloaded.export_wif().unwrap(), key.to_wif());
    assert!(Nep6Wallet::open(&path_str, "wrong", settings()).is_err());

    let _ = fs::remove_file(&path);
}

/// C-6: `export` encrypts raw keys with the password it is given.
#[test]
fn export_encrypts_raw_keys_with_the_supplied_password() {
    let path = std::env::temp_dir().join(format!(
        "neo-wallets-nep6-export-{}.json",
        std::process::id()
    ));
    let path_str = path.to_string_lossy().to_string();

    let wallet = Nep6Wallet::create(None, None, settings());
    let key = KeyPair::generate().unwrap();
    let account = wallet.create_account(key.private_key()).unwrap();
    let hash = account.script_hash();

    // No stored password and none supplied: refuse rather than drop the key.
    assert!(matches!(
        wallet.export(&path_str, ""),
        Err(WalletError::MissingPassword)
    ));
    assert!(!path.exists());

    wallet.export(&path_str, "pw").unwrap();
    let reopened = Nep6Wallet::open(&path_str, "pw", settings()).unwrap();
    assert_eq!(
        reopened.get_account(&hash).unwrap().export_wif().unwrap(),
        key.to_wif()
    );

    let _ = fs::remove_file(&path);
}

#[test]
fn change_password_reencrypts_and_keeps_wallet_openable() {
    let path = std::env::temp_dir().join(format!(
        "neo-wallets-nep6-change-pw-{}.json",
        std::process::id()
    ));
    let path_str = path.to_string_lossy().to_string();

    let wallet = Nep6Wallet::create(Some("cp".into()), Some(path_str.clone()), settings());
    assert!(wallet.unlock("old").unwrap());
    let key = KeyPair::generate().unwrap();
    let nep2 = key.to_nep2("old", settings().address_version).unwrap();
    let handle = wallet.import_nep2(&nep2, "old").unwrap();
    let hash = handle.script_hash();
    wallet.save().unwrap();

    assert!(wallet.change_password("old", "new").unwrap());
    wallet.save().unwrap();

    assert!(Nep6Wallet::open(&path_str, "old", settings()).is_err());
    let reopened = Nep6Wallet::open(&path_str, "new", settings()).unwrap();
    assert_eq!(
        reopened.get_account(&hash).unwrap().export_wif().unwrap(),
        key.to_wif()
    );

    let _ = fs::remove_file(&path);
}

#[test]
fn factory_handles_json_paths() {
    let factory = Nep6WalletFactory;
    assert!(factory.handle("wallet.json"));
    assert!(factory.handle("WALLET.JSON"));
    assert!(!factory.handle("wallet.db3"));
}

/// A document parsed without a password keeps its keys as NEP-2 payloads
/// until it is unlocked; `to_json` writes them back unchanged.
#[test]
fn json_round_trip_stays_locked_until_unlocked() {
    let version = settings().address_version;
    let key = KeyPair::generate().unwrap();
    let nep2 = key.to_nep2("pw", version).unwrap();
    // Written by another client: no wallet name, explicit `lock: false` per NEP-6 v3.11.6 (#4878).
    let json = serde_json::json!({
        "name": null,
        "version": "1.0",
        "scrypt": { "n": 16384, "r": 8, "p": 8 },
        "accounts": [{
            "address": Helper::to_address(&key.get_script_hash(), version),
            "isDefault": true,
            "lock": false,
            "key": nep2,
        }],
        "extra": { "source": "test" }
    })
    .to_string();

    let wallet = Nep6Wallet::from_json(&json, settings()).unwrap();
    assert!(wallet.path().is_none());
    let handle = wallet.get_account(&key.get_script_hash()).unwrap();
    assert!(handle.is_default());
    // Locked: the key is not decrypted, so neither WIF nor password-bound NEP-2
    // re-encryption can proceed, while `to_json` still preserves the stored NEP-2 payload.
    assert!(handle.get_key().is_none());
    assert!(matches!(
        handle.export_wif(),
        Err(WalletError::WalletLocked)
    ));
    assert!(matches!(
        handle.export_nep2("unused"),
        Err(WalletError::WalletLocked)
    ));
    // The document is written back as it was read.
    let document: Nep6WalletFile = serde_json::from_str(&wallet.to_json("").unwrap()).unwrap();
    assert!(!document.accounts[0].lock);
    assert_eq!(document.accounts[0].key.as_deref(), Some(nep2.as_str()));
    assert_eq!(
        document.extra,
        Some(serde_json::json!({ "source": "test" }))
    );

    assert!(!wallet.unlock("wrong").unwrap());
    assert!(wallet.unlock("pw").unwrap());
    assert_eq!(handle.export_wif().unwrap(), key.to_wif());
    // Unlocked: export_nep2 encrypts with the caller-supplied password (not stale ciphertext).
    let re_encrypted = handle.export_nep2("backup-pw").unwrap();
    assert_eq!(
        KeyPair::from_nep2_string(&re_encrypted, "backup-pw", version)
            .unwrap()
            .private_key(),
        key.private_key()
    );
    assert!(KeyPair::from_nep2_string(&re_encrypted, "pw", version).is_err());
    // The password used to unlock is kept for later writes.
    wallet.lock();
    let reopened = Nep6Wallet::from_json(&wallet.to_json("").unwrap(), settings()).unwrap();
    assert!(reopened.verify_password("pw").unwrap());
}

/// Neo v3.11.6 (`NEP6Account.FromJson`, PR #4878): `lock` is a required boolean field.
#[test]
fn a_document_without_lock_is_rejected() {
    let key = KeyPair::generate().unwrap();
    let result: Result<Nep6AccountFile, _> = serde_json::from_value(serde_json::json!({
        "address": Helper::to_address(&key.get_script_hash(), settings().address_version),
        "isDefault": false
    }));
    assert!(result.is_err(), "missing `lock` field must be rejected");

    let unlocked = Nep6Wallet::create(None, None, settings());
    let nep2 = key.to_nep2("pw", settings().address_version).unwrap();
    assert!(matches!(
        unlocked.import_nep2(&nep2, "pw"),
        Err(WalletError::WalletLocked)
    ));
}

#[test]
fn file_lock_flag_is_independent_of_the_wallet_session() {
    use neo_primitives::UInt160;

    let regular = UInt160::from([1; 20]);
    let locked = UInt160::from([2; 20]);
    let version = settings().address_version;
    let document = serde_json::json!({
        "version": "1.0",
        "scrypt": { "n": 16384, "r": 8, "p": 8 },
        "accounts": [
            {"address": Helper::to_address(&regular, version), "isDefault":true, "lock":false},
            {"address": Helper::to_address(&locked, version), "isDefault":false, "lock":true}
        ]
    });
    let wallet = Nep6Wallet::from_json(&document.to_string(), settings()).unwrap();
    assert!(wallet.get_account(&regular).unwrap().is_locked());
    assert_eq!(wallet.is_account_locked_in_file(&regular), Some(false));
    assert_eq!(wallet.is_account_locked_in_file(&locked), Some(true));
    assert_eq!(wallet.is_account_locked_in_file(&UInt160::zero()), None);
}

/// An account with `lock: true` keeps its key locked when the wallet is
/// unlocked, and the flag is written back.
#[test]
fn an_account_locked_in_its_file_stays_locked_after_unlock() {
    let version = settings().address_version;
    let key = KeyPair::generate().unwrap();
    let nep2 = key.to_nep2("pw", version).unwrap();
    let json = serde_json::json!({
        "name": "locked",
        "version": "1.0",
        "scrypt": { "n": 16384, "r": 8, "p": 8 },
        "accounts": [{
            "address": Helper::to_address(&key.get_script_hash(), version),
            "isDefault": false,
            "lock": true,
            "key": nep2,
        }]
    })
    .to_string();

    // The password is still checked against the locked account.
    assert!(
        !Nep6Wallet::from_json(&json, settings())
            .unwrap()
            .unlock("wrong")
            .unwrap()
    );
    let wallet = Nep6Wallet::from_json(&json, settings()).unwrap();
    assert!(wallet.unlock("pw").unwrap());
    let handle = wallet.get_account(&key.get_script_hash()).unwrap();
    assert!(handle.has_key());
    assert!(handle.is_locked());
    assert!(handle.get_key().is_none());
    assert!(matches!(
        handle.export_wif(),
        Err(WalletError::AccountLocked)
    ));
    assert!(matches!(
        wallet.sign(b"message", &key.get_script_hash()),
        Err(WalletError::AccountLocked)
    ));
    // Unlocked and written back: the flag survives.
    let document: Nep6WalletFile = serde_json::from_str(&wallet.to_json("").unwrap()).unwrap();
    assert!(document.accounts[0].lock);
    assert_eq!(document.accounts[0].key.as_deref(), Some(nep2.as_str()));
}

/// A parameter type that is not a NEP-6 name is a corrupt document; turning
/// it into `Any` would silently change the contract's signature.
#[test]
fn an_unknown_contract_parameter_type_is_rejected() {
    let contract: Nep6ContractFile = serde_json::from_value(serde_json::json!({
        "script": Base64::encode(vec![0x21; 22]),
        "parameters": [{ "name": "signature", "type": "Signatre" }],
        "deployed": false
    }))
    .unwrap();
    let error = contract.to_contract().unwrap_err().to_string();
    assert!(error.contains("Signatre"), "{error}");

    // Every type the wallet writes reads back as the same contract.
    for parameter_list in [
        vec![],
        vec![ContractParameterType::Signature],
        vec![
            ContractParameterType::Boolean,
            ContractParameterType::Integer,
            ContractParameterType::Hash160,
            ContractParameterType::Hash256,
            ContractParameterType::ByteArray,
            ContractParameterType::PublicKey,
            ContractParameterType::String,
            ContractParameterType::Array,
            ContractParameterType::Map,
            ContractParameterType::InteropInterface,
            ContractParameterType::Any,
            ContractParameterType::Void,
        ],
    ] {
        let contract = Contract::create(parameter_list.clone(), vec![0x21]);
        let rebuilt = Nep6ContractFile::from_contract(&contract)
            .to_contract()
            .unwrap();
        assert_eq!(rebuilt.script, contract.script);
        assert_eq!(
            rebuilt.parameter_list, contract.parameter_list,
            "{parameter_list:?}"
        );
    }
}

/// A wallet file holds attackable key material: it must never be readable
/// beyond the owner, not even when it replaced a wider-mode file.
#[cfg(unix)]
#[test]
fn wallet_files_are_owner_only() {
    use std::os::unix::fs::PermissionsExt;
    let path =
        std::env::temp_dir().join(format!("neo-wallets-nep6-mode-{}.json", std::process::id()));
    let path_str = path.to_string_lossy().to_string();
    let mode = || {
        fs::metadata(&path)
            .expect("wallet file")
            .permissions()
            .mode()
            & 0o777
    };

    let wallet = Nep6Wallet::create(Some("mode".into()), Some(path_str.clone()), settings());
    let key = KeyPair::generate().unwrap();
    wallet.create_account(key.private_key()).unwrap();
    wallet.unlock("pw").unwrap();
    wallet.save().unwrap();
    assert_eq!(mode(), 0o600, "a fresh wallet must be owner-only");

    // A file left world-readable by an older release is narrowed on
    // the next save.
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    wallet.save().unwrap();
    assert_eq!(mode(), 0o600, "save must narrow an existing wallet");

    let _ = fs::remove_file(&path);
}

#[test]
fn nep6_contract_uses_base64_and_version_1_0() {
    let version = settings().address_version;
    let key = KeyPair::generate().unwrap();
    let script = Base64::decode("DCEDhEhWuuSSNuCc7nLsxQhI8nFlt+UfY3oP0/UkYmdH7G5BVuezJw==")
        .expect("valid base64 signature script");
    let contract = Contract::create(vec![ContractParameterType::Signature], script);
    let address = Helper::to_address(&contract.script_hash(), version);
    let nep2 = key.to_nep2("pw", version).unwrap();

    let doc = serde_json::json!({
        "name": "std-nep6",
        "version": "1.0",
        "scrypt": { "n": 16384, "r": 8, "p": 8 },
        "accounts": [{
            "address": address,
            "isDefault": true,
            "lock": false,
            "key": nep2,
            "contract": {
                "script": Base64::encode(&contract.script),
                "parameters": [{ "name": "signature", "type": "Signature" }],
                "deployed": false
            }
        }]
    })
    .to_string();

    let wallet = Nep6Wallet::from_json(&doc, settings()).unwrap();
    let written: Nep6WalletFile = serde_json::from_str(&wallet.to_json("").unwrap()).unwrap();
    assert_eq!(written.version, "1.0");
    assert_eq!(
        written.accounts[0].contract.as_ref().unwrap().script,
        Base64::encode(&contract.script)
    );
}

#[test]
fn nep6_rejects_bad_version_duplicate_account_and_mismatched_contract() {
    let version = settings().address_version;
    let key1 = KeyPair::generate().unwrap();
    let key2 = KeyPair::generate().unwrap();
    let addr1 = Helper::to_address(&key1.get_script_hash(), version);

    let bad_version = serde_json::json!({
        "name": "bad",
        "version": "2.0",
        "scrypt": { "n": 16384, "r": 8, "p": 8 },
        "accounts": []
    })
    .to_string();
    assert!(Nep6Wallet::from_json(&bad_version, settings()).is_err());

    let duplicate = serde_json::json!({
        "name": "dup",
        "version": "1.0",
        "scrypt": { "n": 16384, "r": 8, "p": 8 },
        "accounts": [
            { "address": addr1, "isDefault": false },
            { "address": addr1, "isDefault": false }
        ]
    })
    .to_string();
    assert!(Nep6Wallet::from_json(&duplicate, settings()).is_err());

    let other_contract = Contract::create_signature_contract(key2.get_public_key_point().unwrap());
    let mismatched = serde_json::json!({
        "name": "mismatch",
        "version": "1.0",
        "scrypt": { "n": 16384, "r": 8, "p": 8 },
        "accounts": [{
            "address": addr1,
            "isDefault": false,
            "contract": {
                "script": Base64::encode(&other_contract.script),
                "parameters": [{ "name": "signature", "type": "Signature" }],
                "deployed": false
            }
        }]
    })
    .to_string();
    assert!(Nep6Wallet::from_json(&mismatched, settings()).is_err());
}

#[test]
fn change_password_and_import_nep2_preserve_locks_and_passphrase_consistency() {
    let version = settings().address_version;
    let locked_key = KeyPair::generate().unwrap();
    let unlocked_key = KeyPair::generate().unwrap();
    let imported_key = KeyPair::generate().unwrap();
    let scrypt = ScryptParameters::default_nep6();

    let json = serde_json::json!({
        "name": "locks",
        "version": "1.0",
        "scrypt": { "n": scrypt.n, "r": scrypt.r, "p": scrypt.p },
        "accounts": [
            {
                "address": Helper::to_address(&locked_key.get_script_hash(), version),
                "isDefault": false,
                "lock": true,
                "key": locked_key.to_nep2("pw1", version).unwrap()
            },
            {
                "address": Helper::to_address(&unlocked_key.get_script_hash(), version),
                "isDefault": true,
                "lock": false,
                "key": unlocked_key.to_nep2("pw1", version).unwrap()
            }
        ]
    })
    .to_string();

    let wallet = Nep6Wallet::from_json(&json, settings()).unwrap();
    assert!(wallet.unlock("pw1").unwrap());
    assert!(wallet.change_password("pw1", "pw2").unwrap());
    // The file-locked account must remain locked after change_password.
    let locked_handle = wallet.get_account(&locked_key.get_script_hash()).unwrap();
    assert!(locked_handle.is_locked());
    assert!(matches!(
        locked_handle.export_wif(),
        Err(WalletError::AccountLocked)
    ));
    assert!(matches!(
        locked_handle.create_witness(b"msg"),
        Err(WalletError::AccountLocked)
    ));
    assert!(matches!(
        wallet.sign(b"msg", &locked_key.get_script_hash()),
        Err(WalletError::AccountLocked)
    ));

    // Importing a NEP-2 encrypted under another passphrase re-encrypts it
    // to the wallet's active password ("pw2").
    let other_nep2 = imported_key.to_nep2("other-pw", version).unwrap();
    wallet.import_nep2(&other_nep2, "other-pw").unwrap();
    let reopened = Nep6Wallet::from_json(&wallet.to_json("").unwrap(), settings()).unwrap();
    assert!(reopened.unlock("pw2").unwrap());
    assert!(reopened.contains(&imported_key.get_script_hash()));
}

#[test]
fn created_wallet_encrypts_new_accounts_and_enforces_password_and_lock() {
    let path = std::env::temp_dir().join(format!(
        "neo-wallets-nep6-auth-enforce-{}.json",
        std::process::id()
    ));
    let path_str = path.to_string_lossy().to_string();
    let boxed = Nep6WalletFactory
        .create_wallet("auth", &path_str, "pw", &settings())
        .expect("create wallet");

    let key1 = KeyPair::generate().unwrap();
    let key2 = KeyPair::generate().unwrap();
    let acc1 = boxed.create_account(key1.private_key()).unwrap();
    let acc2 = boxed.import_wif(&key2.to_wif()).unwrap();

    assert!(!boxed.verify_password("wrong").unwrap());
    assert!(boxed.verify_password("pw").unwrap());
    assert!(matches!(
        boxed.change_password("wrong", "new"),
        Err(WalletError::InvalidPassword)
    ));

    boxed.lock();
    assert!(acc1.is_locked());
    assert!(acc2.is_locked());
    assert!(matches!(acc1.export_wif(), Err(WalletError::WalletLocked)));
    assert!(!boxed.unlock("wrong").unwrap());
    assert!(acc1.is_locked());
    assert!(boxed.unlock("pw").unwrap());
    assert!(!acc1.is_locked());
    assert_eq!(acc1.export_wif().unwrap(), key1.to_wif());
    assert_eq!(acc2.export_wif().unwrap(), key2.to_wif());

    let _ = fs::remove_file(&path);
}

#[test]
fn export_and_to_json_reject_wrong_password_for_existing_nep2_accounts() {
    let path = std::env::temp_dir().join(format!(
        "neo-wallets-nep6-export-consistency-{}.json",
        std::process::id()
    ));
    let path_str = path.to_string_lossy().to_string();
    let export_path = std::env::temp_dir().join(format!(
        "neo-wallets-nep6-export-out-{}.json",
        std::process::id()
    ));
    let export_str = export_path.to_string_lossy().to_string();

    let wallet = Nep6Wallet::create(
        Some("export-test".to_string()),
        Some(path_str.clone()),
        settings(),
    );
    wallet.unlock("pw1").unwrap();
    let key1 = KeyPair::generate().unwrap();
    wallet.import_wif(&key1.to_wif()).unwrap();
    wallet.save().unwrap();

    // Reload with password and also add an unlocked transient WIF account so we exercise
    // mixed existing-NEP2 + transient-WIF wallets under both unlocked and locked states.
    let reloaded = Nep6Wallet::from_file(&path_str, "pw1", settings()).unwrap();
    let key2 = KeyPair::generate().unwrap();
    reloaded.import_wif(&key2.to_wif()).unwrap();

    assert!(matches!(
        reloaded.to_json("wrong-pw"),
        Err(WalletError::InvalidPassword)
    ));
    assert!(matches!(
        reloaded.export(&export_str, "wrong-pw"),
        Err(WalletError::InvalidPassword)
    ));
    assert!(!export_path.exists());

    // Locking clears transient stored password; wrong password must still be rejected.
    reloaded.lock();
    let locked_only = Nep6Wallet::from_file(&path_str, "pw1", settings()).unwrap();
    locked_only.lock();
    assert!(matches!(
        locked_only.to_json("wrong-pw"),
        Err(WalletError::InvalidPassword)
    ));
    assert!(matches!(
        locked_only.export(&export_str, "wrong-pw"),
        Err(WalletError::InvalidPassword)
    ));

    // Matching password succeeds and produces a wallet openable with the same passphrase.
    reloaded.unlock("pw1").unwrap();
    reloaded.export(&export_str, "pw1").unwrap();
    let opened_export = Nep6Wallet::from_file(&export_str, "pw1", settings()).unwrap();
    assert!(opened_export.contains(&key1.get_script_hash()));
    assert!(opened_export.contains(&key2.get_script_hash()));

    let _ = fs::remove_file(&path);
    let _ = fs::remove_file(&export_path);
}

#[test]
fn get_default_account_falls_back_to_first_and_insert_preserves_metadata() {
    let wallet = Nep6Wallet::create(Some("defaults-and-metadata".to_string()), None, settings());
    let key1 = KeyPair::from_private_key(&[0x41; 32]).unwrap();
    let key2 = KeyPair::from_private_key(&[0x42; 32]).unwrap();

    let watch = wallet
        .create_account_watch_only(key1.get_script_hash())
        .unwrap();
    let _second = wallet
        .create_account_watch_only(key2.get_script_hash())
        .unwrap();

    // Neither account has `is_default == true`: `get_default_account` must fall back
    // to the first entry instead of returning `None`.
    let fallback = wallet
        .get_default_account()
        .expect("default account should fall back to first entry");
    assert!(wallet.contains(&fallback.script_hash()));

    // Attach metadata on `watch` (`label`, `is_default`, `lock`, `extra`, `contract`)
    // via direct Nep6Account overwrite, then re-insert via `create_account` (private key)
    // or `create_account_watch_only` (no contract) and verify metadata is preserved.
    let mut enriched = Nep6Account::new(
        StandardWalletAccount::new_watch_only(
            key1.get_script_hash(),
            Some(Contract::create_signature_contract(
                key1.get_public_key_point().unwrap(),
            )),
            settings(),
        ),
        Some(serde_json::json!({ "role": "treasury" })),
    );
    enriched.set_label(Some("PrimaryLabel".to_string()));
    enriched.set_is_default(true);
    enriched.lock = true;
    wallet
        .accounts
        .write()
        .insert(key1.get_script_hash(), enriched);

    assert_eq!(
        wallet.get_default_account().unwrap().script_hash(),
        watch.script_hash()
    );

    let reinserted = wallet
        .create_account_watch_only(key1.get_script_hash())
        .unwrap();
    assert_eq!(reinserted.label(), Some("PrimaryLabel"));
    assert!(reinserted.is_default());
    assert!(reinserted.is_locked());
    assert!(reinserted.contract().is_some());
    let accounts = wallet.accounts.read();
    assert_eq!(
        accounts.get(&key1.get_script_hash()).unwrap().extra,
        Some(serde_json::json!({ "role": "treasury" }))
    );
}

#[test]
fn nep6_delete_and_replace_revoke_old_handles() {
    let wallet = Nep6Wallet::create(Some("rev".into()), None, settings());
    assert!(wallet.unlock("pw").unwrap());
    let k1 = KeyPair::generate().unwrap();
    let h1 = k1.get_script_hash();
    let old = wallet.create_account(k1.private_key()).unwrap();
    assert!(!old.is_locked());
    assert!(old.get_key().is_some());

    // Delete revokes handle even across lock/unlock cycle.
    assert!(wallet.delete_account(&h1).unwrap());
    assert!(old.is_locked());
    assert!(!old.has_key());
    assert!(old.get_key().is_none());
    assert!(old.export_wif().is_err());
    assert!(old.export_nep2("x").is_err());
    assert!(old.create_witness(b"msg").is_err());
    wallet.lock();
    assert!(wallet.unlock("pw").unwrap());
    assert!(old.is_locked());
    assert!(old.get_key().is_none());
    assert!(old.create_witness(b"msg").is_err());

    // Replace via watch-only or re-import revokes prior handle.
    let old2 = wallet.create_account(k1.private_key()).unwrap();
    assert!(old2.get_key().is_some());
    let _watch = wallet.create_account_watch_only(h1).unwrap();
    assert!(old2.is_locked());
    assert!(old2.get_key().is_none());
    assert!(old2.create_witness(b"msg").is_err());
}

#[test]
fn nep6_locked_wallet_rejects_keyed_create_and_import_wif() {
    let wallet = Nep6Wallet::create(Some("locked".into()), None, settings());
    assert!(wallet.unlock("pw").unwrap());
    let k1 = KeyPair::generate().unwrap();
    let k2 = KeyPair::generate().unwrap();
    let a1 = wallet.create_account(k1.private_key()).unwrap();
    let h1 = a1.script_hash();
    let orig_nep2 = wallet.accounts.read().get(&h1).unwrap().inner.nep2_key();
    assert!(orig_nep2.is_some());

    wallet.lock();
    assert!(matches!(
        wallet.create_account(k2.private_key()),
        Err(WalletError::WalletLocked)
    ));
    assert!(matches!(
        wallet.import_wif(&k2.to_wif()),
        Err(WalletError::WalletLocked)
    ));
    let c1 = Contract::create_signature_contract(k1.get_public_key_point().unwrap());
    assert!(matches!(
        wallet.create_account_with_contract(c1, Some(k1.clone())),
        Err(WalletError::WalletLocked)
    ));
    assert!(matches!(
        wallet.create_account(k1.private_key()),
        Err(WalletError::WalletLocked)
    ));
    assert_eq!(
        wallet.accounts.read().get(&h1).unwrap().inner.nep2_key(),
        orig_nep2
    );
    assert!(wallet.get_account(&k2.get_script_hash()).is_none());
}

#[test]
fn create_wallet_and_migrate_refuse_existing_target() {
    let dir = tempfile::tempdir().unwrap();
    let existing = dir.path().join("existing.json");
    std::fs::write(&existing, b"keep-me").unwrap();
    let existing_str = existing.to_str().unwrap();

    let err = Nep6WalletFactory
        .create_wallet("new", existing_str, "pw", &settings())
        .err()
        .expect("must not overwrite existing wallet");
    assert!(err.contains("already exists"), "got {err}");
    assert_eq!(std::fs::read(&existing).unwrap(), b"keep-me");

    let src = dir.path().join("src.json");
    let src_wallet = Nep6WalletFactory
        .create_wallet("src", src.to_str().unwrap(), "pw", &settings())
        .unwrap();
    src_wallet.save().unwrap();
    let mut manager = crate::wallet::WalletManager::new();
    manager.register_factory(Box::new(Nep6WalletFactory));
    let err = manager
        .migrate_wallet(src.to_str().unwrap(), existing_str, "pw", &settings())
        .err()
        .expect("migrate must not overwrite existing destination");
    assert!(err.to_string().contains("already exists"), "got {err}");
    assert_eq!(std::fs::read(&existing).unwrap(), b"keep-me");
}

#[test]
fn custom_contract_keyed_account_unlocks_and_reopens() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("custom.json");
    let path_str = path.to_str().unwrap();
    let cfg = settings();

    let wallet = Nep6WalletFactory
        .create_wallet("custom", path_str, "pw", &cfg)
        .unwrap();
    let std_acc = wallet.create_account(&[0x11u8; 32]).unwrap();
    let std_hash = std_acc.script_hash();

    let kp = KeyPair::from_private_key(&[0x71u8; 32]).unwrap();
    let contract = Contract::create(vec![ContractParameterType::Signature], vec![0x11, 0x40]);
    let custom_hash = contract.script_hash();
    wallet
        .create_account_with_contract(contract, Some(kp))
        .unwrap();
    wallet.save().unwrap();

    wallet.lock();
    assert!(wallet.unlock("pw").unwrap());
    assert!(wallet.sign(b"m1", &std_hash).is_ok());
    assert!(wallet.sign(b"m2", &custom_hash).is_ok());
    drop(wallet);

    let reopened = Nep6Wallet::open(path_str, "pw", cfg).unwrap();
    // Freshly reopened account is locked at the account level until unlocked directly.
    let mut custom_acc = reopened
        .accounts
        .read()
        .get(&custom_hash)
        .cloned()
        .expect("custom account");
    custom_acc
        .inner
        .set_unlock_state(Arc::new(crate::account::UnlockState::new(true)));
    custom_acc.inner.lock();
    assert!(custom_acc.is_locked());
    assert!(custom_acc.unlock("pw").unwrap());
    assert!(!custom_acc.is_locked());
    assert!(reopened.verify_password("pw").unwrap());
    assert!(reopened.sign(b"m3", &std_hash).is_ok());
    assert!(reopened.sign(b"m4", &custom_hash).is_ok());
    assert!(reopened.change_password("pw", "pw2").unwrap());
    reopened.lock();
    assert!(reopened.unlock("pw2").unwrap());
    assert!(reopened.sign(b"m5", &custom_hash).is_ok());
}

#[test]
fn nep6_round_trip_preserves_deployed_and_parameter_names() {
    let cfg = settings();
    let key = KeyPair::from_private_key(&[0x42u8; 32]).unwrap();
    let script = key.get_verification_script();
    let address = Helper::to_address(&key.get_script_hash(), cfg.address_version);
    let nep2 = key
        .to_nep2_with_params(
            "pw",
            cfg.address_version,
            &ScryptParameters {
                n: 16384,
                r: 8,
                p: 8,
            },
        )
        .unwrap();
    let json = serde_json::json!({
        "name": "meta",
        "version": "1.0",
        "scrypt": { "n": 16384, "r": 8, "p": 8 },
        "accounts": [{
            "address": address,
            "isDefault": true,
            "lock": false,
            "key": nep2,
            "contract": {
                "script": Base64::encode(&script),
                "parameters": [{ "name": "ownerSig", "type": "Signature" }],
                "deployed": true
            }
        }]
    })
    .to_string();

    let wallet = Nep6Wallet::from_json(&json, Arc::clone(&cfg)).unwrap();
    let saved = wallet.to_json("").unwrap();
    let doc: Nep6WalletFile = serde_json::from_str(&saved).unwrap();
    let contract = doc.accounts[0].contract.as_ref().unwrap();
    assert!(contract.deployed);
    assert_eq!(contract.parameters[0].name, "ownerSig");

    // Adding a watch-only entry over the same script hash keeps contract metadata.
    let _ = wallet
        .create_account_watch_only(key.get_script_hash())
        .unwrap();
    let doc2: Nep6WalletFile = serde_json::from_str(&wallet.to_json("").unwrap()).unwrap();
    let contract2 = doc2.accounts[0].contract.as_ref().unwrap();
    assert!(contract2.deployed);
    assert_eq!(contract2.parameters[0].name, "ownerSig");

    // Re-importing the key must preserve custom parameter_names and deployed flag.
    wallet.unlock("pw").unwrap();
    let _ = wallet.import_wif(&key.to_wif()).unwrap();
    let doc3: Nep6WalletFile = serde_json::from_str(&wallet.to_json("").unwrap()).unwrap();
    let contract3 = doc3.accounts[0].contract.as_ref().unwrap();
    assert!(contract3.deployed);
    assert_eq!(contract3.parameters[0].name, "ownerSig");
}

#[test]
fn lock_during_unlock_leaves_wallet_locked() {
    let scrypt = ScryptParameters { n: 256, r: 8, p: 1 };
    let key = KeyPair::generate().unwrap();
    let cfg = settings();
    let nep2 = key
        .to_nep2_with_params("pw", cfg.address_version, &scrypt)
        .unwrap();
    let script = Helper::signature_redeem_script(&key.compressed_public_key());
    let json = serde_json::json!({
        "name": "race",
        "version": "1.0",
        "scrypt": { "n": scrypt.n, "r": scrypt.r, "p": scrypt.p },
        "accounts": [{
            "address": Helper::to_address(&key.get_script_hash(), cfg.address_version),
            "label": null,
            "isDefault": true,
            "lock": false,
            "key": nep2,
            "contract": {
                "script": Base64::encode(&script),
                "parameters": [{ "name": "sig", "type": "Signature" }],
                "deployed": false
            }
        }]
    })
    .to_string();
    let wallet = Arc::new(Nep6Wallet::from_json(&json, cfg).unwrap());
    let start = Arc::new(std::sync::Barrier::new(2));
    let done = Arc::new(std::sync::Barrier::new(2));
    let w1 = Arc::clone(&wallet);
    let s1 = Arc::clone(&start);
    let d1 = Arc::clone(&done);
    let t1 = std::thread::spawn(move || {
        for _ in 0..8 {
            s1.wait();
            let _ = w1.unlock("pw");
            d1.wait();
        }
    });
    for _ in 0..8 {
        start.wait();
        wallet.lock();
        done.wait();
        let acct = wallet.get_default_account().unwrap();
        let unlocked = wallet.unlock_state.is_unlocked();
        let has_pw = wallet.stored_password().is_some();
        let has_key = acct.get_key().is_some();
        assert_eq!(unlocked, has_pw);
        assert_eq!(unlocked, has_key);
    }
    t1.join().unwrap();
    wallet.lock();
    assert!(!wallet.unlock_state.is_unlocked());
    assert!(wallet.stored_password().is_none());
    assert!(wallet.get_default_account().unwrap().get_key().is_none());
}

fn race_wallet_json(key: &KeyPair, pw: &str, scrypt: ScryptParameters) -> String {
    let cfg = settings();
    let nep2 = key
        .to_nep2_with_params(pw, cfg.address_version, &scrypt)
        .unwrap();
    let script = Helper::signature_redeem_script(&key.compressed_public_key());
    serde_json::json!({
        "name": "race",
        "version": "1.0",
        "scrypt": { "n": scrypt.n, "r": scrypt.r, "p": scrypt.p },
        "accounts": [{
            "address": Helper::to_address(&key.get_script_hash(), cfg.address_version),
            "label": null,
            "isDefault": true,
            "lock": false,
            "key": nep2,
            "contract": {
                "script": Base64::encode(&script),
                "parameters": [{ "name": "sig", "type": "Signature" }],
                "deployed": false
            }
        }]
    })
    .to_string()
}

#[test]
fn import_races_lock() {
    let scrypt = ScryptParameters {
        n: 4096,
        r: 8,
        p: 1,
    };
    let cfg = settings();
    for _ in 0..4 {
        let base = KeyPair::generate().unwrap();
        let k1 = KeyPair::generate().unwrap();
        let k2 = KeyPair::generate().unwrap();
        let k3 = KeyPair::generate().unwrap();
        let nep2_3 = k3
            .to_nep2_with_params("other", cfg.address_version, &scrypt)
            .unwrap();
        let wallet = Arc::new(
            Nep6Wallet::from_json(&race_wallet_json(&base, "pw", scrypt), cfg.clone()).unwrap(),
        );
        assert!(wallet.unlock("pw").unwrap());

        let barrier = Arc::new(std::sync::Barrier::new(4));
        let w1 = Arc::clone(&wallet);
        let b1 = Arc::clone(&barrier);
        let pk1 = k1.private_key().to_vec();
        let h1 = k1.get_script_hash();
        let t1 = std::thread::spawn(move || {
            b1.wait();
            w1.create_account(&pk1).map(|_| ())
        });

        let w2 = Arc::clone(&wallet);
        let b2 = Arc::clone(&barrier);
        let wif2 = k2.to_wif();
        let h2 = k2.get_script_hash();
        let t2 = std::thread::spawn(move || {
            b2.wait();
            w2.import_wif(&wif2).map(|_| ())
        });

        let w3 = Arc::clone(&wallet);
        let b3 = Arc::clone(&barrier);
        let h3 = k3.get_script_hash();
        let t3 = std::thread::spawn(move || {
            b3.wait();
            w3.import_nep2(&nep2_3, "other").map(|_| ())
        });

        barrier.wait();
        wallet.lock();

        let r1 = t1.join().unwrap();
        let r2 = t2.join().unwrap();
        let r3 = t3.join().unwrap();

        assert!(!wallet.unlock_state.is_unlocked());
        assert!(wallet.stored_password().is_none());
        for acct in wallet.get_accounts() {
            assert!(acct.get_key().is_none());
        }
        for acct in wallet.accounts.read().values() {
            assert!(acct.inner.nep2_key().is_some());
            assert!(acct.inner.key_for_persistence().is_none());
        }
        assert!(wallet.to_json("").is_ok());
        for (res, hash) in [(r1, h1), (r2, h2), (r3, h3)] {
            if matches!(res, Err(WalletError::WalletLocked)) {
                assert!(!wallet.contains(&hash));
            } else {
                res.unwrap();
                assert!(wallet.contains(&hash));
            }
        }
    }
}

#[test]
fn import_races_change_password() {
    let scrypt = ScryptParameters {
        n: 4096,
        r: 8,
        p: 1,
    };
    let cfg = settings();
    for _ in 0..4 {
        let base = KeyPair::generate().unwrap();
        let k1 = KeyPair::generate().unwrap();
        let k2 = KeyPair::generate().unwrap();
        let k3 = KeyPair::generate().unwrap();
        let nep2_3 = k3
            .to_nep2_with_params("pw1", cfg.address_version, &scrypt)
            .unwrap();
        let wallet = Arc::new(
            Nep6Wallet::from_json(&race_wallet_json(&base, "pw1", scrypt), cfg.clone()).unwrap(),
        );
        assert!(wallet.unlock("pw1").unwrap());

        let barrier = Arc::new(std::sync::Barrier::new(4));
        let w1 = Arc::clone(&wallet);
        let b1 = Arc::clone(&barrier);
        let pk1 = k1.private_key().to_vec();
        let t1 = std::thread::spawn(move || {
            b1.wait();
            w1.create_account(&pk1).unwrap();
        });

        let w2 = Arc::clone(&wallet);
        let b2 = Arc::clone(&barrier);
        let wif2 = k2.to_wif();
        let t2 = std::thread::spawn(move || {
            b2.wait();
            w2.import_wif(&wif2).unwrap();
        });

        let w3 = Arc::clone(&wallet);
        let b3 = Arc::clone(&barrier);
        let t3 = std::thread::spawn(move || {
            b3.wait();
            w3.import_nep2(&nep2_3, "pw1").unwrap();
        });

        barrier.wait();
        assert!(wallet.change_password("pw1", "pw2").unwrap());

        t1.join().unwrap();
        t2.join().unwrap();
        t3.join().unwrap();

        assert!(wallet.verify_password("pw2").unwrap());
        wallet.lock();
        assert!(wallet.unlock("pw2").unwrap());
        assert_eq!(wallet.account_count(), 4);
        for acct in wallet.get_accounts() {
            assert!(acct.get_key().is_some());
        }
    }
}

#[test]
fn lock_race_empty_wallet_rejects_wrong_password() {
    let scrypt = ScryptParameters {
        n: 4096,
        r: 8,
        p: 1,
    };
    let cfg = settings();
    for _ in 0..8 {
        let mut wallet = Nep6Wallet::create(Some("empty".to_string()), None, cfg.clone());
        wallet.scrypt = scrypt;
        assert!(wallet.unlock("pw1").unwrap());
        let wallet = Arc::new(wallet);

        let key = KeyPair::generate().unwrap();
        let pk = key.private_key().to_vec();
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let w = Arc::clone(&wallet);
        let b = Arc::clone(&barrier);
        let t = std::thread::spawn(move || {
            b.wait();
            w.create_account(&pk).map(|_| ())
        });

        barrier.wait();
        wallet.lock();
        let _ = t.join().unwrap();

        assert!(!wallet.unlock_state.is_unlocked());
        assert!(wallet.stored_password().is_none());
        for acct in wallet.accounts.read().values() {
            assert!(acct.inner.nep2_key().is_some());
            assert!(acct.inner.key_for_persistence().is_none());
        }
        assert!(wallet.to_json("").is_ok());
        if wallet.account_count() > 0 {
            assert!(!wallet.unlock("wrong").unwrap());
            assert!(wallet.unlock("pw1").unwrap());
        }
    }
}

#[test]
fn save_races_change_password() {
    let scrypt = ScryptParameters { n: 256, r: 8, p: 1 };
    let cfg = settings();
    let dir = tempfile::tempdir().unwrap();
    let save_path = dir.path().join("wallet.json");
    let export_path = dir.path().join("export.json");
    let base = KeyPair::generate().unwrap();
    let mut wallet = Nep6Wallet::from_json(&race_wallet_json(&base, "pw1", scrypt), cfg).unwrap();
    wallet.path = Some(save_path.to_str().unwrap().to_string());
    assert!(wallet.unlock("pw1").unwrap());
    let wallet = Arc::new(wallet);

    for round in 0..8 {
        let (old_pw, new_pw) = if round % 2 == 0 {
            ("pw1", "pw2")
        } else {
            ("pw2", "pw1")
        };
        let barrier = Arc::new(std::sync::Barrier::new(4));
        let w1 = Arc::clone(&wallet);
        let b1 = Arc::clone(&barrier);
        let t_save = std::thread::spawn(move || {
            b1.wait();
            w1.save()
        });
        let w2 = Arc::clone(&wallet);
        let b2 = Arc::clone(&barrier);
        let t_json = std::thread::spawn(move || {
            b2.wait();
            w2.to_json("").map(|_| ())
        });
        let w3 = Arc::clone(&wallet);
        let b3 = Arc::clone(&barrier);
        let exp = export_path.to_str().unwrap().to_string();
        let t_export = std::thread::spawn(move || {
            b3.wait();
            w3.export(&exp, "")
        });

        barrier.wait();
        assert!(wallet.change_password(old_pw, new_pw).unwrap());
        t_save.join().unwrap().unwrap();
        t_json.join().unwrap().unwrap();
        t_export.join().unwrap().unwrap();
    }
}

#[test]
fn locked_account_clears_plaintext_key() {
    let scrypt = ScryptParameters { n: 256, r: 8, p: 1 };
    let cfg = settings();

    // Case A: re-importing a `lock: true` account clears its plaintext key.
    let key_a = KeyPair::generate().unwrap();
    let hash_a = key_a.get_script_hash();
    let nep2_a = key_a
        .to_nep2_with_params("pw", cfg.address_version, &scrypt)
        .unwrap();
    let script_a = Helper::signature_redeem_script(&key_a.compressed_public_key());
    let json_a = serde_json::json!({
        "name": "locked",
        "version": "1.0",
        "scrypt": { "n": scrypt.n, "r": scrypt.r, "p": scrypt.p },
        "accounts": [{
            "address": Helper::to_address(&hash_a, cfg.address_version),
            "label": null,
            "isDefault": true,
            "lock": true,
            "key": nep2_a,
            "contract": {
                "script": Base64::encode(&script_a),
                "parameters": [{ "name": "sig", "type": "Signature" }],
                "deployed": false
            }
        }]
    })
    .to_string();
    let wallet_a = Nep6Wallet::from_json(&json_a, cfg.clone()).unwrap();
    assert!(wallet_a.unlock("pw").unwrap());
    let _ = wallet_a.import_wif(&key_a.to_wif()).unwrap();
    assert!(
        wallet_a
            .accounts
            .read()
            .get(&hash_a)
            .unwrap()
            .inner
            .key_for_persistence()
            .is_none()
    );

    // Case B: unlocking a passwordless wallet encrypts and locks a `lock: true` transient key.
    let mut wallet_b = Nep6Wallet::create(Some("b".to_string()), None, cfg.clone());
    wallet_b.scrypt = scrypt;
    let key_b = KeyPair::generate().unwrap();
    let hash_b = key_b.get_script_hash();
    let _ = wallet_b.create_account(key_b.private_key()).unwrap();
    wallet_b.accounts.write().get_mut(&hash_b).unwrap().lock = true;
    assert!(wallet_b.unlock("pw").unwrap());
    assert!(
        wallet_b
            .accounts
            .read()
            .get(&hash_b)
            .unwrap()
            .inner
            .key_for_persistence()
            .is_none()
    );

    // Case C: `change_password` while locked clears plaintext key material.
    let mut wallet_c = Nep6Wallet::create(Some("c".to_string()), None, cfg);
    wallet_c.scrypt = scrypt;
    let key_c = KeyPair::generate().unwrap();
    let hash_c = key_c.get_script_hash();
    let _ = wallet_c.create_account(key_c.private_key()).unwrap();
    wallet_c.lock();
    assert!(wallet_c.change_password("", "pw2").unwrap());
    assert!(
        wallet_c
            .accounts
            .read()
            .get(&hash_c)
            .unwrap()
            .inner
            .key_for_persistence()
            .is_none()
    );
}

#[test]
fn concurrent_save_preserves_all_accounts() {
    let scrypt = ScryptParameters { n: 256, r: 8, p: 1 };
    let cfg = settings();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("wallet.json");
    let path_str = path.to_str().unwrap().to_string();
    let base = KeyPair::generate().unwrap();
    let mut wallet =
        Nep6Wallet::from_json(&race_wallet_json(&base, "pw", scrypt), cfg.clone()).unwrap();
    wallet.path = Some(path_str.clone());
    assert!(wallet.unlock("pw").unwrap());
    let wallet = Arc::new(wallet);

    let barrier = Arc::new(std::sync::Barrier::new(4));
    let mut expected = vec![base.get_script_hash()];
    let mut handles = Vec::new();
    for _ in 0..4 {
        let k1 = KeyPair::generate().unwrap();
        let k2 = KeyPair::generate().unwrap();
        expected.push(k1.get_script_hash());
        expected.push(k2.get_script_hash());
        let pks = [k1.private_key().to_vec(), k2.private_key().to_vec()];
        let w = Arc::clone(&wallet);
        let b = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            b.wait();
            for pk in pks {
                let _ = w.create_account(&pk).unwrap();
                w.save().unwrap();
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }

    let reopened = Nep6Wallet::open(&path_str, "pw", cfg).unwrap();
    assert_eq!(reopened.account_count(), expected.len());
    for hash in expected {
        assert!(reopened.contains(&hash));
        assert!(reopened.get_account(&hash).unwrap().get_key().is_some());
    }
}

#[test]
fn create_account_with_mismatched_contract_rejected() {
    let scrypt = ScryptParameters { n: 256, r: 8, p: 1 };
    let cfg = settings();
    let base = KeyPair::generate().unwrap();
    let wallet =
        Nep6Wallet::from_json(&race_wallet_json(&base, "pw", scrypt), cfg.clone()).unwrap();
    assert!(wallet.unlock("pw").unwrap());

    let k1 = KeyPair::generate().unwrap();
    let k2 = KeyPair::generate().unwrap();
    let k3 = KeyPair::generate().unwrap();

    let sig_k2 = Contract::create_signature_contract(k2.get_public_key_point().unwrap());
    assert!(
        wallet
            .create_account_with_contract(sig_k2, Some(k1.clone()))
            .is_err()
    );

    let ms_other = Contract::create_multi_sig_contract(
        1,
        &[
            k2.get_public_key_point().unwrap(),
            k3.get_public_key_point().unwrap(),
        ],
    );
    assert!(
        wallet
            .create_account_with_contract(ms_other, Some(k1.clone()))
            .is_err()
    );
    assert!(wallet.verify_password("pw").unwrap());

    let ms_match = Contract::create_multi_sig_contract(
        1,
        &[
            k1.get_public_key_point().unwrap(),
            k2.get_public_key_point().unwrap(),
        ],
    );
    assert!(
        wallet
            .create_account_with_contract(ms_match, Some(k1.clone()))
            .is_ok()
    );

    let custom = Contract::create(vec![], vec![0x51, 0x40]);
    assert!(
        wallet
            .create_account_with_contract(custom, Some(k1.clone()))
            .is_ok()
    );
    assert!(wallet.verify_password("pw").unwrap());

    let stub = Contract::create_with_hash(
        neo_primitives::UInt160::from([0x11; 20]),
        vec![neo_primitives::ContractParameterType::Signature],
    );
    assert!(
        wallet
            .create_account_with_contract(stub.clone(), Some(k1))
            .is_err()
    );
    assert!(wallet.create_account_with_contract(stub, None).is_err());
    let saved = wallet.to_json("").unwrap();
    assert!(Nep6Wallet::from_json(&saved, cfg).is_ok());
}

#[test]
fn import_nep2_trims_whitespace() {
    let scrypt = ScryptParameters { n: 256, r: 8, p: 1 };
    let cfg = settings();
    let base = KeyPair::generate().unwrap();
    let extra = KeyPair::generate().unwrap();
    let nep2 = extra
        .to_nep2_with_params("pw", cfg.address_version, &scrypt)
        .unwrap();
    let wallet = Nep6Wallet::from_json(&race_wallet_json(&base, "pw", scrypt), cfg).unwrap();
    assert!(wallet.unlock("pw").unwrap());
    let _ = wallet.import_nep2(&format!("  {nep2}\n"), "pw").unwrap();

    let doc: Nep6WalletFile = serde_json::from_str(&wallet.to_json("").unwrap()).unwrap();
    let stored = doc
        .accounts
        .iter()
        .find_map(|a| a.key.as_deref().filter(|k| *k == nep2))
        .expect("trimmed nep2 key persisted");
    assert_eq!(stored, stored.trim());
}

#[test]
fn sign_and_export_return_wallet_locked_after_lock() {
    let scrypt = ScryptParameters { n: 256, r: 8, p: 1 };
    let cfg = settings();
    let base = KeyPair::generate().unwrap();
    let hash = base.get_script_hash();
    let wallet = Nep6Wallet::from_json(&race_wallet_json(&base, "pw", scrypt), cfg).unwrap();
    assert!(wallet.unlock("pw").unwrap());
    let handle = wallet.get_account(&hash).unwrap();

    wallet.lock();
    assert!(matches!(
        wallet.sign(b"msg", &hash),
        Err(WalletError::WalletLocked)
    ));
    assert!(matches!(
        handle.export_wif(),
        Err(WalletError::WalletLocked)
    ));
    assert!(matches!(
        handle.export_nep2("pw"),
        Err(WalletError::WalletLocked)
    ));
    assert!(matches!(
        handle.create_witness(b"msg"),
        Err(WalletError::WalletLocked)
    ));

    assert!(wallet.unlock("pw").unwrap());
    assert!(wallet.delete_account(&hash).unwrap());
    assert!(matches!(
        handle.export_wif(),
        Err(WalletError::WalletLocked)
    ));
    assert!(matches!(
        handle.export_nep2("pw"),
        Err(WalletError::WalletLocked)
    ));
    assert!(matches!(
        handle.create_witness(b"msg"),
        Err(WalletError::WalletLocked)
    ));
}

#[test]
fn nep6_factory_rejects_concurrent_create() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("race.json");
    let path_str = path.to_str().unwrap().to_string();
    let cfg = settings();
    let n = 6;
    let barrier = Arc::new(std::sync::Barrier::new(n));
    let handles: Vec<_> = (0..n)
        .map(|i| {
            let p = path_str.clone();
            let c = Arc::clone(&cfg);
            let b = Arc::clone(&barrier);
            std::thread::spawn(move || {
                b.wait();
                Nep6WalletFactory.create_wallet(&format!("w{i}"), &p, "pw", &c)
            })
        })
        .collect();
    let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    let winners: Vec<_> = results.iter().filter(|r| r.is_ok()).collect();
    assert_eq!(winners.len(), 1);
    for err in results.into_iter().filter_map(Result::err) {
        assert!(err.contains("already exists"), "got {err}");
    }
    assert!(Nep6Wallet::open(&path_str, "pw", cfg).is_ok());
}
