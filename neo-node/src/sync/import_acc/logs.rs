use super::env::*;
use super::run::*;
use crate::sync::import_batching::{BlockMeta, DrainTrigger, validate_contiguous_run};
use crate::sync::import_telemetry::LogsDeltas;
use anyhow::{Context, Result, bail};
use neo_primitives::UInt256;
use neo_rpc_server::application_logs::{
    ApplicationLogsService, ImportSessionOutcome, PersistenceUnitOutcome,
};
use neo_system::NeoSystem;
use std::sync::Arc;
use tracing::warn;

/// Brackets one chain commit with an ApplicationLogs persistence unit.
///
/// Records the committed callbacks produce for the blocks of this unit are
/// staged instead of written, so a chain commit that fails can discard them: the
/// logs database then never claims a block the chain store refused. A unit is
/// opened for every block (and every coalesced run) and closed before the next
/// decode begins.
///
/// Closing a unit only *promotes* its records. Inside an import session the
/// commit happens at the next checkpoint, which is what turns one logs write per
/// block into one logs write per checkpoint interval.
pub(super) struct LogsUnit {
    logs: Option<Arc<ApplicationLogsService>>,
}

impl LogsUnit {
    pub(super) fn begin(system: &Arc<NeoSystem>) -> Result<Self> {
        let logs = system
            .get_service::<ApplicationLogsService>()
            .ok()
            .flatten();
        if let Some(logs) = logs.as_ref() {
            match logs.begin_persistence_unit() {
                PersistenceUnitOutcome::Started => {}
                other => bail!("application logs persistence unit did not start: {other:?}"),
            }
        }
        Ok(Self { logs })
    }

    /// Promotes this unit's records to the session's accepted set.
    ///
    /// Nothing is committed here: the checkpoint decides when the accumulated
    /// records become durable, and the session's byte cap can force an earlier
    /// commit when the pending set would otherwise grow without bound.
    pub(super) fn finish(self) -> Result<()> {
        let Some(logs) = self.logs else {
            return Ok(());
        };
        match logs
            .finish_persistence_unit()
            .map_err(|err| anyhow::anyhow!(err))?
        {
            PersistenceUnitOutcome::Finished { .. } => Ok(()),
            other => bail!("application logs persistence unit did not finish: {other:?}"),
        }
    }

    pub(super) fn abort(self) {
        if let Some(logs) = self.logs {
            logs.abort_persistence_unit();
        }
    }
}
/// Import-scoped ApplicationLogs session.
///
/// Opening the session switches the service into batching mode: a finished unit
/// promotes its records and only a checkpoint commits them. The session is also
/// what makes the logs watermark mean "durable up to this height", so the
/// checkpoint can check it against the chain.
pub(super) struct LogsSession {
    logs: Option<Arc<ApplicationLogsService>>,
}

impl LogsSession {
    /// Opens the session, or does nothing when no logs service is registered.
    pub(super) fn begin(
        system: &Arc<NeoSystem>,
        chain_height: u32,
        chain_hash: &UInt256,
    ) -> Result<Self> {
        let logs = system
            .get_service::<ApplicationLogsService>()
            .ok()
            .flatten();
        if let Some(logs) = logs.as_ref() {
            logs.set_accepted_byte_cap(import_logs_byte_cap_from_env());
            match logs.begin_import_session() {
                ImportSessionOutcome::Started => {}
                other => bail!("application logs import session did not start: {other:?}"),
            }
            // Known limitation: a prefix whose logs were cut short by a crash
            // between the chain flush and the logs flush is detected here but not
            // repaired. Full resume validation is future work, so the import
            // continues and the gap stays visible in the warning.
            if chain_height > 0 && logs.get_block_log(chain_hash).is_none() {
                warn!(
                    target: "neo",
                    chain_height,
                    chain_hash = %chain_hash,
                    "application logs hold no record for the local chain tip; the logs store trails the chain and resume validation is not implemented yet (continuing)"
                );
            }
        }
        Ok(Self { logs })
    }

    /// Commits whatever is still pending and leaves batching mode.
    ///
    /// Returns the session's logs telemetry so the import summary can report it.
    /// The counters stay readable after the session ends, which is why they are
    /// read here instead of being reset.
    pub(super) fn end(self) -> Result<LogsDeltas> {
        let Some(logs) = self.logs else {
            return Ok(LogsDeltas::default());
        };
        match logs
            .end_import_session()
            .map_err(|err| anyhow::anyhow!(err))?
        {
            ImportSessionOutcome::Ended { .. } | ImportSessionOutcome::NotOpen => {}
            other => bail!("application logs import session did not end: {other:?}"),
        }
        let telemetry = logs.flush_telemetry();
        Ok(LogsDeltas {
            flush_count: telemetry.flushes,
            flushed_records: telemetry.records,
            flushed_bytes: telemetry.bytes,
            pending_records: telemetry.pending_records,
        })
    }
}

