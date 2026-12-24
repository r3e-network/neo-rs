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
