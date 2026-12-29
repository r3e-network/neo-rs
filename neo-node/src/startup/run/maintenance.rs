//! Genesis, offline maintenance, imports and pre-P2P bootstrap sync.

use super::*;
use crate::config::DbftSettings;
use neo_storage::persistence::Store;

#[cfg(test)]
mod tests;

pub(super) struct IndexServices {
    pub(super) logs: Option<Arc<ApplicationLogsService>>,
    pub(super) tokens: Option<Arc<neo_rpc_server::tokens_tracker::TokensTrackerService>>,
}

/// Attach the receiving profile's indexes before genesis, replay or a raw
/// restore. A cold replacement must resolve the same plugins as a live boot.
pub(super) fn attach_index_services(
    config: &NodeConfig,
    system: &Arc<NeoSystem>,
) -> Result<IndexServices> {
    let settings = system.settings();
    let logs = maybe_enable_application_logs(config, settings, system)
        .context("failed to initialise ApplicationLogs")?;
    let tokens = maybe_enable_tokens_tracker(config, settings, system)
        .context("failed to initialise TokensTracker")?;
    maybe_enable_state_reads(config, settings, system)
        .context("failed to initialise StateReads")?;
    Ok(IndexServices { logs, tokens })
}

/// Check the destination without persisting genesis or repairing any indexes.
pub(super) fn check_pinned_destination(
    system: &Arc<NeoSystem>,
    role: Option<NodeRole>,
) -> Result<()> {
    crate::keystore::watermark_reconcile::check_required_indexes(system, role)?;
    crate::keystore::watermark_reconcile::prepare_required_indexes(system, None)
}

/// The indexed importer restores only attached services. Do not silently
/// drop a requested index if startup skipped it (e.g. a legacy token store).
pub(super) fn check_indexed_services(config: &NodeConfig, system: &NeoSystem) -> Result<()> {
    use neo_rpc_server::tokens_tracker::TokensTrackerService;

    let indexes = crate::sync::ncsp::indexed::PluginIndexes::resolve(config, system.settings())?;
    if indexes.logs.is_some() {
        system
            .get_service::<ApplicationLogsService>()?
            .context("ApplicationLogs is enabled but unavailable for indexed NCSP")?;
    }
    if indexes.tracker.is_some() {
        system.get_service::<TokensTrackerService>()?
            .context("TokensTracker is enabled but unavailable for indexed NCSP. Check the network and legacy index path")?;
    }
    if config.state_reads.as_ref().is_some_and(|s| s.enabled) {
        let reads = system.state_reads();
        if !reads.is_enabled() || !reads.has_persistent_store() {
            bail!("StateReads is enabled but persistent storage is unavailable for indexed NCSP");
        }
    }
    Ok(())
}

pub(super) fn offline_maintenance(cli: &NodeCli) -> bool {
    cli.backup_dir.is_some()
        || crate::env::is_set("NEO_REWRITE_PERSIST_VMSTATE")
        || crate::env::is_set("NEO_REWRITE_GAS_EXCEPTION")
        || crate::env::is_set("NEO_EXIT_AFTER_GENESIS")
}

/// Offline maintenance runs before the consensus actor opens its recovery store.
/// Never create a fresh database over a file-mode recovery context.
fn open_backup_recovery_store(
    system: &NeoSystem,
    settings: Option<&DbftSettings>,
) -> Result<Option<Arc<dyn Store>>> {
    let Some(settings) = settings.filter(|s| !s.ignore_recovery_logs) else {
        return Ok(None);
    };
    let path = settings.recovery_logs.trim();
    let dir = std::path::Path::new(path);
    if path.is_empty() || !dir.try_exists()? {
        return Ok(None);
    }
    let data = dir.join("mdbx.dat");
    let is_dir = dir.is_dir();
    if !is_dir || !data.try_exists()? {
        if !is_dir || dir.join("consensus.context").try_exists()? {
            bail!(
                "file-based dBFT recovery cannot be included in an MDBX backup; preserve the context separately"
            );
        }
        return Ok(None);
    }
    if settings.network != system.settings().network {
        bail!("dBFT recovery network does not match the ledger");
    }
    let metadata = data.metadata()?;
    if !metadata.is_file() || metadata.len() == 0 {
        bail!("invalid dBFT recovery mdbx.dat");
    }
    if let Some(writers) = system.get_service::<crate::startup::writers::StorageWriters>()? {
        writers.acquire(dir, "dBFT recovery")?;
    }
    let store = system.store_provider().get_store(path)?;
    if !store.supports_durable_writes() {
        bail!("dBFT recovery requires a durable store");
    }
    Ok(Some(store))
}