/// Rejects a block that does not name the accepted tip as its predecessor.
fn preflight_link(parent: Option<UInt256>, meta: &BlockMeta) -> Result<()> {
    if let Some(parent) = parent
        && meta.prev_hash != parent
    {
        bail!(
            "block {} does not extend the accepted tip: prev_hash {} does not match {}",
            meta.index,
            meta.prev_hash,
            parent
        );
    }
    Ok(())
}

/// Accepts a decoded archive block before persistence.
///
/// Header preverify may skip a redundant header check, but transactions are
/// always verified: the producer only proved body integrity and the header
/// witness.
///
/// `snapshot` is the ledger view for this height: the committed tip for a
/// single-block persist, or the batch overlay that already includes earlier
/// blocks of the same run.
///
/// `run_headers` is the run-local header view used by version-1 witness checks
/// (`prev_prev` and script-carrying ancestors) while earlier blocks of the same
/// run are still unpersisted. `None` keeps the live `header_cache`.
fn verify_decoded_for_persist(
    system: &Arc<NeoSystem>,
    parent: Option<&neo_protocol::payloads::Header>,
    decoded: &DecodedBlock,
    snapshot: Option<&neo_storage::persistence::PersistenceDataCache>,
    run_headers: Option<&neo_execution::ledger::HeaderCache>,
) -> Result<()> {
    if decoded.header_preverified {
        match snapshot {
            Some(snapshot) => system
                .verify_imported_block_transactions_against(&decoded.block, snapshot)
                .map_err(anyhow::Error::msg),
            None => system
                .verify_imported_block_transactions(&decoded.block)
                .map_err(anyhow::Error::msg),
        }
    } else {
        match snapshot {
            Some(snapshot) => system
                .verify_imported_block_against(parent, &decoded.block, snapshot, run_headers)
                .map_err(anyhow::Error::msg),
            None => system
                .verify_imported_block(parent, &decoded.block, run_headers)
                .map_err(anyhow::Error::msg),
        }
    }
}

/// Builds the run-local header view for a batched ACC write-back.
///
/// Offline persist does not insert intra-run headers into the live
/// `header_cache`. Seeding the committed predecessor and then appending each
/// verified run header lets later version-1 blocks resolve `prev_prev` and
/// omitted verification scripts without waiting for the store.
fn open_run_header_cache(
    system: &NeoSystem,
    parent: Option<UInt256>,
) -> neo_execution::ledger::HeaderCache {
    let cache = neo_execution::ledger::HeaderCache::new();
    let Some(parent_hash) = parent else {
        return cache;
    };
    let store_cache = system.store_cache();
    if let Ok(Some(trimmed)) =
        neo_execution::LedgerContract::new().get_trimmed_block(&store_cache, &parent_hash)
    {
        let _ = cache.add(trimmed.header);
    }
    cache
}

/// Persists one decoded block through the single-block path inside a unit.
pub(super) fn persist_single_block(
    system: &Arc<NeoSystem>,
    parent: Option<UInt256>,
    decoded: DecodedBlock,
    retain_block_for_replay: bool,
) -> Result<UnitOutcome> {
    let meta = decoded.meta;
    preflight_link(parent, &meta)?;
    // Runs before the persistence unit opens: an archive record that is not a
    // signed block of this chain must leave nothing behind, not even a unit.
    verify_decoded_for_persist(system, None, &decoded, None, None)?;
    if retain_block_for_replay {
        let block = Arc::new(decoded.block);
        let retained = Arc::clone(&block);
        match system.persist_block_batch_arcs_without_runtime_cache(vec![block]) {
            Ok(_) => Ok(UnitOutcome {
                accepted: 1,
                height: meta.index,
                hash: meta.hash,
                committed_blocks: vec![retained],
            }),
            Err(err) => {
                let poisoned = system.is_persistence_poisoned();
                Err(anyhow::anyhow!(err)).with_context(|| {
                    format!(
                        "failed to persist imported block {} (persistence poisoned: {poisoned})",
                        meta.index
                    )
                })
            }
        }
    } else {
        let unit = LogsUnit::begin(system)?;
        match system.persist_block_without_runtime_cache_discarding_receipts(decoded.block) {
            Ok(()) => {
                unit.finish().with_context(|| {
                    format!("failed to record the logs of block {}", meta.index)
                })?;
                Ok(UnitOutcome {
                    accepted: 1,
                    height: meta.index,
                    hash: meta.hash,
                    committed_blocks: Vec::new(),
                })
            }
            Err(err) => {
                // A failure after execution started poisons the system: it must not
                // be retried, and no serial fallback may run. The unit is aborted so
                // nothing is left claiming this block.
                let poisoned = system.is_persistence_poisoned();
                unit.abort();
                Err(anyhow::anyhow!(err)).with_context(|| {
                    format!(
                        "failed to persist imported block {} (persistence poisoned: {poisoned})",
                        meta.index
                    )
                })
            }
        }
    }
}

