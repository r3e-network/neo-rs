use anyhow::{Context, Result, bail};
use neo_execution::native::LedgerContract;
use neo_primitives::UInt256;
use neo_rpc_server::application_logs::ApplicationLogsService;
use neo_storage::persistence::StoreCache;
use neo_system::NeoSystem;
use std::{sync::Arc, time::Instant};
use tracing::info;

/// The persisted current-block record: the height a restart would resume from
/// together with the block hash recorded for that height.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct PersistedCheckpoint {
    pub(super) height: u32,
    pub(super) hash: UInt256,
}

fn read_persisted_checkpoint(cache: &StoreCache) -> Result<PersistedCheckpoint> {
    let ledger = LedgerContract::new();
    let height = ledger
        .current_index(cache)
        .map_err(|err| anyhow::anyhow!(err.to_string()))
        .context("ledger current index unreadable for ACC checkpoint")?;
    let hash = ledger
        .current_hash(cache)
        .map_err(|err| anyhow::anyhow!(err.to_string()))
        .context("ledger current hash unreadable for ACC checkpoint")?;
    Ok(PersistedCheckpoint { height, hash })
}

/// Reads the checkpoint from a fresh in-process MVCC snapshot.
///
/// Under `MDBX + StaticFiles` (unlike legacy RocksDB's memtable), a fresh
/// snapshot opened after `try_flush_durable()` observes the exact synced
/// meta-page on disk without opening a second `MDBX` environment handle to
/// the same directory in the same process (which triggers `MDBX_BUSY` on
/// Windows and is unsupported by libmdbx on POSIX).
pub(super) fn read_local_checkpoint(system: &Arc<NeoSystem>) -> Result<PersistedCheckpoint> {
    let snapshot = system.store().snapshot();
    let cache = StoreCache::new_from_snapshot(snapshot);
    read_persisted_checkpoint(&cache)
}

/// Requires the persisted current block to be exactly the last accepted block.
///
/// Presence is not enough: a checkpoint that still points at a different hash
/// (or at another height) must fail closed, because the very next import would
/// otherwise build on a tip this run never proved durable.
pub(super) fn verify_persisted_checkpoint(
    reason: &str,
    verification_source: &str,
    expected_height: u32,
    expected_hash: &UInt256,
    persisted: PersistedCheckpoint,
) -> Result<()> {
    if persisted.height != expected_height {
        bail!(
            "checkpoint verification failed ({reason}, {verification_source} view): persisted current height {} does not match the last accepted block height {expected_height}",
            persisted.height
        );
    }
    if persisted.hash != *expected_hash {
        bail!(
            "checkpoint verification failed ({reason}, {verification_source} view): persisted current block hash {} at height {expected_height} does not match the last accepted block hash {expected_hash}",
            persisted.hash
        );
    }
    Ok(())
}

/// Requires the durable logs watermark to agree with the checkpoint it covers.
///
/// The checkpoint order makes the chain durable first and the logs second, so the
/// two databases can only ever be wrong in one direction: the logs may trail the
/// chain after a crash between the two flushes, and they may never run ahead of
/// it. Records committed by this checkpoint cover every block up to
/// `expected_height`, so the watermark must name exactly that block; a checkpoint
/// that committed nothing (an already verified height) only requires that the
/// logs do not claim a block the chain has not made durable.
#[cfg(test)]
pub(super) fn verify_logs_watermark(
    logs: &ApplicationLogsService,
    expected_height: u32,
    expected_hash: &UInt256,
    committed_records: u64,
    reason: &str,
) -> Result<()> {
    verify_logs_watermark_with_mode(
        logs,
        expected_height,
        expected_hash,
        committed_records,
        false,
        reason,
    )
}

pub(super) fn verify_logs_watermark_with_mode(
    logs: &ApplicationLogsService,
    expected_height: u32,
    expected_hash: &UInt256,
    committed_records: u64,
    require_exact: bool,
    reason: &str,
) -> Result<()> {
    let Some((height, hash)) = logs.watermark() else {
        // Nothing committed means nothing to advance; this is also what a plugin
        // that stopped on its exception policy looks like, which must not fail
        // the import.
        if committed_records == 0 && !require_exact {
            return Ok(());
        }
        bail!(
            "flush verification failed ({reason}): {committed_records} application log records were committed without a durable block watermark"
        );
    };
    if height > expected_height {
        bail!(
            "flush verification failed ({reason}): application logs watermark height {height} is ahead of the checkpoint height {expected_height}"
        );
    }
    if (committed_records > 0 || require_exact)
        && (height != expected_height || hash != *expected_hash)
    {
        bail!(
            "flush verification failed ({reason}): application logs watermark {height}/{hash} does not match the checkpoint {expected_height}/{expected_hash}"
        );
    }
    Ok(())
}

