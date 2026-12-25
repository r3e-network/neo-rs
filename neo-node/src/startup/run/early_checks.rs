//! Read-only store open and early CLI maintenance commands.

#[cfg(feature = "mdbx")]
use super::offline::prune_storage_history;
use super::offline::rebuild_mpt_for_store;
use super::*;

#[cfg(any(feature = "full", feature = "mdbx"))]
pub(super) fn open_read_only_store(
    path: &str,
) -> Result<Arc<dyn neo_storage::persistence::store::Store>> {
    let cfg = StorageConfig {
        path: path.into(),
        read_only: true,
        ..Default::default()
    };
    #[cfg(feature = "mdbx")]
    {
        let p = neo_storage::persistence::providers::mdbx::MdbxStoreProvider::new(
            neo_storage::persistence::providers::mdbx::MdbxConfig::from_storage_config(cfg),
        );
        p.get_store("").map_err(anyhow::Error::msg)
    }
    #[cfg(not(feature = "mdbx"))]
    {
        let _ = cfg;
        anyhow::bail!("persistent store at '{path}' requires a build with the 'mdbx' feature")
    }
}

pub(super) fn handle_early_cli_checks(
    cli: &NodeCli,
    backend_name: Option<&str>,
    storage_path: Option<&str>,
    read_only_storage: bool,
    protocol_settings: &ProtocolSettings,
) -> Result<bool> {
    if cli.check_all {
        check_storage_access(backend_name, storage_path, read_only_storage)?;
        info!(target: "neo", "configuration validated; exiting due to --check-all");
        return Ok(true);
    }

    if cli.check_storage {
        check_storage_access(backend_name, storage_path, read_only_storage)?;
        info!(target: "neo", "storage backend validated; exiting due to --check-storage");
        return Ok(true);
    }

    if cli.check_config {
        info!(target: "neo", "configuration validated; exiting due to --check-config");
        return Ok(true);
    }

    if let Some(command) = &cli.ncsp_command {
        run_ncsp_signing_command(command)?;
        return Ok(true);
    }

    if let Some(raw_id) = &cli.decode_id {
        let parsed = crate::ops::input_format::parse_identifier(
            raw_id,
            ProtocolSettings::default().address_version,
        )
        .map_err(anyhow::Error::msg)?;
        println!("big_endian_hex:      {}", parsed.to_big_endian_hex());
        println!("little_endian_b64:   {}", parsed.to_little_endian_base64());
        return Ok(true);
    }

    if let Some(role_name) = &cli.init_config {
        let role = crate::ops::init_config::InitRole::parse(role_name)?;
        if let Some(out_path) = &cli.init_output {
            crate::ops::init_config::write_role_config(role, out_path)?;
            println!(
                "Wrote {role_name} node configuration to {}.",
                out_path.display()
            );
        } else {
            print!("{}", crate::ops::init_config::render_role_config(role));
        }
        return Ok(true);
    }

    if cli.doctor {
        let backend = backend_name.unwrap_or("memory");
        if cli.doctor_repair
            && let Some(dir) = storage_path.map(std::path::Path::new)
        {
            let heal = crate::ops::doctor::run_startup_self_heal(dir, backend);
            if !heal.repaired_files.is_empty() {
                println!(
                    "repaired torn JSONL tails: {}",
                    heal.repaired_files.join(", ")
                );
            }
        }
        let checks = crate::ops::doctor::run_local_diagnostics(
            storage_path.map(std::path::Path::new),
            backend,
        );
        print!("{}", crate::ops::doctor::format_doctor_report(&checks));
        if checks
            .iter()
            .any(|c| c.severity == crate::ops::doctor::CheckSeverity::Fail)
        {
            anyhow::bail!("one or more doctor checks failed");
        }
        return Ok(true);
    }

    if let (Some(src), Some(dst)) = (&cli.migrate_engine_from, &cli.migrate_engine_to) {
        anyhow::bail!(
            "legacy RocksDB engine migration ({} -> {}) has been retired; MDBX + StaticFiles is the sole persistent storage backend",
            src.display(),
            dst.display()
        );
    }

    #[cfg_attr(not(any(feature = "full", feature = "mdbx")), allow(unused_variables))]
    if let Some(out_path) = &cli.dump_storage {
        #[cfg(not(any(feature = "full", feature = "mdbx")))]
        anyhow::bail!("--dump-storage requires a build with 'full' or 'mdbx' storage support");
        #[cfg(any(feature = "full", feature = "mdbx"))]
        {
            let Some(path) = storage_path else {
                anyhow::bail!(
                    "--dump-storage requires a storage path (--storage or [storage.path])"
                );
            };
            let format = crate::ops::storage_dumper::DumpFormat::parse(&cli.dump_format)?;
            let store = open_read_only_store(path)?;
            let report = crate::ops::storage_dumper::dump_storage(
                store.as_ref(),
                out_path,
                crate::ops::storage_dumper::DumpOptions {
                    format: Some(format),
                    contract_id: cli.dump_contract,
                    limit: None,
                },
            )?;
            println!(
                "Dumped {} storage entries ({} raw bytes) to {}.",
                report.entries_written,
                report.raw_bytes,
                out_path.display()
            );
            return Ok(true);
        }
    }

    #[cfg_attr(not(any(feature = "full", feature = "mdbx")), allow(unused_variables))]
    if let (Some(out_dir), Some(root_index), Some(root_raw)) = (
        &cli.snapshot_export_dir,
        cli.snapshot_root_index,
        &cli.snapshot_root_hash,
    ) {
        #[cfg(not(any(feature = "full", feature = "mdbx")))]
        anyhow::bail!("snapshot-export requires a build with 'full' or 'mdbx' storage support");
        #[cfg(any(feature = "full", feature = "mdbx"))]
        {
            let Some(path) = storage_path else {
                anyhow::bail!(
                    "snapshot-export requires a storage path (--storage or [storage.path])"
                );
            };
            let root_hash: neo_primitives::UInt256 = root_raw
                .trim()
                .parse()
                .map_err(|_| anyhow::anyhow!("invalid --root hash '{root_raw}'"))?;
            let store = open_read_only_store(path)?;
            let (manifest, digest) = crate::sync::snapshot_bundle::export_snapshot_bundle(
                &store,
                out_dir,
                cli.snapshot_network_magic,
                root_index,
                root_hash,
                cli.snap_sync_chunk_size,
            )?;
            println!(
                "Exported snapshot bundle at height {root_index} ({} entries, {} chunk(s), digest={digest}) to {}.",
                manifest.total_entries,
                manifest.chunks.len(),
                out_dir.display(),
            );
            return Ok(true);
        }
    }

    #[cfg_attr(not(any(feature = "full", feature = "mdbx")), allow(unused_variables))]
    if let (Some(in_dir), Some(root_index), Some(root_raw)) = (
        &cli.snapshot_import_dir,
        cli.snapshot_root_index,
        &cli.snapshot_root_hash,
    ) {
        #[cfg(not(any(feature = "full", feature = "mdbx")))]
        anyhow::bail!("snapshot-import requires a build with 'full' or 'mdbx' storage support");
        #[cfg(any(feature = "full", feature = "mdbx"))]
        {
            if read_only_storage {
                anyhow::bail!(
                    "snapshot-import requires writable storage (remove --storage-read-only)"
                );
            }
            let Some(path) = storage_path else {
                anyhow::bail!(
                    "snapshot-import requires a storage path (--storage or [storage.path])"
                );
            };
            let trusted_root: neo_primitives::UInt256 = root_raw
                .trim()
                .parse()
                .map_err(|_| anyhow::anyhow!("invalid --root hash '{root_raw}'"))?;
            let backend = backend_name.unwrap_or("mdbx");
            let storage_cfg = neo_storage::persistence::storage::StorageConfig {
                path: std::path::PathBuf::from(path),
                read_only: false,
                ..Default::default()
            };
            let provider = select_store_provider_with_profile(Some(backend), storage_cfg, true)?
                .with_context(|| {
                    format!("snapshot-import requires a persistent backend (got '{backend}')")
                })?;
            let store = provider
                .get_store(path)
                .map_err(|e| anyhow::anyhow!(e.to_string()))
                .with_context(|| format!("failed to open store '{path}' for snapshot-import"))?;
            let stats = crate::sync::snapshot_bundle::import_snapshot_bundle(
                &store,
                in_dir,
                cli.snapshot_network_magic,
                root_index,
                trusted_root,
            )?;
            store
                .try_flush_durable()
                .map_err(|e| anyhow::anyhow!(e.to_string()))
                .context("failed to durably flush store after snapshot-import")?;
            println!(
                "Imported snapshot bundle at height {root_index} ({} entries, {} chunk(s), digest={}).",
                stats.entries_applied, stats.chunks_applied, stats.manifest_digest,
            );
            return Ok(true);
        }
    }

    #[cfg_attr(
        not(all(feature = "neofs-sync", any(feature = "full", feature = "mdbx"))),
        allow(unused_variables)
    )]
    if let (Some(container_id), Some(root_index), Some(root_raw)) = (
        &cli.neofs_snap_container,
        cli.snapshot_root_index,
        &cli.snapshot_root_hash,
    ) {
        #[cfg(not(all(feature = "neofs-sync", any(feature = "full", feature = "mdbx"))))]
        anyhow::bail!(
            "neofs-snap-sync requires a build with 'neofs-sync' and ('full' or 'mdbx') features"
        );
        #[cfg(all(feature = "neofs-sync", any(feature = "full", feature = "mdbx")))]
        {
            if read_only_storage {
                anyhow::bail!(
                    "neofs-snap-sync requires writable storage (remove --storage-read-only)"
                );
            }
            let Some(path) = storage_path else {
                anyhow::bail!(
                    "neofs-snap-sync requires a storage path (--storage or [storage.path])"
                );
            };
            let trusted_root: neo_primitives::UInt256 = root_raw
                .trim()
                .parse()
                .map_err(|_| anyhow::anyhow!("invalid --root hash '{root_raw}'"))?;
            let backend = backend_name.unwrap_or("mdbx");
            let storage_cfg = neo_storage::persistence::storage::StorageConfig {
                path: std::path::PathBuf::from(path),
                read_only: false,
                ..Default::default()
            };
            let provider = select_store_provider_with_profile(Some(backend), storage_cfg, true)?
                .with_context(|| {
                    format!("neofs-snap-sync requires a persistent backend (got '{backend}')")
                })?;
            let store = provider
                .get_store(path)
                .map_err(|e| anyhow::anyhow!(e.to_string()))
                .with_context(|| format!("failed to open store '{path}' for neofs-snap-sync"))?;
            let section = crate::config::NeoFsSyncSection {
                enabled: true,
                addresses: cli.neofs_snap_addresses.clone(),
                container_id: container_id.clone(),
                workers: cli.neofs_snap_workers,
                ..Default::default()
            };
            let network = cli.snapshot_network_magic;
            let (entries, chunks, digest) = neo_rpc_server::block_on_send(
                crate::sync::neofs_sync::run_neofs_state_snapshot_sync(
                    &store,
                    &section,
                    network,
                    root_index,
                    trusted_root,
                ),
            )
            .map_err(|e| anyhow::anyhow!("neofs-snap-sync runtime failed: {e}"))??;
            println!(
                "NeoFS snap-synced height {root_index} ({entries} entries, {chunks} chunk(s), digest={digest})."
            );
            return Ok(true);
        }
    }

    #[cfg_attr(not(any(feature = "full", feature = "mdbx")), allow(unused_variables))]
    if let (Some(peer_raw), Some(root_raw)) = (&cli.snap_sync_peer, &cli.snap_sync_root) {
        #[cfg(not(any(feature = "full", feature = "mdbx")))]
        anyhow::bail!("snap-sync requires a build with 'full' or 'mdbx' storage support");
        #[cfg(any(feature = "full", feature = "mdbx"))]
        {
            if read_only_storage {
                anyhow::bail!("snap-sync requires writable storage (remove --storage-read-only)");
            }
            let Some(path) = storage_path else {
                anyhow::bail!("snap-sync requires a storage path (--storage or [storage.path])");
            };
            let peer_addr: std::net::SocketAddr = peer_raw.parse().with_context(|| {
                format!("invalid --peer address '{peer_raw}' (expected IP:PORT)")
            })?;
            let trusted_root: neo_primitives::UInt256 = root_raw
                .trim()
                .parse()
                .map_err(|_| anyhow::anyhow!("invalid --root hash '{root_raw}'"))?;
            let backend = backend_name.unwrap_or("mdbx");
            let storage_cfg = neo_storage::persistence::storage::StorageConfig {
                path: std::path::PathBuf::from(path),
                read_only: false,
                ..Default::default()
            };
            let provider = select_store_provider_with_profile(Some(backend), storage_cfg, true)?
                .with_context(|| {
                    format!("snap-sync requires a persistent backend (got '{backend}')")
                })?;
            let store = provider
                .get_store(path)
                .map_err(|e| anyhow::anyhow!(e.to_string()))
                .with_context(|| format!("failed to open store '{path}' for snap-sync"))?;
            let stats = crate::sync::state_sync_sidecar::sync_from_peer(
                peer_addr,
                &store,
                trusted_root,
                cli.snap_sync_chunk_size,
                crate::sync::state_sync_sidecar::DEFAULT_MAX_SNAP_CHUNKS,
                crate::sync::state_sync_sidecar::SIDECAR_IO_TIMEOUT,
            )?;
            store
                .try_flush_durable()
                .map_err(|e| anyhow::anyhow!(e.to_string()))
                .context("failed to durably flush store after snap-sync")?;
            println!(
                "Snap-synced {} entries across {} authenticated chunk(s) at root {}.",
                stats.entries_applied, stats.chunks_applied, trusted_root,
            );
            return Ok(true);
        }
    }

    if cli.rebuild_mpt {
        #[cfg(not(any(feature = "full", feature = "mdbx")))]
        anyhow::bail!("rebuild-mpt requires a build with 'full' or 'mdbx' storage support");
        #[cfg(any(feature = "full", feature = "mdbx"))]
        {
            if read_only_storage {
                anyhow::bail!("rebuild-mpt requires writable storage (remove --storage-read-only)");
            }
            let Some(path) = storage_path else {
                anyhow::bail!("rebuild-mpt requires a storage path (--storage or [storage.path])");
            };
            let backend = backend_name.unwrap_or("mdbx");
            let storage_cfg = neo_storage::persistence::storage::StorageConfig {
                path: std::path::PathBuf::from(path),
                read_only: false,
                ..Default::default()
            };
            let provider = select_store_provider_with_profile(Some(backend), storage_cfg, true)?
                .with_context(|| {
                    format!("rebuild-mpt requires a persistent backend (got '{backend}')")
                })?;
            let store = provider
                .get_store(path)
                .map_err(|e| anyhow::anyhow!(e.to_string()))
                .with_context(|| format!("failed to open store '{path}' for rebuild-mpt"))?;
            let (root, stats) =
                rebuild_mpt_for_store(&store, cli.rebuild_mpt_height, cli.rebuild_mpt_full_state)?;
            store
                .try_flush_durable()
                .map_err(|e| anyhow::anyhow!(e.to_string()))
                .context("failed to durably flush store after rebuild-mpt")?;
            println!(
                "Rebuilt {} MPT at height {}: root={} leaves={} nodes={}",
                if cli.rebuild_mpt_full_state {
                    "full-state"
                } else {
                    "pruned-path"
                },
                root.index,
                root.root_hash,
                stats.leaf_count,
                stats.nodes_written,
            );
            return Ok(true);
        }
    }

    if let Some(keep_from_height) = cli.prune_history_keep_from {
        #[cfg(not(feature = "mdbx"))]
        {
            let _ = keep_from_height;
            anyhow::bail!("prune-history requires a build with the 'mdbx' feature");
        }
        #[cfg(feature = "mdbx")]
        {
            if read_only_storage {
                anyhow::bail!(
                    "prune-history requires writable storage (remove --storage-read-only)"
                );
            }
            let Some(path) = storage_path else {
                anyhow::bail!(
                    "prune-history requires a storage path (--storage or [storage.path])"
                );
            };
            let (removed, reclaimed, hist_removed, hist_reclaimed) =
                prune_storage_history(path, keep_from_height)?;
            println!(
                "Pruned {removed} sealed cold segment(s) ({reclaimed} bytes) and {hist_removed} flat-history segment(s) ({hist_reclaimed} bytes) strictly below height {keep_from_height}."
            );
            return Ok(true);
        }
    }

    #[cfg_attr(not(any(feature = "full", feature = "mdbx")), allow(unused_variables))]
    if let Some(out_path) = &cli.export_ncsp {
        #[cfg(not(any(feature = "full", feature = "mdbx")))]
        anyhow::bail!("--export-ncsp requires a build with 'full' or 'mdbx' storage support");
        #[cfg(any(feature = "full", feature = "mdbx"))]
        {
            let Some(path) = storage_path else {
                anyhow::bail!(
                    "--export-ncsp requires a storage path (--storage or [storage.path])"
                );
            };
            let store = open_read_only_store(path)?;
            let (start, end) = if let Some(range_str) = cli.export_ncsp_range.as_deref() {
                let (start_s, end_s) = range_str.split_once("..=").ok_or_else(|| {
                    anyhow::anyhow!(
                        "invalid --export-ncsp-range '{range_str}'; expected START..=END"
                    )
                })?;
                (
                    start_s.trim().parse().context("invalid start height")?,
                    end_s.trim().parse().context("invalid end height")?,
                )
            } else {
                let cache =
                    neo_storage::persistence::StoreCache::new_from_snapshot(store.snapshot());
                let tip = neo_execution::LedgerContract::new()
                    .current_index(&cache)
                    .map_err(|e| anyhow::anyhow!("read tip height for export-ncsp: {e}"))?;
                (0, tip)
            };
            if let Some(cutoff_path) = cli.export_ncsp_cutoff_storage.as_deref() {
                if start != 0 {
                    anyhow::bail!(
                        "--export-ncsp-cutoff-storage exports a stateful NCSP v3 package from genesis; start must be 0"
                    );
                }
                let cutoff_store = open_read_only_store(cutoff_path)?;
                let cutoff_cache = neo_storage::persistence::StoreCache::new_from_snapshot(
                    cutoff_store.snapshot(),
                );
                let cutoff_height = neo_execution::LedgerContract::new()
                    .current_index(&cutoff_cache)
                    .map_err(|e| anyhow::anyhow!("read cutoff height for export-ncsp v3: {e}"))?;
                let tokens_store = cli
                    .export_ncsp_tokens_storage
                    .as_deref()
                    .map(open_read_only_store)
                    .transpose()?;
                let report = crate::sync::ncsp::export_ncsp_v3(
                    cutoff_store.as_ref(),
                    store.as_ref(),
                    tokens_store.as_deref(),
                    protocol_settings,
                    crate::sync::ncsp::ExportNcspV3Options {
                        cutoff_height,
                        tip_height: end,
                        traceable_window: cli.export_ncsp_traceable_window,
                        zstd_level: cli.export_ncsp_zstd_level,
                        token_holder_hints: Vec::new(),
                    },
                    out_path,
                )?;
                println!(
                    "Exported NCSP v3 cutoff={} tip={} (anchor_start={}, cutoff_state_entries={}, cutoff_ledger_records={}, token_holder_hints={}, tail_blocks={}, bytes={} [{:.2} MiB], elapsed={:.2}s) to {}.",
                    report.cutoff_height,
                    report.tip_height,
                    report.anchor_window_start,
                    report.cutoff_state_entries,
                    report.cutoff_ledger_records,
                    report.token_holder_hints,
                    report.tail_blocks,
                    report.bytes_written,
                    report.bytes_written as f64 / (1024.0 * 1024.0),
                    report.elapsed_secs,
                    out_path.display()
                );
                return Ok(true);
            }
            if cli.export_ncsp_state {
                if start != 0 {
                    anyhow::bail!(
                        "--export-ncsp-state exports the live state at the range end; start must be 0"
                    );
                }
                let report = crate::sync::ncsp::export_ncsp_v2(
                    store.as_ref(),
                    protocol_settings,
                    crate::sync::ncsp::ExportNcspV2Options {
                        tip: end,
                        traceable_window: cli.export_ncsp_traceable_window,
                        zstd_level: cli.export_ncsp_zstd_level,
                    },
                    out_path,
                )?;
                println!(
                    "Exported NCSP v2 tip={} (anchor_start={}, state_entries={}, ledger_records={}, window_blocks={}, bytes={} [{:.2} MiB], elapsed={:.2}s) to {}.",
                    report.tip_height,
                    report.anchor_window_start,
                    report.state_entries,
                    report.ledger_records,
                    report.window_blocks,
                    report.bytes_written,
                    report.bytes_written as f64 / (1024.0 * 1024.0),
                    report.elapsed_secs,
                    out_path.display()
                );
                return Ok(true);
            }
            let report = crate::sync::ncsp::export_ncsp_range(
                store.as_ref(),
                protocol_settings,
                crate::sync::ncsp::ExportNcspOptions {
                    start,
                    end,
                    traceable_window: cli.export_ncsp_traceable_window,
                    epoch_interval: cli.export_ncsp_epoch_interval,
                    zstd_level: cli.export_ncsp_zstd_level,
                },
                out_path,
            )?;
            println!(
                "Exported NCSP v1 {}..={} (traceable_start={}, ancient_folded={}, ancient_spans={}, ancient_tx_blocks={}, traceable_blocks={}, traceable_tx_blocks={}, epoch_anchors={}, bytes={} [{:.2} MiB], elapsed={:.2}s) to {}.",
                report.start_height,
                report.end_height,
                report.traceable_window_start,
                report.ancient_empty_blocks_folded,
                report.ancient_empty_spans,
                report.ancient_tx_blocks,
                report.traceable_blocks,
                report.traceable_tx_blocks,
                report.epoch_anchors,
                report.bytes_written,
                report.bytes_written as f64 / (1024.0 * 1024.0),
                report.elapsed_secs,
                out_path.display()
            );
            return Ok(true);
        }
    }

    #[cfg_attr(not(any(feature = "full", feature = "mdbx")), allow(unused_variables))]
    if let (Some(out_path), Some(range_str)) = (&cli.export_acc, &cli.export_range) {
        #[cfg(not(any(feature = "full", feature = "mdbx")))]
        anyhow::bail!("--export-acc requires a build with 'full' or 'mdbx' storage support");
        #[cfg(any(feature = "full", feature = "mdbx"))]
        {
            let Some(path) = storage_path else {
                anyhow::bail!("--export-acc requires a storage path (--storage or [storage.path])");
            };
            let (start_s, end_s) = range_str.split_once("..=").ok_or_else(|| {
                anyhow::anyhow!("invalid --export-range '{range_str}'; expected START..=END")
            })?;
            let start: u32 = start_s.trim().parse().context("invalid start height")?;
            let end: u32 = end_s.trim().parse().context("invalid end height")?;
            let store = open_read_only_store(path)?;
            let report =
                crate::sync::export_acc::export_acc_range(store.as_ref(), start, end, out_path)?;
            println!(
                "Exported {} blocks ({}..={}) ({} bytes) to {}.",
                report.block_count,
                report.start_height,
                end,
                report.bytes_written,
                out_path.display()
            );
            return Ok(true);
        }
    }

    // The report opens the store read-only and starts no node. Nothing below
    // may run first: a start writes to a store (network markers, the genesis
    // block, repairs) before anything is read, and a report must change nothing.
    if cli.db_stat {
        #[cfg(not(any(feature = "full", feature = "mdbx")))]
        anyhow::bail!(
            "--db-stat needs a build with a persistent store provider ('full' or 'mdbx' feature)"
        );

        #[cfg(any(feature = "full", feature = "mdbx"))]
        {
            let backend = backend_name.unwrap_or("memory");
            let Some(path) = storage_path else {
                anyhow::bail!("--db-stat requires a storage path (--storage or [storage.path])");
            };
            if backend.eq_ignore_ascii_case("memory") {
                anyhow::bail!(
                    "--db-stat requires a persistent storage backend (mdbx; configured '{backend}')"
                );
            }
            let report =
                crate::ops::store_stat::measure_read_only(path).map_err(anyhow::Error::msg)?;
            print!("{}", crate::ops::store_stat::format_report(&report));
            return Ok(true);
        }
    }

    Ok(false)
}
