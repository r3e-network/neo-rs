use super::*;
use crate::config::DbftSettings;
use crate::consensus::ensure_wallet_can_validate;
use crate::keystore::wallet_provider::NodeWalletProvider;
use neo_protocol::ProtocolSettings;
use neo_wallets::Wallet as CoreWallet;
use neo_wallets::{KeyPair, Nep6Wallet};

fn dbft_settings(network: u32) -> Option<DbftSettings> {
    Some(DbftSettings {
        recovery_logs: "ConsensusState".to_string(),
        ignore_recovery_logs: false,
        auto_start: false,
        network,
        max_block_size: 65_536,
        max_block_system_fee: 150_000_000_000,
        exception_policy: neo_primitives::UnhandledExceptionPolicy::StopNode,
        remote_signer: None,
    })
}

fn validator_settings(private_key: &[u8; 32]) -> ProtocolSettings {
    let validator = KeyPair::from_private_key(private_key)
        .expect("validator key")
        .get_public_key_point()
        .expect("validator public key");
    ProtocolSettings {
        network: 42,
        validators_count: 1,
        standby_committee: vec![validator],
        ..Default::default()
    }
}

fn wallet(settings: &ProtocolSettings, private_key: &[u8; 32]) -> Arc<Nep6Wallet> {
    let wallet = Arc::new(Nep6Wallet::create(
        Some("dbft-startup-test".to_string()),
        None,
        Arc::new(settings.clone()),
    ));
    wallet.create_account(private_key).expect("wallet account");
    wallet
}

#[tokio::test(flavor = "multi_thread")]
async fn dbft_startup_rejects_missing_provider_wallet_and_network_mismatch() {
    let settings = ProtocolSettings::default();
    let system = NeoSystem::new(settings.clone(), None, None).expect("neo system");
    let configured = dbft_settings(settings.network);

    let error = maybe_enable_dbft_consensus(&configured, &settings, &system, None, None)
        .expect_err("missing provider must fail");
    assert!(error.to_string().contains("requires a wallet provider"));

    let provider = Arc::new(NodeWalletProvider::new());
    let error = maybe_enable_dbft_consensus(&configured, &settings, &system, Some(&provider), None)
        .expect_err("missing wallet must fail");
    assert!(error.to_string().contains("requires a loaded wallet"));

    let mismatched = dbft_settings(settings.network.wrapping_add(1));
    let error = maybe_enable_dbft_consensus(&mismatched, &settings, &system, None, None)
        .expect_err("network mismatch must fail before provider setup");
    assert!(error.to_string().contains("network mismatch"));

    system.shutdown().await.expect("shutdown");
}

#[tokio::test(flavor = "multi_thread")]
async fn dbft_startup_rejects_a_wallet_without_the_next_validator_key() {
    let settings = validator_settings(&[0x41; 32]);
    let system = NeoSystem::new(settings.clone(), None, None).expect("neo system");
    let provider = Arc::new(NodeWalletProvider::new());
    provider.set_wallet(Some(wallet(&settings, &[0x42; 32])));

    let error = maybe_enable_dbft_consensus(
        &dbft_settings(settings.network),
        &settings,
        &system,
        Some(&provider),
        None,
    )
    .expect_err("a non-validator key must not start dBFT");
    assert!(
        error
            .to_string()
            .contains("requires an unlocked validator key")
    );

    system.shutdown().await.expect("shutdown");
}

#[tokio::test(flavor = "multi_thread")]
async fn dbft_startup_accepts_the_next_validator_key_even_without_auto_start() {
    let settings = validator_settings(&[0x43; 32]);
    let system = NeoSystem::new(settings.clone(), None, None).expect("neo system");
    let wallet: Arc<dyn CoreWallet> = wallet(&settings, &[0x43; 32]);
    ensure_wallet_can_validate(&system, &wallet).expect("shared validator preflight");
    let provider = Arc::new(NodeWalletProvider::new());
    provider.set_wallet(Some(wallet));

    maybe_enable_dbft_consensus(
        &dbft_settings(settings.network),
        &settings,
        &system,
        Some(&provider),
        None,
    )
    .expect("manual-start validator mode still requires and accepts signing authority");

    system.shutdown().await.expect("shutdown");
}

#[tokio::test(flavor = "multi_thread")]
async fn contract_management_integrity_validates_the_native_snapshot() {
    let system = NeoSystem::new(ProtocolSettings::default(), None, None).expect("neo system");
    validate_contract_management_integrity(&system).expect("native snapshot integrity");
    system.shutdown().await.expect("shutdown");
}

#[test]
fn rpc_session_limit_is_checked_only_for_the_selected_network() {
    for enabled in [true, false] {
        for limit in [serde_json::json!(0), serde_json::json!("-1")] {
            let input = serde_json::json!({"Servers":[
                {"Network":1,"SessionEnabled":enabled,"MaxSessions":limit},
                {"Network":2,"SessionEnabled":enabled,"MaxSessions":32}
            ]});
            let settings = RpcServerSettings::parse(Some(&input)).unwrap();
            let err = resolve_server_config_for_startup(&settings, 1, None).unwrap_err();
            assert!(err.to_string().contains("MaxSessions"));
            let selected = resolve_server_config_for_startup(&settings, 2, None).unwrap();
            assert_eq!(selected.max_sessions, 32);
        }
    }
}