pub(super) async fn initialize_chain_and_run_maintenance(
    cli: &NodeCli,
    config: &NodeConfig,
    ncsp_requested: bool,
    system: &Arc<NeoSystem>,
    storage_path: Option<&str>,
    application_logs_service: Option<&ApplicationLogsService>,
    dbft_settings: Option<&DbftSettings>,
) -> Result<bool> {
    let rewrite_vmstate = crate::env::is_set("NEO_REWRITE_PERSIST_VMSTATE");
    let rewrite_gas_exception = crate::env::is_set("NEO_REWRITE_GAS_EXCEPTION");
    let exit_after_genesis = crate::env::is_set("NEO_EXIT_AFTER_GENESIS");
    let explicit_maintenance = rewrite_vmstate || rewrite_gas_exception || exit_after_genesis;
    let interrupted_ncsp = crate::sync::ncsp::has_incomplete_ncsp_import(&system.store());
    if interrupted_ncsp && (!ncsp_requested || explicit_maintenance || cli.backup_dir.is_some()) {
        bail!(
            "storage contains an incomplete or cryptographically rejected NCSP import; \
             re-run with --import-ncsp / --fast-sync before booting or performing maintenance"
        );
    }
    let trust_indexes = config.fast_sync.trust_indexes;
    config.fast_sync.validate_package_pin()?;
    let pinned_restore = if config.fast_sync.package_sha256.is_some() {
        if explicit_maintenance {
            bail!(
                "an NCSP package pin cannot be combined with log rewrites or NEO_EXIT_AFTER_GENESIS"
            );
        }
        let installed =
            crate::sync::fast_sync::check_installed_package_pin(system, &config.fast_sync)?;
        // Backup never imports a file, even with an enabled bootstrap profile.
        if !installed && (!ncsp_requested || cli.backup_dir.is_some()) {
            bail!(
                "the requested NCSP package SHA-256 requires an installed indexed source, --import-ncsp or an explicit fast sync source"
            );
        }
        !installed
    } else {
        false
    };
    if let Some(backup_dir) = cli.backup_dir.as_ref() {
        // Offline backup copies an existing ledger. Running the genesis
        // commit handlers on a missing primary volume could overwrite the
        // last valid cursors in the separately mounted index stores.
        if explicit_maintenance {
            bail!("--backup-dir cannot be combined with a log rewrite or NEO_EXIT_AFTER_GENESIS");
        }
        {
            let snapshot = system.try_read_snapshot()?;
            let ledger = neo_execution::LedgerContract::new();
            let genesis = system.genesis_block().hash();
            if ledger.get_block_hash_by_index(&snapshot, 0)? != Some(genesis)
                || !ledger.contains_block(&snapshot, &genesis)
            {
                bail!(
                    "--backup-dir requires an initialized ledger on this network. Check the primary storage path before backing up"
                );
            }
        }
        let backup = open_backup_recovery_store(system, dbft_settings)
            .context("failed to open dBFT recovery store for offline backup")
            // The provider holds only weak references. Keep this handle alive
            // until create_backup has checkpointed all of the open stores.
            .and_then(|_recovery| {
                let report = crate::sync::backup::create_backup(system, storage_path, backup_dir)
                    .map_err(anyhow::Error::msg)?;
                info!(
                    target: "neo",
                    backup = %report.target.display(),
                    stores = report.stores.len(),
                    block_height_at_start = report.block_height_at_start,
                    block_height_at_end = report.block_height_at_end,
                    "storage backup written; shutting down"
                );
                Ok(())
            });
        shut_down(Arc::clone(system), "after storage backup").await?;
        backup?;
        return Ok(true);
    }

    if (ncsp_requested || config.fast_sync.package_sha256.is_some())
        && trust_indexes
        && !explicit_maintenance
    {
        check_indexed_services(config, system)?;
    }
    // Only the NCSP importer may replace a marked ledger and its indexes.
    // Genesis handlers would otherwise overwrite cursors before verification.
    if !interrupted_ncsp && pinned_restore {
        check_pinned_destination(system, config.role)?;
    } else if !interrupted_ncsp {
        // Maintenance tools may repair an existing ledger, but a fresh ledger
        // still must not initialize against populated optional stores.
        crate::keystore::watermark_reconcile::prepare_required_indexes(
            system,
            config.role.filter(|_| !explicit_maintenance),
        )?;
        system
            .persist_genesis_if_absent()
            .map_err(|e| anyhow::anyhow!(e.to_string()))
            .context("failed to persist genesis block")?;
        if let Some(logs) = application_logs_service {
            logs.flush();
        }
    }
    let _ = crate::keystore::watermark_reconcile::log_startup_watermarks(
        system,
        application_logs_service,
    );

    if rewrite_vmstate || rewrite_gas_exception {
        if rewrite_vmstate {
            let rewritten = application_logs_service
                .map(neo_rpc_server::application_logs::ApplicationLogsService::rewrite_native_persist_break_to_halt)
                .transpose()
                .map_err(|err| anyhow::anyhow!(err))
                .context("failed to rewrite native persist vmstate")?
                .unwrap_or(0);
            info!(
                target: "neo",
                rewritten,
                "rewrote OnPersist/PostPersist vmstate BREAK to HALT"
            );
        }
        if rewrite_gas_exception {
            let rewritten = application_logs_service
                .map(neo_rpc_server::application_logs::ApplicationLogsService::rewrite_fault_exception_messages)
                .transpose()
                .map_err(|err| anyhow::anyhow!(err))
                .context("failed to rewrite fault exception text")?
                .unwrap_or(0);
            info!(
                target: "neo",
                rewritten,
                "rewrote application log fault exceptions to C# text"
            );
        }
        if let Some(logs) = application_logs_service {
            logs.flush();
        }
        shut_down(Arc::clone(system), "after application log rewrite").await?;
        return Ok(true);
    }

    if exit_after_genesis {
        info!(
            target: "neo",
            "genesis persisted and NEO_EXIT_AFTER_GENESIS is set; shutting down"
        );
        shut_down(Arc::clone(system), "after genesis persist").await?;
        return Ok(true);
    }

    if let Some(import_path) = cli.import_ncsp.as_ref().or(cli.import_acc.as_ref()) {
        // Recovery and trusted imports cannot downgrade to the ACC importer
        // even if an auto-detected file changed after preflight.
        if cli.import_ncsp.is_some()
            || trust_indexes
            || interrupted_ncsp
            || crate::sync::ncsp::is_ncsp_file(import_path)?
        {
            let settings = config.fast_sync.clone();
            let summary =
                crate::sync::on_import_worker(system, import_path, move |system, path| {
                    crate::sync::ncsp::import_local(system, path, &settings)
                })
                .await
                .context("failed to verify and import NCSP package")?;
            info!(
                target: "neo",
                via_import_acc = cli.import_acc.is_some(),
                start_height = summary.start_height,
                final_height = summary.final_height,
                traceable_window_start = summary.traceable_window_start,
                traceable_empty_blocks_folded = summary.traceable_empty_blocks_folded,
                traceable_tx_blocks = summary.traceable_tx_blocks,
                epoch_roots_verified = summary.epoch_roots_verified,
                tip_witness_verified = summary.tip_witness_verified,
                elapsed_secs = format_args!("{:.2}", summary.elapsed_secs),
                "NCSP import completed"
            );
        } else {
            let storage = storage_path.map(str::to_owned);
            let summary =
                crate::sync::on_import_worker(system, import_path, move |system, path| {
                    crate::sync::import_acc::import_acc_file(system, path, storage.as_deref())
                })
                .await
                .context("failed to import blocks from .acc file")?;
            import_summary::log_acc_import_summary(&summary);
        }
        if cli.import_only {
            info!(
                target: "neo",
                "import completed and --import-only is set; shutting down"
            );
            shut_down(Arc::clone(system), "after import").await?;
            return Ok(true);
        }
    }

    Ok(false)
}

