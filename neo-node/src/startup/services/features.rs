use crate::config::{
    DbftSettings, NodeConfig, legacy_tokens_tracker_store_path,
    resolve_application_logs_store_path, resolve_state_reads_store_path,
    resolve_tokens_tracker_store_path,
};
use crate::consensus::{DbftConsensusController, build_consensus_signer};
use crate::keystore::wallet_provider::NodeWalletProvider;
use anyhow::{Context, Result, bail};
use neo_execution::native::ContractManagement;
use neo_keystore::signing::TrustedSignerClient;
use neo_oracle::OracleService;
use neo_protocol::ProtocolSettings;
use neo_rpc_server::application_logs::ApplicationLogsService;
use neo_rpc_server::tokens_tracker::{TokensTracker, TokensTrackerService};
use neo_storage::persistence::Store;
use neo_system::events::handlers::{CommittedHandler, CommittingHandler, WalletChangedHandler};
use neo_system::state_service::StateServiceSettings;
use neo_system::{NeoSystem, StateReadsConfig, StateServiceVerification};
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

    // The verifier is itself registered in this system. A strong reference
    // here keeps the signing journal open after a clean node shutdown.
    let waiter_system = Arc::downgrade(system);
    let verifier = StateServiceVerification::new(system.store(), system.settings().clone(), signer)
        .with_root_waiter(Arc::new(move |height| {
            waiter_system
                .upgrade()
                .ok_or_else(|| neo_system::state_service::StateVerificationError {
                    message: "state root service has stopped".into(),
                })?
                .wait_until_state_root_height(height, std::time::Duration::from_secs(30))
                .map(|_| ())
                .map_err(|e| neo_system::state_service::StateVerificationError {
                    message: e.to_string(),
                })
        }));
    let verifier = Arc::new(verifier);
    add_service::<StateServiceVerification, _>(
        system,
        Arc::clone(&verifier),
        "state root verifier",
    )?;
    system
        .register_wallet_changed_handler(verifier as Arc<dyn WalletChangedHandler + Send + Sync>)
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
    signer_runtime: Option<&Arc<crate::keystore::signing_provider::NodeSignerRuntime>>,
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

    let signer = build_consensus_signer(system, settings, signer_runtime, wallet_provider)?;
    let recovery_path = Path::new(settings.recovery_logs.trim());
    if !recovery_path.is_file()
        && let Some(writers) = system.get_service::<crate::startup::writers::StorageWriters>()?
    {
        writers.acquire(recovery_path, "dBFT recovery")?;
    }
    let controller = Arc::new(DbftConsensusController::new_with_signer(
        system.clone(),
        settings.clone(),
        signer,
    ));
    if settings.auto_start {
        controller.start();
    }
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
    if let Some(parent) = store_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent).with_context(|| {
            format!(
                "failed to create {} directory {}",
                feature,
                parent.display()
            )
        })?;
    }
    if let Some(writers) = system.get_service::<crate::startup::writers::StorageWriters>()? {
        writers.acquire(store_path, feature)?;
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

    let service = Arc::new(
        ApplicationLogsService::try_new(settings.clone(), store)
            .context("failed to read ApplicationLogs startup cursor")?,
    );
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

    let store_path = resolve_tokens_tracker_store_path(&settings)?;
    if system.store_provider().name() == "MdbxStore"
        && let Some(legacy) = legacy_tokens_tracker_store_path(&settings, &store_path)?
    {
        warn!(
            target: "neo",
            legacy = %legacy.display(),
            expected = %store_path.display(),
            network = format_args!("{:08X}", settings.network),
            "TokensTracker disabled because an older index has no network ID. Verify its network offline before migrating or rebuilding the index"
        );
        return Ok(None);
    }
    let store = open_feature_store(system, &store_path, "TokensTracker")?;

    let tracker = Arc::new(
        TokensTracker::open(settings.clone(), store.clone(), system.clone())
            .map_err(anyhow::Error::msg)
            .context("cannot inspect the token index before startup")?,
    );
    register_block_persistence_handler(system, &tracker, "TokensTracker")?;

    let service = Arc::new(TokensTrackerService::with_runtime(
        settings.clone(),
        store,
        tracker,
    ));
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

pub(crate) fn maybe_enable_state_reads(
    node_config: &NodeConfig,
    protocol_settings: &ProtocolSettings,
    system: &Arc<NeoSystem>,
) -> Result<bool> {
    let Some(section) = node_config
        .state_reads
        .as_ref()
        .filter(|section| section.enabled)
    else {
        return Ok(false);
    };

    let network = section.network.unwrap_or(protocol_settings.network);
    if !network_matches(network, protocol_settings, "StateReads") {
        return Ok(false);
    }

    let defaults = StateReadsConfig::default();
    let config = StateReadsConfig {
        max_cached_blocks: section
            .max_cached_blocks
            .unwrap_or(defaults.max_cached_blocks),
        max_cached_bytes: section
            .max_cached_bytes
            .unwrap_or(defaults.max_cached_bytes),
        retention_blocks: section.retention_blocks.filter(|&w| w > 0),
    };
    let service = system.state_reads();
    service.set_config(config);

    let persist = section.persist.unwrap_or(true);
    if persist {
        let store_path =
            resolve_state_reads_store_path(section.path.as_deref(), protocol_settings.network);
        let store = open_feature_store(system, &store_path, "StateReads")?;
        service.set_persistent_store(store);
        info!(
            target: "neo",
            path = %store_path.display(),
            max_cached_blocks = config.max_cached_blocks,
            "StateReads enabled with durable feature store"
        );
    } else {
        info!(
            target: "neo",
            max_cached_blocks = config.max_cached_blocks,
            "StateReads enabled (memory cache only)"
        );
    }

    // Enable only after config and persistent store are attached so persistence
    // never starts collecting before retention limits are applied.
    service.set_enabled(true);
    Ok(true)
}

pub(crate) fn maybe_enable_oracle_service(
    node_config: &NodeConfig,
    protocol_settings: &ProtocolSettings,
    system: &Arc<NeoSystem>,
) -> Result<Option<Arc<OracleService>>> {
    if !node_config.rpc.enabled {
        if node_config
            .oracle_service
            .as_ref()
            .is_some_and(|s| s.enabled)
        {
            warn!(target: "neo", "OracleService requires RPC server; skipping");
        }
        return Ok(None);
    }

    let Some(settings) = node_config.oracle_service_settings(protocol_settings)? else {
        return Ok(None);
    };

    if !network_matches(settings.network, protocol_settings, "OracleService") {
        return Ok(None);
    }

    let mut service = OracleService::new(settings.clone(), system.clone())
        .map_err(|e| anyhow::anyhow!(e.to_string()))?;
    if node_config.role == Some(crate::config::NodeRole::Oracle)
        && let Some(key) = node_config.role_key()?
    {
        service = service
            .with_account(neo_execution::Contract::create_signature_contract(key).script_hash());
    }
    let service = Arc::new(service);
    service.set_self_ref();
    if let Some(storage_dir) = node_config.storage_path() {
        let journal_path = std::path::Path::new(&storage_dir).join("oracle_pending.jsonl");
        match service.enable_pending_journal(&journal_path) {
            Ok(recovered) => info!(
                target: "neo",
                path = %journal_path.display(),
                recovered,
                "Oracle pending-request journal enabled"
            ),
            Err(err) => warn!(
                target: "neo",
                path = %journal_path.display(),
                error = %err,
                "failed to enable Oracle pending-request journal"
            ),
        }
    }

    add_service::<OracleService, _>(system, Arc::clone(&service), "OracleService")?;

    info!(
        target: "neo",
        auto_start = settings.auto_start,
        nodes = settings.nodes.len(),
        "OracleService enabled"
    );

    Ok(Some(service))
}

struct ColdSegmentHeightTracker {
    store: Arc<dyn Store>,
    last_active_segment: std::sync::atomic::AtomicU32,
    auto_prune_keep_blocks: Option<u32>,
}

impl ColdSegmentHeightTracker {
    fn new(
        store: Arc<dyn Store>,
        initial_active_segment: u32,
        auto_prune_keep_blocks: Option<u32>,
    ) -> Self {
        Self {
            store,
            last_active_segment: std::sync::atomic::AtomicU32::new(initial_active_segment),
            auto_prune_keep_blocks,
        }
    }
}

fn parse_auto_prune_keep_blocks(raw: Option<&str>) -> Option<u32> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() {
        return None;
    }
    match trimmed.parse::<u32>() {
        Ok(0) => None,
        Ok(blocks) => Some(blocks),
        Err(err) => {
            warn!(
                target: "neo",
                value = trimmed,
                error = %err,
                "invalid NEO_PRUNE_KEEP_BLOCKS; automatic online pruning disabled"
            );
            None
        }
    }
}

