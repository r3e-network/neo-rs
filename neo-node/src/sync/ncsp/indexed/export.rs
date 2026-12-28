use super::{
    format::{Manifest, STORE_COUNT, Section, write_counts, write_rows},
    records::Audit,
    *,
};
use crate::config::{
    NodeConfig, resolve_application_logs_store_path, resolve_state_reads_store_path,
    resolve_tokens_tracker_store_path,
};
use crate::sync::ncsp::format::{STATE_FRAME_RECORDS, TAG_EOF};
use crate::sync::ncsp::state_snapshot::{
    constants::SECTION_FRAME_SOFT_BYTES,
    live_state::{collect_state_entries, compute_state_root},
};
use neo_system::snapshot_history::{LogHistory, ReadHistory};
use neo_system::{StateReadsConfig, StateReadsService};
use std::io::{BufWriter, Write};

pub(crate) fn export(
    config: &NodeConfig,
    settings: &ProtocolSettings,
    primary: Arc<dyn Store>,
    output: &Path,
    zstd_level: i32,
    open: fn(&str) -> Result<Arc<dyn Store>>,
) -> Result<()> {
    let state = config
        .state_service_settings(settings)?
        .context("enable StateService on the indexed NCSP source")?;
    ensure!(
        state.network == settings.network,
        "wrong StateService network"
    );
    let open_plugin = |path: &Path| {
        open(path.to_str().context("non-UTF8 index source")?)
            .with_context(|| format!("open index {} read-only", path.display()))
    };
    let logs = config
        .application_logs_settings(settings)?
        .map(|cfg| -> Result<_> {
            ensure!(
                cfg.network == settings.network,
                "wrong ApplicationLogs network"
            );
            let store = open_plugin(&resolve_application_logs_store_path(&cfg))?;
            Ok(Arc::new(ApplicationLogsService::try_new(cfg, store)?))
        })
        .transpose()?;
    let tracker = config
        .tokens_tracker_settings(settings)?
        .map(|cfg| -> Result<_> {
            ensure!(
                cfg.network == settings.network,
                "wrong TokensTracker network"
            );
            let store = open_plugin(&resolve_tokens_tracker_store_path(&cfg)?)?;
            Ok(Arc::new(TokensTrackerService::new(cfg, store)))
        })
        .transpose()?;
    let reads = config
        .state_reads
        .as_ref()
        .filter(|s| s.enabled)
        .map(|cfg| -> Result<_> {
            ensure!(
                cfg.persist.unwrap_or(true)
                    && cfg.network.unwrap_or(settings.network) == settings.network,
                "indexed NCSP needs persistent StateReads on the source network"
            );
            let path = resolve_state_reads_store_path(cfg.path.as_deref(), settings.network);
            let reads = Arc::new(StateReadsService::new(StateReadsConfig {
                retention_blocks: cfg.retention_blocks.filter(|n| *n > 0),
                ..Default::default()
            }));
            reads.set_enabled(true);
            reads.set_persistent_store(open_plugin(&path)?);
            Ok(reads)
        })
        .transpose()?;
    let source = Stores {
        primary,
        logs,
        tracker,
        reads,
        full: state.full_state,
    };
    export_stores(&source, settings, output, zstd_level)
}

