//! Service initialization and plugin setup.

use crate::config::NodeConfig;
use anyhow::{Context, Result};
use neo_oracle::{OracleService, OracleServiceError};
use neo_p2p::p2p::ChannelsConfig;
use neo_rpc_server::application_logs::ApplicationLogsService;
use neo_rpc_server::tokens_tracker::TokensTrackerService;
use neo_rpc_server::{
    OracleResponseSubmitter, OracleSubmissionError, RpcServer, RpcServerApplicationLogs,
    RpcServerBlockchain, RpcServerNode, RpcServerOracle, RpcServerSettings, RpcServerSmartContract,
    RpcServerState, RpcServerStateReads, RpcServerUtilities, RpcServerWallet,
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

pub(crate) use webhook::RpcEvents;

pub(crate) use features::{
    maybe_enable_application_logs, maybe_enable_cold_segment_height_tracker,
    maybe_enable_dbft_consensus, maybe_enable_oracle_service, maybe_enable_state_reads,
    maybe_enable_state_service_verification, maybe_enable_tokens_tracker,
    validate_contract_management_integrity,
};
#[cfg(feature = "tee")]
pub(crate) use privacy::install_privacy_rpc_endpoint;
#[cfg(feature = "tee")]
pub(crate) use tee::{maybe_enable_tee_runtime, maybe_enable_tee_wallet};
pub(crate) use wallet::{
    council_wallet_path, maybe_enable_hsm_wallet, maybe_open_wallet, open_wallet_by_extension,
    read_labeled_secret_file, resolve_wallet_config, setup_wallet_provider,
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

fn register_node_rpc_handlers(
    server: &mut RpcServer,
    handlers: Vec<neo_rpc_server::RpcHandler>,
    enable_experimental: bool,
) {
    if enable_experimental {
        server.register_handlers(handlers);
    } else {
        server.register_handlers(
            handlers
                .into_iter()
                .filter(|h| !h.descriptor().name.starts_with("experimental_"))
                .collect(),
        );
    }
}

fn parse_rpc_server_config(
    mut rpc_config_json: Option<Value>,
    network: u32,
) -> Result<neo_rpc_server::RpcServerConfig> {
    let parsed = RpcServerSettings::parse(rpc_config_json.as_ref())
        .map_err(|e| anyhow::anyhow!(e.to_string()))
        .context("failed to load rpc server settings");
    // Wipe transient credentials even if parsing or network selection fails.
    if let Some(value) = rpc_config_json.as_mut() {
        scrub_rpc_plugin_json_secrets(value);
    }
    resolve_server_config_for_startup(
        &parsed?,
        network,
        rpc_config_json.as_ref().map(|_| "<in-memory>"),
    )
}

/// Exercise the listener's TLS loader during explicit CLI checks without binding a port.
pub(super) async fn preflight_rpc_tls(
    node_config: &NodeConfig,
    protocol: &neo_protocol::ProtocolSettings,
) -> Result<()> {
    let Some(config) = node_config.build_rpc_server_plugin_config_value(protocol)? else {
        return Ok(());
    };
    let settings = parse_rpc_server_config(Some(config), protocol.network)?;
    let tls = neo_rpc_server::build_tls_config_from_settings(&settings)
        .await
        .map_err(|err| anyhow::anyhow!("RPC TLS configuration error: {err}"))?;
    RpcServer::validate_auth_transport(settings.bind_address, &settings.rpc_user, tls.is_some())?;
    Ok(())
}

/// A running RPC server needs an existing root to canonicalize wallet paths.
/// Preserve best-effort creation. If it fails, openwallet rejects the path.
fn prepare_rpc_wallet_directory(settings: &neo_rpc_server::RpcServerConfig) {
    let path = settings.wallet_directory.trim();
    if !path.is_empty()
        && let Err(error) = std::fs::create_dir_all(path)
    {
        tracing::warn!(target: "neo::rpc", %error, "could not prepare RPC wallet directory");
    }
}

pub(crate) async fn start_rpc_server_if_enabled(
    background_tasks: &crate::startup::tasks::BackgroundTasks,
    node_config: &NodeConfig,
    system: Arc<NeoSystem>,
    network: u32,
    rpc_config_json: Option<Value>,
    expose_state_service_rpc: bool,
    rpc_events: RpcEvents,
) -> Result<Option<Arc<ParkingRwLock<RpcServer>>>> {
    if !node_config.rpc.enabled {
        return Ok(None);
    }

    let settings = parse_rpc_server_config(rpc_config_json, network)?;

    let has_application_logs = system
        .get_service::<ApplicationLogsService>()
        .map_err(|e| anyhow::anyhow!(e.to_string()))?
        .is_some();
    let has_tokens_tracker = system
        .get_service::<TokensTrackerService>()
        .map_err(|e| anyhow::anyhow!(e.to_string()))?
        .is_some();
    let has_state_reads = system.state_reads().is_enabled();
    let oracle_service = system
        .get_service::<OracleService>()
        .map_err(|e| anyhow::anyhow!(e.to_string()))?;
    let has_state_service =
        expose_state_service_rpc && system.state_store().ok().flatten().is_some();
    let has_deferred_relay = system
        .get_service::<crate::deferred_relay::DeferredRelayService>()
        .ok()
        .flatten()
        .is_some();

    let enable_experimental = settings.enable_experimental_methods;
    let event_system = Arc::clone(&system);
    let mut server = RpcServer::new(system, settings);
    server.set_deferred_relay_enabled(has_deferred_relay);
    webhook::start_ws_and_webhooks_if_enabled(
        background_tasks,
        &event_system,
        &mut server,
        network,
        rpc_events,
    )?;
    register_node_rpc_handlers(
        &mut server,
        RpcServerNode::register_handlers(),
        enable_experimental,
    );
    register_node_rpc_handlers(
        &mut server,
        RpcServerBlockchain::register_handlers(),
        enable_experimental,
    );
    register_node_rpc_handlers(
        &mut server,
        RpcServerUtilities::register_handlers(),
        enable_experimental,
    );
    register_node_rpc_handlers(
        &mut server,
        RpcServerSmartContract::register_handlers(),
        enable_experimental,
    );
    register_node_rpc_handlers(
        &mut server,
        RpcServerWallet::register_handlers(),
        enable_experimental,
    );
    if has_application_logs {
        register_node_rpc_handlers(
            &mut server,
            RpcServerApplicationLogs::register_handlers(),
            enable_experimental,
        );
    }
    if has_state_service {
        register_node_rpc_handlers(
            &mut server,
            RpcServerState::register_handlers(),
            enable_experimental,
        );
    }
    if has_state_reads {
        register_node_rpc_handlers(
            &mut server,
            RpcServerStateReads::register_handlers(),
            enable_experimental,
        );
    }
    if has_tokens_tracker {
        register_node_rpc_handlers(
            &mut server,
            neo_rpc_server::RpcServerTokensTracker::register_handlers(),
            enable_experimental,
        );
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

    prepare_rpc_wallet_directory(server.settings());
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
        (Some(server), _) if server.max_sessions == 0 => {
            anyhow::bail!("MaxSessions must be positive for RPC network {network}")
        }
        (Some(server), _) => Ok(server),
        (None, Some(path)) => anyhow::bail!(
            "RPC configuration file '{path}' does not define a server entry for network {network}"
        ),
        (None, None) => Ok(neo_rpc_server::RpcServerConfig::default()),
    }
}

/// Zeroizes secret string fields in the in-memory RPC plugin JSON after parse.
fn scrub_rpc_plugin_json_secrets(value: &mut Value) {
    scrub_rpc_server_secret_fields(value.pointer_mut("/PluginConfiguration/Servers"));
    scrub_rpc_server_secret_fields(value.get_mut("Servers"));
}

fn scrub_rpc_server_secret_fields(servers: Option<&mut Value>) {
    use zeroize::Zeroize;

    let Some(servers) = servers.and_then(|v| v.as_array_mut()) else {
        return;
    };
    for server in servers {
        let Some(obj) = server.as_object_mut() else {
            continue;
        };
        for key in [
            "rpc_pass",
            "RpcPass",
            "ssl_cert_password",
            "SslCertPassword",
        ] {
            if let Some(Value::String(secret)) = obj.get_mut(key) {
                secret.zeroize();
                *secret = String::new();
            }
        }
    }
}