impl CommittedHandler for ColdSegmentHeightTracker {
    fn needs_runtime_block_cache_on_commit(&self) -> bool {
        false
    }

    fn blockchain_committed_handler(
        &self,
        _system: Option<&NeoSystem>,
        block: &neo_protocol::payloads::Block,
    ) {
        let Some((_, active_segment)) = self.store.cold_segment_watermark() else {
            return;
        };
        let prev = self
            .last_active_segment
            .load(std::sync::atomic::Ordering::Acquire);
        if active_segment > prev {
            let height = block.index();
            for seg in prev..active_segment {
                if let Err(err) = self.store.record_cold_segment_max_height(seg, height) {
                    warn!(
                        target: "neo",
                        segment_id = seg,
                        height,
                        error = %err,
                        "failed to record cold static segment max block height"
                    );
                    return;
                }
            }
            self.last_active_segment
                .store(active_segment, std::sync::atomic::Ordering::Release);
            if let Some(keep_blocks) = self.auto_prune_keep_blocks
                && height > keep_blocks
            {
                let keep_from = height - keep_blocks;
                match self
                    .store
                    .prune_cold_ledger_segments_before_height(keep_from)
                {
                    Ok((0, _)) => {}
                    Ok((removed, reclaimed)) => info!(
                        target: "neo",
                        removed,
                        reclaimed_bytes = reclaimed,
                        keep_from_height = keep_from,
                        "online ColdLedgerOnly history pruning reclaimed sealed segments"
                    ),
                    Err(err) => warn!(
                        target: "neo",
                        keep_from_height = keep_from,
                        error = %err,
                        "online ColdLedgerOnly history pruning skipped"
                    ),
                }
            }
        }
    }
}

