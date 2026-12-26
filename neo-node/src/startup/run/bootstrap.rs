//! Startup banner, bootstrap mode selection, storage, and system init.

use super::offline::check_onchain_hardfork_sentinel;
use super::*;

pub(super) fn log_startup_banner(
    protocol_settings: &ProtocolSettings,
    node_config: &NodeConfig,
    storage_path: Option<&str>,
    backend_name: Option<&str>,
) {
    info!(
        target: "neo",
        seeds = ?protocol_settings.seed_list,
        network_magic = format_args!("0x{:08x}", protocol_settings.network),
        listen_port = node_config.p2p.listen_port,
        storage = storage_path.unwrap_or("<none>"),
        backend = backend_name.unwrap_or("memory"),
        "using protocol settings"
    );
    info!(
        target: "neo",
        build = %build_feature_summary(),
        "build profile"
    );
}

pub(super) fn resolve_bootstrap_sync_modes(
    cli: &NodeCli,
    node_config: &NodeConfig,
    backend_name: Option<&str>,
    storage_path: Option<&str>,
) -> Result<(bool, bool)> {
    // NGD data-package fast sync (`--fast-sync` or `[fast_sync] enabled`):
    // an automatic fetch → verify → import bootstrap that runs before P2P
    // starts. An explicit `--import-acc` path takes precedence (the operator
    // already supplied a package).
    let custom_fast_sync_url = node_config
        .fast_sync
        .url
        .as_deref()
        .is_some_and(|u| !u.trim().is_empty());
    let fresh_storage = storage_path.is_some_and(crate::sync::fast_sync::storage_dir_is_fresh);
    let auto_fast_sync = node_config.fast_sync.auto
        && fresh_storage
        && !cli.no_fast_sync
        && matches!(
            node_config.network.network_magic,
            Some(
                neo_primitives::constants::MAINNET_MAGIC | neo_primitives::constants::TESTNET_MAGIC
            )
        );
    let fast_sync_requested = !cli.no_fast_sync
        && (cli.fast_sync
            || node_config.fast_sync.enabled
            || custom_fast_sync_url
            || auto_fast_sync)
        && cli.import_acc.is_none()
        && cli.import_ncsp.is_none();
    if auto_fast_sync && fast_sync_requested {
        tracing::info!(
            target: "neo::fast_sync",
            storage = storage_path.unwrap_or(""),
            catalog = %crate::sync::fast_sync::effective_fast_sync_url(
                &node_config.fast_sync,
                node_config
                    .network
                    .network_magic
                    .unwrap_or(neo_primitives::constants::MAINNET_MAGIC),
            ),
            "fresh storage directory; starting automatic fast sync"
        );
    }
    if fast_sync_requested {
        let backend = backend_name.unwrap_or("memory");
        if backend.eq_ignore_ascii_case("memory") {
            bail!("fast sync requires a persistent storage backend (mdbx; configured '{backend}')");
        }
        if storage_path.is_none() {
            bail!("fast sync requires a storage path (--storage or [storage.path])");
        }
    }

    // NeoFS archive block sync (`--neofs-sync` or `[neofs_sync] enabled`):
    // the same pre-P2P bootstrap shape as fast sync, streaming the archive
    // container's block objects instead of an NGD data package.
    let neofs_sync_requested = (cli.neofs_sync || node_config.neofs_sync.enabled)
        && cli.import_acc.is_none()
        && cli.import_ncsp.is_none();
    if neofs_sync_requested {
        let backend = backend_name.unwrap_or("memory");
        if backend.eq_ignore_ascii_case("memory") {
            bail!(
                "NeoFS sync requires a persistent storage backend (mdbx; configured '{backend}')"
            );
        }
        if storage_path.is_none() {
            bail!("NeoFS sync requires a storage path (--storage or [storage.path])");
        }
    }

    if cli.import_only
        && cli.import_acc.is_none()
        && cli.import_ncsp.is_none()
        && !fast_sync_requested
        && !neofs_sync_requested
    {
        bail!(
            "--import-only requires --import-acc, --import-ncsp, --fast-sync, --fast-sync-url, or --neofs-sync"
        );
    }

    Ok((fast_sync_requested, neofs_sync_requested))
}

pub(super) fn prepare_storage_provider(
    backend_name: Option<&str>,
    storage_path: Option<&str>,
    storage_config: StorageConfig,
    protocol_settings: &ProtocolSettings,
    read_only_storage: bool,
    prefer_high_throughput: bool,
) -> Result<Option<Arc<dyn StoreProvider>>> {
    let store_provider =
        select_store_provider_with_profile(backend_name, storage_config, prefer_high_throughput)?;
    if let (Some(_provider), Some(path)) = (&store_provider, storage_path) {
        // An unmarked directory receives the marker of the configured network
        // below, so the store itself has to confirm that network first.
        if !std::path::Path::new(path)
            .join(crate::startup::config::NETWORK_METADATA_FILE)
            .exists()
        {
            check_storage_genesis(path, protocol_settings)?;
        }
        // The marker files are only written into a directory that exists, and
        // they are what tells a later boot which network the data belongs to.
        // Creating the directory first marks a first boot too, instead of
        // leaving the store unmarked until it is opened a second time.
        if !read_only_storage {
            std::fs::create_dir_all(path)
                .with_context(|| format!("failed to create storage directory {path}"))?;
        }
        check_storage_network(path, protocol_settings.network, read_only_storage)?;
        let backend_label = backend_name.unwrap_or("unknown");
        crate::ops::schema_version::check_or_write_schema_metadata(
            std::path::Path::new(path),
            backend_label,
            read_only_storage,
        )?;
    }
    if store_provider.is_some() && storage_path.is_none() {
        let backend = backend_name.unwrap_or("unknown");
        bail!("storage backend '{backend}' requires a data path (--storage or [storage.path])");
    }
    Ok(store_provider.map(Arc::from))
}