pub(super) fn export_stores(
    source: &Stores,
    settings: &ProtocolSettings,
    output: &Path,
    level: i32,
) -> Result<()> {
    ensure!(
        !super::super::has_incomplete_ncsp_import(&source.primary),
        "cannot export an unfinished NCSP import"
    );
    let snapshot = source.primary.try_snapshot()?;
    let cache = StoreCache::new_from_snapshot(snapshot.clone());
    let (height, hash, state_root) = chain::source_anchor(&cache)?;
    let origin = SnapshotHistory::read_bound(&cache, settings.network, height)
        .map_err(anyhow::Error::msg)?;
    let ledger_from = neo_execution::ledger::read_traceable_ledger_floor(&cache).unwrap_or(1);
    let compact_through = origin.as_ref().and_then(|o| o.compact_through);
    ensure!(
        ledger_from == 1 || compact_through.is_some(),
        "unknown compact ledger provenance, use a complete source or a fresh compact import"
    );
    let history = SnapshotHistory {
        version: VERSION,
        source: None,
        network: settings.network,
        height,
        block_hash: hash.to_string(),
        state_root: state_root.to_string(),
        ledger_from,
        compact_through,
        // Compact sources may have a full trie only from the cutoff.
        // Do not distribute that subset as a complete archive.
        full_state: source.full && compact_through.is_none(),
        application_logs: source.logs.as_ref().map(|logs| LogHistory {
            retention_blocks: logs.retention_blocks(),
            verified_from: None,
            block_logs: None,
            transaction_logs: None,
        }),
        tokens_tracker: source.tracker.as_ref().map(|t| {
            let seed = origin.and_then(|o| o.tokens_tracker).and_then(|t| t.seed);
            crate::sync::ncsp::history::token_history(t.settings(), seed)
        }),
        state_reads: source.reads.as_ref().map(|reads| ReadHistory {
            persistent: reads.has_persistent_store(),
            coverage: None,
            retention_blocks: reads.retention_blocks(),
        }),
    };
    let manifest = Manifest {
        genesis: neo_execution::ledger::create_genesis_block(settings)
            .hash()
            .to_string(),
        history,
    };
    manifest.validate()?;
    ensure!(
        compute_state_root(&collect_state_entries(&cache), height)? == state_root,
        "source contract state disagrees with the indexed NCSP tip"
    );
    let tip = chain::check(&cache, settings, &manifest, source.logs.as_deref())?;
    source.verify_source(&tip, &manifest.history)?;
    let mut audit = Audit::for_chain(settings, height);
    let mut counts = [0u64; STORE_COUNT];
    let snapshot_id = super::super::publish(output, |writer| {
        manifest.write_header(writer)?;
        for section in Section::ALL {
            let index = section.index();
            let Some(store) = source.store(section) else {
                continue;
            };
            let view = if section == Section::Chain {
                snapshot.clone()
            } else {
                store.try_snapshot()?
            };
            let mut buffer = FrameWriter {
                writer,
                level,
                section,
                rows: Vec::new(),
                size: 0,
            };
            view.try_visit_logical_entries(&mut |key, value| {
                if section == Section::Chain
                    && records::skip_export(key, manifest.history.full_state)
                {
                    return Ok(());
                }
                audit
                    .observe(&manifest, section, key, value)
                    .and_then(|()| buffer.push(key, value))
                    .map_err(|err| {
                        neo_storage::StorageError::invalid_operation(format!(
                            "{section:?} export: {err:#}"
                        ))
                    })?;
                counts[index] += 1;
                Ok(())
            })?;
            ensure!(
                counts[index] > 0,
                "empty {section:?} store during indexed NCSP export"
            );
            buffer.flush()?;
        }
        tip.check_body_count(audit.retained_bodies)?;
        let contents = audit
            .finish(&mut manifest.history.clone(), Some(snapshot.as_ref()))?
            .finish(&manifest, counts)?;
        // Avoid publishing a mixed checkpoint if the operator did not stop
        // the source before opening the independent index stores.
        let after = StoreCache::new_from_snapshot(source.primary.try_snapshot()?);
        ensure!(
            chain::source_anchor(&after)? == (height, hash, state_root),
            "ledger moved during indexed export, stop the source first"
        );
        source.verify_source(&tip, &manifest.history)?;
        writer.write_all(&[TAG_EOF])?;
        write_counts(writer, counts)?;
        Ok(contents.snapshot_id)
    })?;
    tracing::info!(target: "neo::ncsp", height, %snapshot_id, ?counts, ledger_from, ?compact_through,
        "exported indexed NCSP v4. Sign this package with the operator key before distribution");
    Ok(())
}

struct FrameWriter<'a> {
    writer: &'a mut BufWriter<File>,
    level: i32,
    section: Section,
    rows: format::Rows,
    size: usize,
}

impl FrameWriter<'_> {
    fn push(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        let bytes = key.len().saturating_add(value.len()).saturating_add(24);
        if self.rows.len() == STATE_FRAME_RECORDS
            || self.size.saturating_add(bytes) > SECTION_FRAME_SOFT_BYTES
        {
            self.flush()?;
        }
        self.rows.push((key.to_vec(), value.to_vec()));
        self.size += bytes;
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        if !self.rows.is_empty() {
            write_rows(self.writer, self.section, &self.rows, self.level)?;
            self.size = 0;
            self.rows.clear();
        }
        Ok(())
    }
}