/// Commits, durably flushes and verifies the application logs of one checkpoint.
///
/// The three steps are ordered, and each one gates the next:
///
/// 1. `flush_accepted` writes the records the session accumulated into the logs
///    database but advances no watermark.
/// 2. `try_flush_durable` forces that database to disk and only then promotes the
///    watermark the commit covered. A backend failure returns here and leaves the
///    watermark where it was.
/// 3. `verify_logs_watermark` compares the now-promoted watermark with the chain
///    height of this checkpoint.
///
/// The caller runs this after the chain's own fallible flush, so the cross-store
/// order is chain, logs commit, logs durability, watermark, and only then a
/// checkpoint that may be reported successful.
fn checkpoint_application_logs(
    logs: &ApplicationLogsService,
    expected_height: u32,
    expected_hash: &UInt256,
    require_exact: bool,
    reason: &str,
) -> Result<(u64, u64)> {
    let flushed = logs
        .flush_accepted()
        .map_err(|err| anyhow::anyhow!(err))
        .with_context(|| format!("application logs flush failed ({reason})"))?;
    // Fail closed: `flush_accepted` only put the bytes in the backend under a
    // write-ahead-log-less profile, so an unconfirmed flush must never reach the
    // watermark comparison below.
    logs.try_flush_durable()
        .map_err(|err| anyhow::anyhow!(err))
        .with_context(|| format!("durable application-logs flush failed ({reason})"))?;
    verify_logs_watermark_with_mode(
        logs,
        expected_height,
        expected_hash,
        flushed.records,
        require_exact,
        reason,
    )?;
    Ok((flushed.records, flushed.bytes))
}