pub(super) async fn run_pre_p2p_bootstrap_syncs(
    system: &Arc<NeoSystem>,
    node_config: &NodeConfig,
    import_only: bool,
    storage_path: Option<&str>,
    fast_sync_requested: bool,
    neofs_sync_requested: bool,
    temp_state_verifier: bool,
) -> Result<()> {
    let network = system.settings().network;
    if fast_sync_requested {
        use crate::sync::fast_sync::{download_origin, effective_fast_sync_url, run_fast_sync};

        run_fast_sync(
            system,
            &node_config.fast_sync,
            network,
            storage_path,
            temp_state_verifier,
            import_only,
        )
        .await
        .with_context(|| {
            let source = effective_fast_sync_url(&node_config.fast_sync, network);
            format!("fast sync bootstrap failed for {}", download_origin(source))
        })?;
        info!(
            target: "neo",
            "fast sync bootstrap complete"
        );
    }

    if neofs_sync_requested {
        #[cfg(feature = "neofs-sync")]
        {
            crate::sync::neofs_sync::run_neofs_block_sync(system, &node_config.neofs_sync, network)
                .await
                .context("NeoFS archive sync failed")?;
            info!(
                target: "neo",
                "NeoFS archive bootstrap complete"
            );
        }
        #[cfg(not(feature = "neofs-sync"))]
        bail!(
            "NeoFS sync is enabled in the profile but this binary was built without the \
             'neofs-sync' feature (enable it via --features neofs-sync or --features full)"
        );
    }

    Ok(())
}