/// Registers the zero-overhead rollover tracker that records inclusive maximum
/// block heights into `static/seg_heights.meta` for `MDBX + StaticFileStore` nodes
/// and optionally triggers online sliding-window pruning when `NEO_PRUNE_KEEP_BLOCKS` is set.
pub(crate) fn maybe_enable_cold_segment_height_tracker(system: &Arc<NeoSystem>) -> Result<()> {
    let store = system.store();
    let Some((_, active_segment)) = store.cold_segment_watermark() else {
        return Ok(());
    };
    let auto_prune_keep_blocks =
        parse_auto_prune_keep_blocks(std::env::var("NEO_PRUNE_KEEP_BLOCKS").ok().as_deref());
    if let Some(keep_blocks) = auto_prune_keep_blocks {
        info!(
            target: "neo",
            keep_blocks,
            "automatic online ColdLedgerOnly segment pruning armed"
        );
    }
    let tracker = Arc::new(ColdSegmentHeightTracker::new(
        store,
        active_segment,
        auto_prune_keep_blocks,
    ));
    system
        .register_committed_handler(tracker as Arc<dyn CommittedHandler + Send + Sync>)
        .map_err(|e| anyhow::anyhow!(e.to_string()))
        .context("failed to register cold segment height tracker")?;
    Ok(())
}

#[cfg(all(test, feature = "mdbx"))]
mod cold_segment_tracker_tests {
    use super::*;
    use neo_storage::persistence::providers::mdbx::{MdbxConfig, MdbxStore, TieringPolicy};
    use neo_storage::persistence::storage::StorageConfig;

