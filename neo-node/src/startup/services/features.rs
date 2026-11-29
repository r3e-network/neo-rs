use crate::config::{
    DbftSettings, NodeConfig, resolve_application_logs_store_path,
    resolve_tokens_tracker_store_path,
};
use crate::consensus::{DbftConsensusController, ensure_wallet_can_validate};
use crate::wallet_provider::NodeWalletProvider;
use anyhow::{Context, Result, bail};
use neo_native_contracts::native::ContractManagement;
use neo_protocol::ProtocolSettings;
use neo_rpc::application_logs::ApplicationLogsService;
use neo_rpc::tokens_tracker::{TokensTracker, TokensTrackerService};
use neo_state_service::StateServiceSettings;
use neo_storage::persistence::Store;
use neo_system::i_event_handlers::{CommittedHandler, CommittingHandler, WalletChangedHandler};
use neo_system::oracle_service::OracleService;
use neo_system::{NeoSystem, StateServiceVerification};
use neo_wallets::WalletProvider;
use neo_wallets::signing::TrustedSignerClient;
use std::{any::Any, fs, path::Path, sync::Arc};
use tracing::{info, warn};

pub(crate) fn validate_contract_management_integrity(system: &Arc<NeoSystem>) -> Result<()> {
    let store_cache = system.store_cache();
    ContractManagement::validate_snapshot_integrity(store_cache.data_cache())
        .map_err(|error| anyhow::anyhow!(error.to_string()))?;
    let non_native_contracts = ContractManagement::list_contracts(store_cache.data_cache())
        .map_err(|error| anyhow::anyhow!(error.to_string()))?
        .len();
    info!(
        target: "neo",
        non_native_contracts, "ContractManagement snapshot integrity check passed"
    );
    Ok(())
}
pub(crate) fn maybe_enable_state_service_verification(
    system: &Arc<NeoSystem>,
    state_service_settings: &Option<StateServiceSettings>,
    wallet_provider: Option<&Arc<NodeWalletProvider>>,
    signer: Option<TrustedSignerClient>,
) -> Result<()> {
    let Some(settings) = state_service_settings else {
        return Ok(());
    };

    if !settings.auto_verify {
        info!(
            target: "neo",
            "state service verification disabled (auto_verify=false)"
        );
        return Ok(());
    }

    if wallet_provider.is_none() {
        bail!("state root verification requires a wallet provider");
    }
    let signer = signer.context("state root verification requires the unified signer service")?;

    system
        .register_wallet_changed_handler(Arc::new(StateServiceVerification::new(
            system.store(),
            system.settings().clone(),
            signer,
        )) as Arc<dyn WalletChangedHandler + Send + Sync>)
        .map_err(|e| anyhow::anyhow!(e.to_string()))
        .context("failed to register state verification handler")?;

    info!(target: "neo", "state service verification enabled");
    Ok(())
}

pub(crate) fn maybe_enable_dbft_consensus(
    dbft_settings: &Option<DbftSettings>,
    protocol_settings: &ProtocolSettings,
    system: &Arc<NeoSystem>,
    wallet_provider: Option<&Arc<NodeWalletProvider>>,
) -> Result<()> {
    let Some(settings) = dbft_settings else {
        return Ok(());
    };

    if settings.ignore_recovery_logs {
        bail!("dBFT requires recovery logs; IgnoreRecoveryLogs is unsafe");
    }
    if settings.recovery_logs.trim().is_empty() {
        bail!("dBFT requires a non-empty durable recovery path");
    }
    if settings.network != protocol_settings.network {
        bail!(
            "dBFT network mismatch: configured 0x{:08x}, expected 0x{:08x}",
            settings.network,
            protocol_settings.network
        );
    }

    let provider = wallet_provider.context(
        "dBFT validator mode requires a wallet provider; refusing to start a node that cannot produce blocks",
    )?;
    let wallet = provider.get_wallet().context(
        "dBFT validator mode requires a loaded wallet; refusing to start a node that cannot produce blocks",
    )?;
    ensure_wallet_can_validate(system, &wallet).map_err(anyhow::Error::msg)?;

    let controller = Arc::new(DbftConsensusController::new(
        system.clone(),
        settings.clone(),
    ));
    add_service::<DbftConsensusController, _>(
        system,
        Arc::clone(&controller),
        "dBFT consensus service",
    )?;
    system
        .register_wallet_changed_handler(controller as Arc<dyn WalletChangedHandler + Send + Sync>)
        .map_err(|e| anyhow::anyhow!(e.to_string()))
        .context("failed to register dBFT wallet handler")?;

    info!(
        target: "neo",
        auto_start = settings.auto_start,
        recovery_logs = %settings.recovery_logs,
        "dBFT consensus enabled"
    );
    if !settings.auto_start {
        info!(
            target: "neo",
            "dBFT auto_start disabled; consensus will not start automatically"
        );
    }

    Ok(())
}

/// Registers `service` under `T`, reporting a failure as `failed to register {what}`.
fn add_service<T, S>(system: &Arc<NeoSystem>, service: S, what: &str) -> Result<()>
where
    T: Any + Send + Sync + 'static,
    S: Into<Arc<T>>,
{
    system
        .add_service::<T, _>(service)
        .map_err(|e| anyhow::anyhow!(e.to_string()))
        .with_context(|| format!("failed to register {what}"))
}

/// Whether the optional `feature` is configured for the node's network. A
/// mismatch only disables the feature and is logged.
fn network_matches(configured: u32, protocol_settings: &ProtocolSettings, feature: &str) -> bool {
    if configured == protocol_settings.network {
        return true;
    }
    warn!(
        target: "neo",
        configured = format_args!("0x{:08x}", configured),
        expected = format_args!("0x{:08x}", protocol_settings.network),
        "{} network mismatch; skipping",
        feature
    );
    false
}