pub(super) fn initialize_neo_system(
    node_config: &NodeConfig,
    protocol_settings: &ProtocolSettings,
    store_provider: Option<Arc<dyn StoreProvider>>,
    storage_path: Option<String>,
    state_service_settings: Option<StateServiceSettings>,
) -> Result<Arc<NeoSystem>> {
    // Genesis must be persisted after ApplicationLogs and TokensTracker are
    // registered. Construction used to persist it immediately, and the .acc
    // import then skipped height 0, so those plugins never saw the genesis block.
    //
    if node_config.storage_prefetch_deprecated_enabled() {
        warn!(
            target: "neo",
            "[storage.prefetch] is deprecated and ignored; the layered ReadCache has been removed in favor of MDBX mmap and HotKeyCache"
        );
    }
    let force_full_verify = std::env::var("NEO_VERIFY_FULL_CHAIN_ON_STARTUP")
        .is_ok_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes"));
    let unclean_marker = storage_path.as_deref().is_some_and(|dir| {
        let p = std::path::Path::new(dir);
        p.join(crate::ops::crash_recovery::RUNNING_LOCK_FILE)
            .exists()
            || p.join(crate::ops::crash_recovery::CRASH_LATEST_FILE)
                .exists()
    });
    let use_full_chain = should_force_full_chain_hydration(force_full_verify, unclean_marker);
    let hydration_mode = if use_full_chain {
        "full_chain"
    } else {
        "trailing_window"
    };
    let system = if use_full_chain {
        NeoSystem::new_with_state_service_deferring_genesis(
            protocol_settings.clone(),
            store_provider,
            storage_path,
            state_service_settings,
        )
    } else {
        NeoSystem::new_with_state_service_deferring_genesis_fast_hydration(
            protocol_settings.clone(),
            store_provider,
            storage_path,
            state_service_settings,
        )
    }
    .map_err(|e| anyhow::anyhow!(e.to_string()))
    .context("failed to initialise NeoSystem")?;
    if unclean_marker && !use_full_chain {
        warn!(
            target: "neo",
            hydration_mode,
            "previous unclean exit marker detected; using trailing_window fast hydration \
             (set NEO_VERIFY_FULL_CHAIN_ON_STARTUP=1 to force full-chain verification)"
        );
    }
    info!(
        target: "neo",
        hydration_mode,
        force_full_verify,
        unclean_marker,
        "ledger hydration mode selected"
    );
    let execution_mode: ExecutionMode = node_config
        .execution
        .mode
        .parse()
        .map_err(anyhow::Error::msg)?;
    system.set_execution_mode(execution_mode);
    // Observation-only profiling: it feeds the MPT and native hook telemetry
    // families and never changes an execution or consensus result.
    system.set_execution_profiling(node_config.execution.profiling);
    // Unified DAG-partitioned Block-STM scheduler: commit order and every
    // result stay bit-identical to the canonical serial loop. Off unless configured.
    system.set_block_stm_execution(node_config.execution.parallel_enabled);
    info!(
        target: "neo",
        execution_mode = execution_mode.as_str(),
        execution_profiling = node_config.execution.profiling,
        execution_parallel = node_config.execution.parallel_enabled,
        "transaction execution engine selected"
    );
    configure_live_reference_roots(&system)
        .context("failed to configure live state-root validation")?;

    validate_contract_management_integrity(&system)
        .context("contract management storage integrity check failed")?;
    check_onchain_hardfork_sentinel(&system)?;

    apply_mempool_policy(node_config, &system);
    Ok(system)
}

fn should_force_full_chain_hydration(force_full_verify: bool, _unclean_marker: bool) -> bool {
    // MDBX copy-on-write transactions and append-only StaticFiles preserve
    // historical integrity across abrupt exits, and `TrailingWindow` still
    // verifies genesis plus full hash linkage across the trailing window while
    // `reconcile_previous_boot` handles poison-pill quarantine and JSONL tail
    // repair. Scanning all 16M+ blocks on an unclean marker caused ~15-minute
    // validator downtime and OOM loops under 16 GiB containers; operators can
    // still request a full scan explicitly via `NEO_VERIFY_FULL_CHAIN_ON_STARTUP=1`.
    force_full_verify
}

#[cfg(test)]
mod tests {
    use super::should_force_full_chain_hydration;

    #[test]
    fn unclean_marker_alone_keeps_trailing_window_fast_hydration() {
        assert!(!should_force_full_chain_hydration(false, false));
        assert!(!should_force_full_chain_hydration(false, true));
        assert!(should_force_full_chain_hydration(true, false));
        assert!(should_force_full_chain_hydration(true, true));
    }
}