/// Persists a decoded run of blocks as one write-back.
///
/// The run is validated *before* the persistence layer starts speculative
/// execution, so a run that is not a contiguous, predecessor-linked chain of
/// blocks is rejected without poisoning the system.
pub(super) fn persist_empty_run(
    system: &Arc<NeoSystem>,
    parent: Option<UInt256>,
    run: Vec<DecodedBlock>,
    trigger: DrainTrigger,
    retain_blocks_for_replay: bool,
) -> Result<UnitOutcome> {
    let metas = run.iter().map(|decoded| decoded.meta).collect::<Vec<_>>();
    let last = *metas
        .last()
        .expect("a drained run always contains at least one block");
    validate_contiguous_run(parent, &metas)
        .map_err(|err| anyhow::anyhow!(err))
        .with_context(|| {
            format!(
                "block batch ending at {} rejected before persistence ({})",
                last.index,
                trigger.as_str()
            )
        })?;
    let accepted = u64::try_from(metas.len()).unwrap_or(u64::MAX);

    // Every block is checked before the persistence layer starts: the first
    // header against the store, each later header against the header before it
    // in the run. Intra-batch blocks whose body integrity and BFT multisig
    // witness were already verified on the Rayon producer threads skip that
    // header re-check, but every block still has its transactions verified.
    //
    // Version-1 headers (post HF_Iara) resolve `prev_prev` and omitted
    // verification scripts from a run-local header view. Offline persist does
    // not insert these headers into the live `header_cache`, and empty runs
    // skip the transaction overlay, so the committed store alone cannot see
    // earlier blocks of the same unpersisted batch.
    //
    // Transaction checks read a speculative overlay of the committed tip.
    // After each accepted block the overlay is advanced, so height H sees
    // tip H-1 including earlier blocks of this run (C# `Block.Verify`).
    let needs_overlay = run
        .iter()
        .any(|decoded| !decoded.block.transactions.is_empty());
    let overlay = needs_overlay.then(|| system.open_verification_overlay());
    let run_headers = open_run_header_cache(system, parent);
    let mut verified_parent = None;
    for (offset, decoded) in run.iter().enumerate() {
        verify_decoded_for_persist(
            system,
            verified_parent,
            decoded,
            overlay
                .as_ref()
                .map(neo_system::VerificationOverlay::snapshot),
            Some(&run_headers),
        )?;
        if let Some(overlay) = overlay.as_ref()
            && offset + 1 < run.len()
        {
            system
                .apply_block_to_verification_overlay(overlay, &decoded.block)
                .map_err(anyhow::Error::msg)?;
        }
        let _ = run_headers.add(decoded.block.header.clone());
        verified_parent = Some(&decoded.block.header);
    }
    let blocks: Vec<Arc<neo_protocol::payloads::Block>> = run
        .into_iter()
        .map(|decoded| Arc::new(decoded.block))
        .collect();
    let retained_blocks = if retain_blocks_for_replay {
        blocks.clone()
    } else {
        Vec::new()
    };

    if retain_blocks_for_replay {
        match system.persist_block_batch_arcs_without_runtime_cache(blocks) {
            Ok(_) => Ok(UnitOutcome {
                accepted,
                height: last.index,
                hash: last.hash,
                committed_blocks: retained_blocks,
            }),
            Err(err) => {
                let poisoned = system.is_persistence_poisoned();
                Err(anyhow::anyhow!(err)).with_context(|| {
                    format!(
                        "failed to persist {accepted} blocks ending at {} (persistence poisoned: {poisoned})",
                        last.index
                    )
                })
            }
        }
    } else {
        let unit = LogsUnit::begin(system)?;
        match system.persist_block_batch_arcs_without_runtime_cache(blocks) {
            Ok(_) => {
                unit.finish().with_context(|| {
                    format!(
                        "failed to record the logs of the {accepted} empty blocks ending at {}",
                        last.index
                    )
                })?;
                Ok(UnitOutcome {
                    accepted,
                    height: last.index,
                    hash: last.hash,
                    committed_blocks: Vec::new(),
                })
            }
            Err(err) => {
                let poisoned = system.is_persistence_poisoned();
                unit.abort();
                Err(anyhow::anyhow!(err)).with_context(|| {
                    format!(
                        "failed to persist {accepted} empty blocks ending at {} (persistence poisoned: {poisoned})",
                        last.index
                    )
                })
            }
        }
    }
}
