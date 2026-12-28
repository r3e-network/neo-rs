//! Startup banner, bootstrap mode selection, storage, and system init.

use super::offline::check_onchain_hardfork_sentinel;
use super::*;
use crate::config::uses_memory;
use crate::startup::writers::StorageWriters;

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

/// Ordinary ACC checkpoints must flush the chain before committing dependent
/// indexes. Preserve the NCSP auto-detection used by the actual importer.
pub(super) fn validate_acc_storage(cli: &NodeCli, backend: Option<&str>) -> Result<()> {
    if uses_memory(backend)
        && let Some(path) = cli.import_acc.as_deref()
        && !crate::sync::ncsp::is_ncsp_file(path)?
    {
        bail!(
            "--import-acc requires persistent storage for .acc checkpoints. Use --backend mdbx --storage <directory> instead of the memory backend"
        );
    }
    Ok(())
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
    let persistent = !uses_memory(backend_name);
    let local_import = cli.import_acc.is_some() || cli.import_ncsp.is_some();
    if cli.import_only && local_import && !persistent {
        tracing::warn!(
            target: "neo::fast_sync",
            "one-shot memory import discards the in-memory ledger on exit. For a durable restore, use --backend mdbx --storage <directory>"
        );
    }
    let neofs_sync_requested = !local_import && (cli.neofs_sync || node_config.neofs_sync.enabled);
    let explicit_fast_sync = crate::startup::cli::explicit_fast_sync(cli, node_config);
    let auto_fast_sync = node_config.fast_sync.auto
        && persistent
        && !neofs_sync_requested
        && !explicit_fast_sync
        && !local_import
        && !cli.no_fast_sync
        && matches!(
            node_config.network.network_magic,
            Some(
                neo_primitives::constants::MAINNET_MAGIC | neo_primitives::constants::TESTNET_MAGIC
            )
        )
        && storage_path.is_some_and(crate::sync::fast_sync::storage_dir_is_fresh);
    let fast_sync_requested = auto_fast_sync || explicit_fast_sync;
    if auto_fast_sync {
        tracing::info!(
            target: "neo::fast_sync",
            storage = storage_path.unwrap_or(""),
            catalog = %crate::sync::fast_sync::download_origin(crate::sync::fast_sync::effective_fast_sync_url(
                &node_config.fast_sync,
                node_config
                    .network
                    .network_magic
                    .unwrap_or(neo_primitives::constants::MAINNET_MAGIC),
            )),
            "fresh storage directory; starting automatic fast sync"
        );
    }
    if fast_sync_requested || neofs_sync_requested {
        let mode = if fast_sync_requested {
            "fast sync"
        } else {
            "NeoFS sync"
        };
        crate::startup::cli::validate_download_storage(mode, backend_name, storage_path)?;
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

pub(super) struct PreparedStorage {
    pub(super) provider: Option<Arc<dyn StoreProvider>>,
    writers: Option<StorageWriters>,
}

pub(super) fn prepare_storage_provider(
    backend_name: Option<&str>,
    storage_path: Option<&str>,
    storage_config: StorageConfig,
    protocol_settings: &ProtocolSettings,
    read_only_storage: bool,
    prefer_high_throughput: bool,
) -> Result<PreparedStorage> {
    let store_provider =
        select_store_provider_with_profile(backend_name, storage_config, prefer_high_throughput)?;
    let mut writers = None;
    if let (Some(_provider), Some(path)) = (&store_provider, storage_path) {
        if !read_only_storage {
            let guard = StorageWriters::default();
            guard.acquire(std::path::Path::new(path), "ledger")?;
            writers = Some(guard);
        }
        // An unmarked directory receives the marker of the configured network
        // below, so the store itself has to confirm that network first.
        if !std::path::Path::new(path)
            .join(crate::startup::config::NETWORK_METADATA_FILE)
            .exists()
        {
            check_storage_genesis(path, protocol_settings)?;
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
    Ok(PreparedStorage {
        provider: store_provider.map(Arc::from),
        writers,
    })
}

pub(super) fn temporary_state_service(path: Option<&str>, network: u32) -> StateServiceSettings {
    StateServiceSettings {
        full_state: false,
        path: std::path::Path::new(path.unwrap_or_default())
            .join("state_root_verify")
            .to_string_lossy()
            .into_owned(),
        network,
        auto_verify: false,
        max_find_result_items: 100,
        exception_policy: neo_primitives::UnhandledExceptionPolicy::StopPlugin,
    }
}

pub(super) fn open_neo_system(
    node_config: &NodeConfig,
    ncsp_import: bool,
    protocol_settings: &ProtocolSettings,
    storage: PreparedStorage,
    storage_path: Option<String>,
    state_service_settings: Option<StateServiceSettings>,
) -> Result<Arc<NeoSystem>> {
    let PreparedStorage {
        provider: store_provider,
        writers,
    } = storage;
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
    let unclean_marker = store_provider.is_some()
        && storage_path.as_deref().is_some_and(|dir| {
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
    let system = if ncsp_import {
        NeoSystem::new_with_state_service_for_ncsp_import(
            protocol_settings.clone(),
            store_provider,
            storage_path,
            state_service_settings,
            use_full_chain,
        )
    } else if use_full_chain {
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
    if let Some(writers) = writers {
        system.add_service::<StorageWriters, _>(writers)?;
    }
    if ncsp_import && crate::sync::ncsp::has_incomplete_ncsp_import(&system.store()) {
        info!(target:"neo", "deferring ledger hydration until interrupted NCSP recovery completes");
        return Ok(system);
    }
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
    Ok(system)
}

pub(super) fn initialize_neo_system(
    node_config: &NodeConfig,
    ncsp_import: bool,
    protocol_settings: &ProtocolSettings,
    storage: PreparedStorage,
    storage_path: Option<String>,
    state_service_settings: Option<StateServiceSettings>,
) -> Result<Arc<NeoSystem>> {
    let system = open_neo_system(
        node_config,
        ncsp_import,
        protocol_settings,
        storage,
        storage_path,
        state_service_settings,
    )?;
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

    // A partial frame stream has no coherent contract table. The importer
    // runs these same checks on the restored state before publication.
    if !ncsp_import || !crate::sync::ncsp::has_incomplete_ncsp_import(&system.store()) {
        validate_chain_state(&system)?;
    }

    apply_mempool_policy(node_config, &system);
    Ok(system)
}

pub(crate) fn validate_chain_state(system: &Arc<NeoSystem>) -> Result<()> {
    validate_contract_management_integrity(system)
        .context("contract management storage integrity check failed")?;
    check_onchain_hardfork_sentinel(system)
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
    use super::{
        NodeCli, NodeConfig, resolve_bootstrap_sync_modes, should_force_full_chain_hydration,
    };
    use clap::Parser;

    #[test]
    fn memory_boot_skips_automatic_download_but_rejects_explicit_fast_sync() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_str();
        let mut cli = NodeCli::try_parse_from(["neo-node"]).unwrap();
        let config = NodeConfig::built_in_profile("testnet").unwrap();
        for backend in [None, Some(""), Some("memory"), Some("MeMoRy")] {
            cli.fast_sync = false;
            assert_eq!(
                resolve_bootstrap_sync_modes(&cli, &config, backend, path).unwrap(),
                (false, false)
            );
            cli.fast_sync = true;
            let err = resolve_bootstrap_sync_modes(&cli, &config, backend, path).unwrap_err();
            assert!(err.to_string().contains("persistent storage"));
        }
        cli.fast_sync = false;
        cli.import_only = true;
        assert!(resolve_bootstrap_sync_modes(&cli, &config, Some("memory"), path).is_err());
    }

    #[test]
    fn acc_requires_persistence_but_ncsp_auto_detection_still_accepts_memory() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("blocks.acc");
        let mut cli = NodeCli::try_parse_from(["neo-node"]).unwrap();
        std::fs::write(&input, [1, 0, 0, 0, 2, 0, 0, 0]).unwrap();
        cli.import_acc = Some(input.clone());
        for backend in [None, Some(""), Some("memory"), Some("MeMoRy")] {
            let error = super::validate_acc_storage(&cli, backend).unwrap_err();
            assert!(error.to_string().contains("--backend mdbx"));
        }
        for backend in ["mdbx", "hybrid", "tiered-mdbx"] {
            super::validate_acc_storage(&cli, Some(backend)).unwrap();
        }
        std::fs::write(input, b"NCSP").unwrap();
        super::validate_acc_storage(&cli, Some("memory")).unwrap();
        cli.import_acc = Some(dir.path().join("archive.NCSP"));
        super::validate_acc_storage(&cli, Some("memory")).unwrap();
        cli.import_acc = None;
        cli.import_ncsp = Some(dir.path().join("other"));
        super::validate_acc_storage(&cli, None).unwrap();
    }

    #[test]
    fn building_rpc_settings_preserves_fast_sync_selection_on_a_new_store() {
        for network in ["mainnet", "testnet"] {
            let dir = tempfile::tempdir().unwrap();
            let storage = dir.path().join("ledger");
            let mut cli = NodeCli::try_parse_from(["neo-node"]).unwrap();
            let mut config = NodeConfig::built_in_profile(network).unwrap();
            config.storage.path = Some(storage.display().to_string());
            config
                .build_rpc_server_plugin_config_value(&config.protocol_settings())
                .unwrap()
                .expect("built-in RPC settings");
            let resolve = |cli: &NodeCli| {
                resolve_bootstrap_sync_modes(cli, &config, Some("mdbx"), storage.to_str()).unwrap()
            };
            assert_eq!(resolve(&cli), (true, false));
            std::fs::create_dir(&storage).unwrap();
            assert_eq!(resolve(&cli), (true, false));
            // Never ignore an existing operator directory, even if it looks empty.
            std::fs::create_dir(storage.join("wallets")).unwrap();
            assert_eq!(resolve(&cli), (false, false));
            cli.fast_sync = true;
            assert_eq!(resolve(&cli), (true, false));
        }
    }

    #[test]
    fn fresh_storage_prefers_the_explicit_source_over_automatic_download() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_str();
        let mut cli = NodeCli::try_parse_from(["neo-node"]).unwrap();
        let mut config = NodeConfig::built_in_profile("mainnet").unwrap();
        let resolve = |cli: &NodeCli, config: &NodeConfig| {
            resolve_bootstrap_sync_modes(cli, config, Some("mdbx"), path).unwrap()
        };
        assert_eq!(resolve(&cli, &config), (true, false));
        cli.neofs_sync = true;
        assert_eq!(resolve(&cli, &config), (false, true));
        cli.import_ncsp = Some(dir.path().join("local.ncsp"));
        assert_eq!(resolve(&cli, &config), (false, false));
        cli.import_ncsp = None;
        cli.neofs_sync = false;
        config.fast_sync.auto = false;
        assert_eq!(resolve(&cli, &config), (false, false));
        cli.fast_sync = true;
        assert_eq!(resolve(&cli, &config), (true, false));
    }

    #[test]
    fn unclean_marker_alone_keeps_trailing_window_fast_hydration() {
        assert!(!should_force_full_chain_hydration(false, false));
        assert!(!should_force_full_chain_hydration(false, true));
        assert!(should_force_full_chain_hydration(true, false));
        assert!(should_force_full_chain_hydration(true, true));
    }
}