#[cfg(test)]
pub(super) fn flush_and_verify_checkpoint(
    system: &Arc<NeoSystem>,
    storage_path: Option<&str>,
    expected_height: u32,
    expected_hash: &UInt256,
    imported: u64,
    skipped: u64,
    reason: &str,
) -> Result<PersistedCheckpoint> {
    flush_and_verify_checkpoint_with_features(
        system,
        storage_path,
        expected_height,
        expected_hash,
        imported,
        skipped,
        reason,
        system.state_reads().is_enabled(),
        false,
        0,
        0,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn flush_and_verify_checkpoint_with_features(
    system: &Arc<NeoSystem>,
    storage_path: Option<&str>,
    expected_height: u32,
    expected_hash: &UInt256,
    imported: u64,
    skipped: u64,
    reason: &str,
    state_reads_active: bool,
    parallel_logs_active: bool,
    min_log_height: u32,
    min_state_reads_height: u32,
) -> Result<PersistedCheckpoint> {
    let started_at = Instant::now();

    // When `--state-root-async` is active, wait for the Stage-B MPT worker to
    // commit up to `expected_height` before flushing the store and checking
    // `local_root_index()`. No-op in synchronous commit mode.
    if let Some(handlers) = system.state_commit_handlers() {
        handlers
            .wait_until_height(expected_height, std::time::Duration::from_secs(1800))
            .map_err(|err| anyhow::anyhow!(err.to_string()))
            .with_context(|| {
                format!("async state-root barrier failed at height {expected_height} ({reason})")
            })?;
    }

    // Fail closed: a checkpoint is only reported successful after a *fallible*
    // durable flush. Run chain-store and flat-history fsync barriers
    // sequentially to avoid contending on the NTFS volume journal flush barrier.
    system
        .store()
        .try_flush_durable()
        .map_err(|err| anyhow::anyhow!(err.to_string()))
        .with_context(|| format!("durable chain-store flush failed ({reason})"))?;

    if let Some(handlers) = system.state_commit_handlers() {
        handlers
            .sync_flat_history()
            .map_err(|err| anyhow::anyhow!(err))
            .with_context(|| format!("durable flat-history sync failed ({reason})"))?;
    }

    // State roots are staged into the same backend store instance by this
    // assembly, so the durable flush above already covers their memtable. The
    // state-store port exposes no fallible flush, so this call stays best effort
    // and the fail-closed guarantee below is the local root index check.
    let state_store = system.state_store().ok().flatten();
    if let Some(state_store) = state_store.as_ref() {
        state_store.flush();
    }
    // Application logs live in their own store. The import profile disables the
    // write-ahead log, so leave them unflushed and a restart has no behaviour oracle.
    //
    // Cross-store order is the whole durability contract here, because the two
    // databases cannot be committed atomically: the chain is durable first (the
    // fallible flush above), then the records the session accumulated are
    // committed, then their store is flushed, and only then is the watermark
    // compared with the chain. A crash anywhere in between leaves the logs behind
    // the chain, never ahead of it.
    let mut application_log_records = 0u64;
    let mut application_log_bytes = 0u64;
    if let Ok(Some(logs)) = system.get_service::<ApplicationLogsService>() {
        let require_exact =
            parallel_logs_active && imported > 0 && expected_height >= min_log_height;
        let (records, bytes) = checkpoint_application_logs(
            logs.as_ref(),
            expected_height,
            expected_hash,
            require_exact,
            reason,
        )?;
        application_log_records = records;
        application_log_bytes = bytes;
    }
    if let Ok(Some(tracker)) =
        system.get_service::<neo_rpc_server::tokens_tracker::TokensTrackerService>()
    {
        tracker
            .flush_batch_session()
            .map_err(|err| anyhow::anyhow!(err))
            .with_context(|| format!("token-tracker batch commit failed ({reason})"))?;
        // The token tracker does expose its backend, so its checkpoint is
        // durable rather than best effort.
        tracker
            .store()
            .try_flush_durable()
            .map_err(|err| anyhow::anyhow!(err.to_string()))
            .with_context(|| format!("durable token-tracker flush failed ({reason})"))?;
    }
    let state_reads_contiguous = if state_reads_active {
        let state_reads = system.state_reads();
        state_reads
            .try_flush_durable()
            .map_err(anyhow::Error::msg)
            .with_context(|| format!("durable state-reads flush failed ({reason})"))?;
        if imported > 0
            && expected_height >= min_state_reads_height
            && state_reads.get_block(expected_height).is_none()
        {
            bail!(
                "flush verification failed ({reason}): state-reads missing expected height {expected_height}"
            );
        }
        state_reads.contiguous_completed_height()
    } else {
        None
    };
    let state_root_index = state_store.as_ref().map(|store| store.local_root_index());

    let local_checkpoint = read_local_checkpoint(system)?;
    let verification_source = if storage_path.is_some() {
        "mdbx-synced-snapshot"
    } else {
        "local"
    };
    let persisted = local_checkpoint;
    verify_persisted_checkpoint(
        reason,
        verification_source,
        expected_height,
        expected_hash,
        persisted,
    )?;

    // Fail closed: when the state service is actively computing state roots, its
    // durable local root index must have reached the imported height, otherwise
    // the computed roots would be silently unservable after a restart.
    let state_root_active = system
        .state_commit_handlers()
        .is_some_and(|handlers| handlers.is_state_root_enabled());
    if state_root_active
        && let Some(state_root_index) = state_root_index
        && state_root_index < u64::from(expected_height)
    {
        bail!(
            "flush verification failed ({reason}): state service local root index {state_root_index} is behind expected height {expected_height}"
        );
    }

    info!(
        target: "neo",
        reason,
        imported,
        skipped,
        expected_height,
        expected_hash = %expected_hash,
        persisted_height = persisted.height,
        persisted_hash = %persisted.hash,
        local_view_height = local_checkpoint.height,
        state_root_index = ?state_root_index,
        state_reads_contiguous = ?state_reads_contiguous,
        verification_source,
        application_log_records,
        application_log_bytes,
        flush_elapsed_ms = started_at.elapsed().as_millis(),
        "acc import storage checkpoint flush completed"
    );

    Ok(persisted)
}

#[cfg(test)]
mod checkpoint_read_tests {
    use super::*;
    use neo_storage::persistence::Store;
    use neo_storage::persistence::providers::memory_store::MemoryStore;
    use neo_storage::{StorageItem, StorageKey};

    fn empty_cache() -> StoreCache {
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        StoreCache::new_from_store(store, false)
    }

    fn genesis_hash_key() -> StorageKey {
        StorageKey::new(-4, {
            let mut suffix = vec![9u8];
            suffix.extend_from_slice(&0u32.to_be_bytes());
            suffix
        })
    }

    #[test]
    fn checkpoint_read_allows_empty_pre_genesis_store() {
        let cache = empty_cache();
        let checkpoint = read_persisted_checkpoint(&cache).expect("empty store");
        assert_eq!(checkpoint.height, 0);
        assert_eq!(checkpoint.hash, UInt256::default());
    }

    #[test]
    fn checkpoint_read_fails_closed_when_genesis_exists_without_pointer() {
        let mut cache = empty_cache();
        cache.add(
            genesis_hash_key(),
            StorageItem::from_bytes(UInt256::zero().to_bytes()),
        );
        let err = read_persisted_checkpoint(&cache)
            .expect_err("missing pointer after genesis must fail closed");
        let message = err.to_string();
        assert!(
            message.contains("current-block pointer") || message.contains("unreadable"),
            "unexpected error: {message}"
        );
    }
}
