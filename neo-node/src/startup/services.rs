//! Service initialization and plugin setup.

use crate::config::NodeConfig;
use anyhow::{Context, Result};
use neo_p2p::p2p::ChannelsConfig;
use neo_oracle::{OracleService, OracleServiceError};
use neo_rpc_server::application_logs::ApplicationLogsService;
use neo_rpc_server::tokens_tracker::TokensTrackerService;
use neo_rpc_server::{
    OracleResponseSubmitter, OracleSubmissionError, RpcServer, RpcServerApplicationLogs,
    RpcServerBlockchain, RpcServerNode, RpcServerOracle, RpcServerSettings,
    RpcServerSmartContract, RpcServerState, RpcServerUtilities, RpcServerWallet,
};
use neo_system::NeoSystem;
use parking_lot::RwLock as ParkingRwLock;
use serde_json::Value;
use std::sync::Arc;
use tracing::info;

mod features;
#[cfg(feature = "tee")]
mod privacy;
#[cfg(all(test, feature = "tee"))]
mod privacy_tests;
#[cfg(test)]
mod startup_validation_tests;
#[cfg(feature = "tee")]
mod tee;
mod wallet;
mod webhook;

pub(crate) use features::{
    maybe_enable_application_logs, maybe_enable_cold_segment_height_tracker,
    maybe_enable_dbft_consensus, maybe_enable_oracle_service,
    maybe_enable_state_service_verification, maybe_enable_tokens_tracker,
    validate_contract_management_integrity,
};
#[cfg(feature = "tee")]
pub(crate) use privacy::install_privacy_rpc_endpoint;
#[cfg(feature = "tee")]
pub(crate) use tee::{maybe_enable_tee_runtime, maybe_enable_tee_wallet};
pub(crate) use wallet::{
    maybe_enable_hsm_wallet, maybe_open_wallet, open_wallet_by_extension, read_labeled_secret_file,
    setup_wallet_provider,
};

pub(crate) fn build_channels_config(node_config: &NodeConfig) -> ChannelsConfig {
    node_config.channels_config()
}

pub(crate) fn apply_mempool_policy(node_config: &NodeConfig, system: &Arc<NeoSystem>) {
    let configured = node_config
        .mempool
        .as_ref()
        .and_then(|mempool| mempool.max_transactions_per_sender);

    let effective = match configured {
        Some(0) => None,
        Some(limit) => Some(limit),
        None => Some(neo_system::mempool::DEFAULT_MAX_TRANSACTIONS_PER_SENDER),
    };
    system
        .mempool()
        .lock()
        .set_max_transactions_per_sender(effective);
    info!(
        target: "neo",
        limit = ?effective,
        "configured mempool max transactions per sender"
    );
}