    #[test]
    fn cold_segment_tracker_records_rollover_into_real_mdbx_store() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cfg = MdbxConfig::from_storage_config(StorageConfig {
            path: dir.path().to_path_buf(),
            ..Default::default()
        })
        .with_tiering(TieringPolicy::ColdLedgerOnly {
            cold_ledger_min_bytes: 64,
        });
        let store = Arc::new(MdbxStore::open(&cfg).expect("open mdbx"));

        // Pretend we started on segment 0, then trigger commit check at height 42.
        let tracker = ColdSegmentHeightTracker::new(Arc::clone(&store) as Arc<dyn Store>, 0, None);
        let mut block = neo_protocol::payloads::Block::new();
        block.header.set_index(42);
        tracker.blockchain_committed_handler(None, &block);
        assert_eq!(store.cold_segment_watermark(), (0, 0));
        assert!(!dir.path().join("static").join("seg_heights.meta").exists());

        // Trigger rollover manually via a real small-segment store with auto-prune enabled.
        drop(tracker);
        drop(store);

        assert_eq!(parse_auto_prune_keep_blocks(None), None);
        assert_eq!(parse_auto_prune_keep_blocks(Some("0")), None);
        assert_eq!(parse_auto_prune_keep_blocks(Some("bad")), None);
        assert_eq!(parse_auto_prune_keep_blocks(Some("200")), Some(200));

        let dir2 = tempfile::tempdir().expect("tempdir2");
        let mut cfg2 = MdbxConfig::from_storage_config(StorageConfig {
            path: dir2.path().to_path_buf(),
            ..Default::default()
        })
        .with_tiering(TieringPolicy::ColdLedgerOnly {
            cold_ledger_min_bytes: 32,
        });
        cfg2.static_file.segment_max_bytes = 128;
        let store2 = Arc::new(MdbxStore::open(&cfg2).expect("open small-seg mdbx"));
        let tracker2 =
            ColdSegmentHeightTracker::new(Arc::clone(&store2) as Arc<dyn Store>, 0, Some(50));

        use neo_storage::types::StorageKey;
        let mut ledger_key = [0u8; 37];
        ledger_key[..4].copy_from_slice(&(-4i32).to_le_bytes());
        ledger_key[4] = 0x05;
        let sk1 = StorageKey::new(-4, ledger_key[4..].to_vec());
        let mut suffix2 = ledger_key[4..].to_vec();
        suffix2[1] = 1;
        let sk2 = StorageKey::new(-4, suffix2);
        let big = vec![0x77u8; 100];
        let mut entries = [(&sk1, Some(big.as_slice())), (&sk2, Some(big.as_slice()))];
        store2
            .commit_tracked_entries(&mut entries, None)
            .expect("supports direct commit")
            .expect("commit ok");
        assert!(store2.cold_segment_watermark().1 >= 1);
        // Rollover at height 99 with keep_blocks=50 -> keep_from=49 leaves seg 0 (max 99) intact.
        block.header.set_index(99);
        tracker2.blockchain_committed_handler(None, &block);
        assert!(dir2.path().join("static").join("seg_heights.meta").exists());
        assert_eq!(store2.cold_segment_watermark().0, 0);

        // Second rollover at height 200 with keep_blocks=50 -> keep_from=150 prunes seg 0 (max 99)!
        let mut suffix3 = ledger_key[4..].to_vec();
        suffix3[1] = 2;
        let sk3 = StorageKey::new(-4, suffix3);
        let mut entries2 = [(&sk3, Some(big.as_slice()))];
        store2
            .commit_tracked_entries(&mut entries2, None)
            .expect("supports direct commit")
            .expect("commit ok");
        block.header.set_index(200);
        tracker2.blockchain_committed_handler(None, &block);
        assert!(
            store2.cold_segment_watermark().0 >= 1,
            "auto-prune must reclaim seg 0 once tip - keep_blocks exceeds its recorded max height"
        );
    }
}