#[test]
fn explicit_rpc_config_missing_network_fails_closed() {
    let json = serde_json::json!({
        "PluginConfiguration": {
            "Servers": [
                {
                    "Network": 111111,
                    "BindAddress": "127.0.0.1",
                    "Port": 10332
                }
            ]
        }
    });
    let parsed = RpcServerSettings::parse(Some(&json)).expect("load valid rpc config");

    let err = resolve_server_config_for_startup(&parsed, 999_999, Some("custom-rpc.json"))
        .expect_err("explicit rpc config without matching network must fail closed");
    assert!(err.to_string().contains("999999"));
}

#[cfg(feature = "mdbx")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mdbx_rpc_reads_fail_cleanly_and_recover_after_reader_exhaustion() {
    use neo_execution::{NeoToken, native::LedgerContract};
    use neo_primitives::{UInt160, UInt256, WitnessScope};
    use neo_protocol::{
        payloads::{Signer, Transaction},
        witness::Witness,
    };
    use neo_rpc_server::{RpcHandler, RpcServerConfig};
    use neo_storage::persistence::providers::{MdbxConfig, MdbxStoreProvider, TieringPolicy};
    use neo_system::state_service::{StateServiceSettings, UnhandledExceptionPolicy};
    use serde_json::json;

    // A private, throwaway environment. No listeners or block processing.
    let temp = tempfile::tempdir().unwrap();
    let mut config = MdbxConfig::default();
    config.storage.path = temp.path().to_owned();
    config.max_map_size = 256 * 1024 * 1024;
    config.growth_step = 16 * 1024 * 1024;
    config.max_readers = 8;
    config.tiering = TieringPolicy::InlineOnly;
    let mut settings = ProtocolSettings::testnet();
    settings.seed_list.clear();
    let state_settings = StateServiceSettings {
        full_state: true,
        path: temp.path().join("state").to_string_lossy().into_owned(),
        network: settings.network,
        auto_verify: false,
        max_find_result_items: 100,
        exception_policy: UnhandledExceptionPolicy::StopPlugin,
    };
    let system = NeoSystem::new_with_state_service(
        settings,
        Some(Arc::new(MdbxStoreProvider::new(config))),
        Some(temp.path().to_string_lossy().into_owned()),
        Some(state_settings),
    )
    .unwrap();
    let rpc = RpcServer::new(system.clone(), RpcServerConfig::default());
    let mut handlers = RpcServerBlockchain::register_handlers();
    handlers.extend(RpcServerSmartContract::register_handlers());
    handlers.extend(RpcServerState::register_handlers());
    let store = system.store();
    let genesis = system.context().genesis_block().hash();
    let absent = json!(UInt256::zero().to_string());
    let mut tx = Transaction::new();
    tx.set_nonce(12);
    tx.set_script(vec![0x11]);
    tx.set_valid_until_block(2);
    tx.set_signers(vec![Signer::new(UInt160::zero(), WitnessScope::GLOBAL)]);
    tx.set_witnesses(vec![Witness::empty()]);
    let in_pool = json!(tx.hash().to_string());
    assert!(system.mempool().lock().insert_unverified(tx));

    let limit = store.mdbx_stats().unwrap().readers_max;
    let mut holders = Vec::new();
    for _ in 0..limit {
        let Ok(view) = store.try_snapshot() else {
            break;
        };
        holders.push(view);
    }
    let held = holders.len();
    assert!(held > 0 && store.try_snapshot().is_err());
    let high = store.mdbx_stats().unwrap().readers_used;
    eprintln!("configured=8 actual={limit} held={held} high={high}");
    let call = |name: &str, args: &[Value]| {
        let handler = RpcHandler::find(&handlers, name).unwrap();
        match handler.raw_callback() {
            Some(raw) => raw(&rpc, args).map(|_| ()),
            None => (handler.callback())(&rpc, args).map(|_| ()),
        }
        .map_err(|e| e.code())
    };
    let account = json!(UInt160::zero().to_string());
    let state_args = vec![
        json!(UInt256::from([0x77; 32]).to_string()),
        account.clone(),
        json!("DA=="),
    ];
    let cases = [
        ("getunclaimedgas", vec![account.clone()], None),
        ("getstateroot", vec![json!(9999)], Some(-106)),
        ("getproof", state_args.clone(), Some(-106)),
        ("getstate", state_args.clone(), Some(-106)),
        ("findstates", state_args, Some(-106)),
        (
            "experimental_getstoragewithproof",
            vec![account, json!("DA=="), json!(9999)],
            Some(-106),
        ),
        (
            "findstorage",
            vec![json!(LedgerContract::ID), json!("DA==")],
            None,
        ),
        (
            "getstorage",
            vec![json!(LedgerContract::ID), json!("DA==")],
            None,
        ),
        (
            "getstorage",
            vec![json!(NeoToken::contract_hash().to_string()), json!("FA==")],
            Some(-104),
        ),
        ("getcommittee", vec![], None),
        ("getnextblockvalidators", vec![], None),
        ("getcandidates", vec![], None),
        ("getnativecontracts", vec![], None),
        ("getblockcount", vec![], None),
        ("getblockheadercount", vec![], None),
        ("getbestblockhash", vec![], None),
        ("getblockhash", vec![json!(0)], None),
        (
            "getblockheader",
            vec![json!(genesis.to_string()), json!(false)],
            None,
        ),
        (
            "getrawtransaction",
            vec![absent.clone(), json!(false)],
            Some(-103),
        ),
        ("gettransactionheight", vec![absent], Some(-103)),
        ("getrawmempool", vec![json!(true)], None),
        ("getcontractstate", vec![json!(42)], Some(-102)),
        (
            "getcontractstate",
            vec![json!(UInt160::zero().to_string())],
            Some(-102),
        ),
    ];
    // These reads require no database slot.
    assert!(call("getstateheight", &[]).is_ok());
    assert!(call("getrawmempool", &[]).is_ok());
    assert!(call("getrawtransaction", &[in_pool, json!(false)]).is_ok());
    assert_eq!(
        call("getcontractstate", &[json!("InvalidContractName")]),
        Err(-32602)
    );
    for name in [
        "getunclaimedgas",
        "getstateroot",
        "getproof",
        "getstate",
        "findstates",
        "experimental_getstoragewithproof",
    ] {
        assert_eq!(call(name, &[]), Err(-32602), "{name}");
    }
    for name in ["getstorage", "findstorage"] {
        assert_eq!(
            call(name, &[json!("InvalidContractName"), json!("DA==")]),
            Err(-32602)
        );
        assert_eq!(
            call(name, &[json!(LedgerContract::ID), json!("!")]),
            Err(-32602)
        );
    }
    assert_eq!(
        call(
            "findstorage",
            &[json!(LedgerContract::ID), json!("DA=="), json!("FA==")]
        ),
        Err(-32602)
    );
    for (name, args, _) in &cases {
        assert_eq!(call(name, args), Err(-32603), "{name}");
    }
    // One free slot must suffice even for multi-key reads and proof lookups.
    drop(holders.pop());
    for (name, args, expected) in &cases {
        assert_eq!(call(name, args).err(), *expected, "recovered {name}");
    }
    holders.clear();
    assert_eq!(store.mdbx_stats().unwrap().readers_used, high);
    for _ in 0..held {
        holders.push(store.try_snapshot().unwrap());
    }
    holders.clear();
    drop(rpc);
    system.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn register_node_rpc_handlers_hides_experimental_methods_by_default() {
    let default_system =
        NeoSystem::new(ProtocolSettings::default(), None, None).expect("neo system");
    let mut default_server = RpcServer::new(
        Arc::clone(&default_system),
        neo_rpc_server::RpcServerConfig::default(),
    );
    register_node_rpc_handlers(
        &mut default_server,
        RpcServerSmartContract::register_handlers(),
        false,
    );
    register_node_rpc_handlers(
        &mut default_server,
        RpcServerWallet::register_handlers(),
        false,
    );
    assert!(default_server.is_method_registered("invokefunction"));
    assert!(default_server.is_method_registered("calculatenetworkfee"));
    for experimental in [
        "experimental_debugtracescript",
        "experimental_agentsimulatetransaction",
        "experimental_agentpolicyregister",
        "experimental_agentpolicyrevoke",
        "experimental_agentpolicyevaluate",
        "experimental_agentpolicyaudit",
    ] {
        assert!(
            !default_server.is_method_registered(experimental),
            "default node must not expose {experimental}"
        );
    }

    let opt_in_system =
        NeoSystem::new(ProtocolSettings::default(), None, None).expect("neo system");
    let mut opt_in_server = RpcServer::new(
        Arc::clone(&opt_in_system),
        neo_rpc_server::RpcServerConfig::default(),
    );
    register_node_rpc_handlers(
        &mut opt_in_server,
        RpcServerSmartContract::register_handlers(),
        true,
    );
    assert!(opt_in_server.is_method_registered("experimental_debugtracescript"));

    default_system.shutdown().await.expect("shutdown");
    opt_in_system.shutdown().await.expect("shutdown");
}

#[tokio::test(flavor = "multi_thread")]
async fn temporary_state_root_handler_disable_propagates_to_clones() {
    let system = NeoSystem::new(ProtocolSettings::default(), None, None).expect("neo system");
    let handlers = neo_system::state_service::StateServiceCommitHandlers::new_with_full_state(
        Arc::new(system.store_cache()),
        true,
        false,
    )
    .expect("state commit handlers");
    let clone = handlers.clone();
    assert!(handlers.is_state_root_enabled());
    assert!(clone.is_state_root_enabled());

    handlers.set_state_root_enabled(false);
    assert!(!handlers.is_state_root_enabled());
    assert!(!clone.is_state_root_enabled());

    system.shutdown().await.expect("shutdown");
}