pub(crate) async fn start_rpc_server_if_enabled(
    background_tasks: &crate::startup::tasks::BackgroundTasks,
    node_config: &NodeConfig,
    system: Arc<NeoSystem>,
    network: u32,
    rpc_config_path: Option<&str>,
) -> Result<Option<Arc<ParkingRwLock<RpcServer>>>> {
    if !node_config.rpc.enabled {
        return Ok(None);
    }

    let mut settings_json: Option<Value> = None;
    if let Some(path) = rpc_config_path {
        let raw = tokio::fs::read_to_string(path)
            .await
            .with_context(|| format!("failed to read rpc config at {path}"))?;
        settings_json = Some(serde_json::from_str(&raw).context("invalid rpc config json")?);
    }
    let parsed_settings = RpcServerSettings::parse(settings_json.as_ref())
        .map_err(|e| anyhow::anyhow!(e.to_string()))
        .context("failed to load rpc server settings")?;

    let settings = resolve_server_config_for_startup(&parsed_settings, network, rpc_config_path)?;

    let has_application_logs = system
        .get_service::<ApplicationLogsService>()
        .map_err(|e| anyhow::anyhow!(e.to_string()))?
        .is_some();
    let has_tokens_tracker = system
        .get_service::<TokensTrackerService>()
        .map_err(|e| anyhow::anyhow!(e.to_string()))?
        .is_some();
    let oracle_service = system
        .get_service::<OracleService>()
        .map_err(|e| anyhow::anyhow!(e.to_string()))?;
    let has_state_service = system.state_store().ok().flatten().is_some();
    let has_deferred_relay = system
        .get_service::<crate::deferred_relay::DeferredRelayService>()
        .ok()
        .flatten()
        .is_some();

    let event_system = Arc::clone(&system);
    let mut server = RpcServer::new(system, settings);
    webhook::start_ws_and_webhooks_if_enabled(
        background_tasks,
        &event_system,
        &mut server,
        network,
    )?;
    server.register_handlers(RpcServerNode::register_handlers());
    server.register_handlers(RpcServerBlockchain::register_handlers());
    server.register_handlers(RpcServerUtilities::register_handlers());
    server.register_handlers(RpcServerSmartContract::register_handlers());
    server.register_handlers(RpcServerWallet::register_handlers());
    if has_application_logs {
        server.register_handlers(RpcServerApplicationLogs::register_handlers());
    }
    if has_state_service {
        server.register_handlers(RpcServerState::register_handlers());
    }
    if has_tokens_tracker {
        server.register_handlers(neo_rpc_server::RpcServerTokensTracker::register_handlers());
    }
    if let Some(oracle) = oracle_service {
        struct NodeOracleSubmitter(Arc<OracleService>);
        impl OracleResponseSubmitter for NodeOracleSubmitter {
            fn submit_oracle_response(
                &self,
                oracle_pub: neo_cryptography::ECPoint,
                request_id: u64,
                tx_sign: Vec<u8>,
                msg_sign: Vec<u8>,
            ) -> std::result::Result<(), OracleSubmissionError> {
                self.0
                    .submit_oracle_response(oracle_pub, request_id, tx_sign, msg_sign)
                    .map_err(|err| match err {
                        OracleServiceError::Disabled => OracleSubmissionError::Disabled,
                        OracleServiceError::NotDesignated(_) => {
                            OracleSubmissionError::NotDesignated(err.to_string())
                        }
                        OracleServiceError::InvalidSignature(_) => {
                            OracleSubmissionError::InvalidSignature(err.to_string())
                        }
                        OracleServiceError::RequestNotFound => {
                            OracleSubmissionError::RequestNotFound
                        }
                        OracleServiceError::RequestFinished => {
                            OracleSubmissionError::RequestFinished
                        }
                        other => OracleSubmissionError::Other(other.to_string()),
                    })
            }
        }
        server.set_oracle_submitter(Some(Arc::new(NodeOracleSubmitter(oracle))));
        server.register_handlers(RpcServerOracle::register_handlers());
    }
    if has_deferred_relay {
        server
            .register_handlers(crate::deferred_relay::RpcServerDeferredRelay::register_handlers());
    }

    // Privacy mode (strictly opt-in): register the encrypted submission
    // endpoint only when the active TEE runtime has privacy enabled. Without
    // it the method is absent from the RPC surface entirely.
    #[cfg(feature = "tee")]
    install_privacy_rpc_endpoint(
        &mut server,
        crate::keystore::tee_integration::active_runtime().as_ref(),
    )?;

    let tls_config = neo_rpc_server::build_tls_config_from_settings(server.settings())
        .await
        .map_err(|err| anyhow::anyhow!("RPC TLS configuration error: {err}"))?;

    let handle = Arc::new(ParkingRwLock::new(server));
    handle
        .write()
        .start_rpc_server(Arc::downgrade(&handle), tls_config)
        .map_err(|err| anyhow::anyhow!("failed to start RPC server: {err}"))?;

    Ok(Some(handle))
}

pub(super) fn resolve_server_config_for_startup(
    parsed_settings: &RpcServerSettings,
    network: u32,
    explicit_path: Option<&str>,
) -> Result<neo_rpc_server::RpcServerConfig> {
    let settings = parsed_settings.server_for_network(network);
    match (settings, explicit_path) {
        (Some(server), _) => Ok(server),
        (None, Some(path)) => anyhow::bail!(
            "RPC configuration file '{path}' does not define a server entry for network {network}"
        ),
        (None, None) => Ok(neo_rpc_server::RpcServerConfig::default()),
    }
}