/// Opens the store of `feature` at `store_path`, creating its parent directory.
fn open_feature_store(
    system: &Arc<NeoSystem>,
    store_path: &Path,
    feature: &str,
) -> Result<Arc<dyn Store>> {
    if let Some(parent) = store_path.parent() {
        fs::create_dir_all(parent).with_context(|| {
            format!(
                "failed to create {} directory {}",
                feature,
                parent.display()
            )
        })?;
    }
    let path = store_path
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("{feature} path is not valid UTF-8"))?;
    system
        .store_provider()
        .get_store(path)
        .map_err(|e| anyhow::anyhow!(e.to_string()))
        .with_context(|| format!("failed to open {feature} store"))
}

/// Registers `handler` for both persistence phases of every block: committing
/// (state still in the cache) and committed.
fn register_block_persistence_handler<T>(
    system: &Arc<NeoSystem>,
    handler: &Arc<T>,
    feature: &str,
) -> Result<()>
where
    T: CommittingHandler + CommittedHandler + Send + Sync + 'static,
{
    system
        .register_committing_handler(
            Arc::clone(handler) as Arc<dyn CommittingHandler + Send + Sync>
        )
        .map_err(|e| anyhow::anyhow!(e.to_string()))
        .with_context(|| format!("failed to register {feature} committing handler"))?;
    system
        .register_committed_handler(Arc::clone(handler) as Arc<dyn CommittedHandler + Send + Sync>)
        .map_err(|e| anyhow::anyhow!(e.to_string()))
        .with_context(|| format!("failed to register {feature} committed handler"))
}

pub(crate) fn maybe_enable_application_logs(
    node_config: &NodeConfig,
    protocol_settings: &ProtocolSettings,
    system: &Arc<NeoSystem>,
) -> Result<Option<Arc<ApplicationLogsService>>> {
    let Some(settings) = node_config.application_logs_settings(protocol_settings)? else {
        return Ok(None);
    };

    if !network_matches(settings.network, protocol_settings, "ApplicationLogs") {
        return Ok(None);
    }

    let store_path = resolve_application_logs_store_path(&settings);
    let store = open_feature_store(system, &store_path, "ApplicationLogs")?;

    let service = Arc::new(ApplicationLogsService::new(settings.clone(), store));
    add_service::<ApplicationLogsService, _>(
        system,
        Arc::clone(&service),
        "ApplicationLogs service",
    )?;
    register_block_persistence_handler(system, &service, "ApplicationLogs")?;

    info!(
        target: "neo",
        path = %store_path.display(),
        debug = settings.debug,
        "ApplicationLogs enabled"
    );

    Ok(Some(service))
}

pub(crate) fn maybe_enable_tokens_tracker(
    node_config: &NodeConfig,
    protocol_settings: &ProtocolSettings,
    system: &Arc<NeoSystem>,
) -> Result<Option<Arc<TokensTrackerService>>> {
    let Some(settings) = node_config.tokens_tracker_settings(protocol_settings)? else {
        return Ok(None);
    };

    if !network_matches(settings.network, protocol_settings, "TokensTracker") {
        return Ok(None);
    }

    let store_path = resolve_tokens_tracker_store_path(&settings);
    let store = open_feature_store(system, &store_path, "TokensTracker")?;

    let tracker = Arc::new(TokensTracker::new(
        settings.clone(),
        store.clone(),
        system.clone(),
    ));
    register_block_persistence_handler(system, &tracker, "TokensTracker")?;

    let service = Arc::new(TokensTrackerService::new(settings.clone(), store));
    add_service::<TokensTrackerService, _>(system, Arc::clone(&service), "TokensTracker service")?;

    info!(
        target: "neo",
        path = %store_path.display(),
        trackers = ?settings.enabled_trackers,
        history = settings.track_history,
        "TokensTracker enabled"
    );

    Ok(Some(service))
}

pub(crate) fn maybe_enable_oracle_service(
    node_config: &NodeConfig,
    protocol_settings: &ProtocolSettings,
    system: &Arc<NeoSystem>,
) -> Result<Option<Arc<OracleService>>> {
    if !node_config.rpc.enabled {
        warn!(
            target: "neo",
            "OracleService requires RPC server; skipping"
        );
        return Ok(None);
    }

    let Some(settings) = node_config.oracle_service_settings(protocol_settings)? else {
        return Ok(None);
    };

    if !network_matches(settings.network, protocol_settings, "OracleService") {
        return Ok(None);
    }

    let service = Arc::new(
        OracleService::new(settings.clone(), system.clone())
            .map_err(|e| anyhow::anyhow!(e.to_string()))?,
    );
    service.set_self_ref();

    add_service::<OracleService, _>(system, Arc::clone(&service), "OracleService")?;
    system
        .register_committing_handler(
            Arc::clone(&service) as Arc<dyn CommittingHandler + Send + Sync>
        )
        .map_err(|e| anyhow::anyhow!(e.to_string()))
        .context("failed to register OracleService committing handler")?;
    system
        .register_wallet_changed_handler(
            Arc::clone(&service) as Arc<dyn WalletChangedHandler + Send + Sync>
        )
        .map_err(|e| anyhow::anyhow!(e.to_string()))
        .context("failed to register OracleService wallet handler")?;

    info!(
        target: "neo",
        auto_start = settings.auto_start,
        nodes = settings.nodes.len(),
        "OracleService enabled"
    );

    Ok(Some(service))
}
