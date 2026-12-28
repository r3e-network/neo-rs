use super::ImportSummary;
use super::checkpoint::*;
use super::env::*;
use super::logs::*;
use super::parallel_replay::ParallelReplayCoordinator;
use super::run::*;
use crate::sync::import_batching::{
    DrainTrigger, ImportDrainPolicy, MAX_EMPTY_BATCH_SIZE, clamp_empty_batch_size,
    empty_run_drain_trigger,
};
use crate::sync::import_telemetry::{
    FastPathDeltas, ImportCounters, LogsDeltas, ParallelDeltas, PersistenceProfileDeltas,
    nanos_to_millis,
};
use crate::sync::progress::{BlockProgress, Phase, SyncKind, SyncProgress, Unit};
use anyhow::{Context, Result, bail};
use neo_rpc_server::application_logs::ApplicationLogsService;
use neo_system::{NeoSystem, PERSISTENCE_STAGE_NESTING};
use rayon::prelude::*;
use std::{
    fs::File,
    io::{BufReader, Read, Seek, SeekFrom},
    path::Path,
    sync::{Arc, mpsc},
    time::Instant,
};
use tracing::{info, warn};

/// Read buffer size for streaming `.acc` / `.acc.zip` archives (8 MiB).
const ACC_STREAM_BUFFER_BYTES: usize = 8 * 1024 * 1024;
/// Maximum total decompressed bytes accepted from an `.acc.zip` archive (64 GiB).
const MAX_ACC_ZIP_DECOMPRESSED_BYTES: u64 = 64 * 1024 * 1024 * 1024;
/// Raw payload byte cap for one Producer-Consumer read-ahead chunk (64 MiB).
const MAX_READ_AHEAD_BYTES: usize = 64 * 1024 * 1024;

/// Bounded `Read` wrapper that fails closed once total decompressed bytes from
/// a `.zip` entry exceed `limit`, blocking streaming zip-bomb DoS.
struct BoundedZipReader<R> {
    inner: R,
    read_bytes: u64,
    limit: u64,
}

impl<R> BoundedZipReader<R> {
    fn new(inner: R, limit: u64) -> Self {
        Self {
            inner,
            read_bytes: 0,
            limit,
        }
    }
}

impl<R: Read> Read for BoundedZipReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let remaining = self.limit.saturating_sub(self.read_bytes);
        if remaining == 0 {
            let mut probe = [0u8; 1];
            let extra = self.inner.read(&mut probe)?;
            if extra > 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!(
                        ".acc.zip entry decompressed size exceeded safety cap of {} bytes",
                        self.limit
                    ),
                ));
            }
            return Ok(0);
        }
        let max_chunk = usize::try_from(remaining)
            .unwrap_or(usize::MAX)
            .min(buf.len());
        let n = self.inner.read(&mut buf[..max_chunk])?;
        self.read_bytes = self.read_bytes.saturating_add(n as u64);
        Ok(n)
    }
}
/// Maximum transactions coalesced into one mixed write-back batch.
const MAX_MIXED_BATCH_TXS: usize = 4_096;

enum ProducerMsg {
    Skipped(u64),
    Batch(Vec<DecodedBlock>),
    Error {
        partial: Vec<DecodedBlock>,
        err: anyhow::Error,
    },
}

/// Skipping an archive prefix advances the reader, never the ledger. Publish
/// from the reader itself: the producer can finish the entire prefix before
/// sending its first batch to the persistence thread.
struct PrefixScan {
    progress: SyncProgress,
    done: u64,
    total: u64,
    height: u32,
    target: Option<u32>,
}

impl PrefixScan {
    const INTERVAL: u64 = 4096;

    fn publish(&self) {
        self.progress.update(
            Phase::ScanningPrefix,
            Unit::Blocks,
            self.done,
            Some(self.total),
        );
    }

    fn skipped(&mut self) {
        self.done += 1;
        if self.done == self.total || self.done.is_multiple_of(Self::INTERVAL) {
            self.publish();
        }
        if self.done == self.total {
            self.progress.update(
                Phase::Replaying,
                Unit::Blocks,
                u64::from(self.height),
                self.target.map(u64::from),
            );
        }
    }
}

impl Drop for PrefixScan {
    fn drop(&mut self) {
        // A short read can end a partial reporting interval. Keep the last
        // successful skip and the failed phase without crediting this record.
        if self.done < self.total && !self.done.is_multiple_of(Self::INTERVAL) {
            self.publish();
        }
    }
}

fn is_zip_archive(path: &Path, file: &mut File) -> Result<bool> {
    if path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("zip"))
    {
        return Ok(true);
    }
    let mut magic = [0u8; 4];
    let read = file.read(&mut magic)?;
    file.seek(SeekFrom::Start(0))?;
    Ok(read == 4 && magic == *b"PK\x03\x04")
}

/// Opens either a raw `.acc` file or the first `.acc` entry inside a `.zip` /
/// `.acc.zip` archive with an 8 MiB buffered reader. Zero `unsafe`.
fn with_acc_stream<T>(
    path: &Path,
    progress: SyncProgress,
    f: impl FnOnce(&mut AccByteStream<'_>, SyncProgress) -> Result<T>,
) -> Result<T> {
    let mut file = File::open(path)
        .with_context(|| format!("failed to open import file {}", path.display()))?;
    if is_zip_archive(path, &mut file)? {
        progress.begin(SyncKind::Acc, Phase::Extracting);
        let mut archive = zip::ZipArchive::new(file)
            .with_context(|| format!("failed to open zip archive {}", path.display()))?;
        let entry_name = archive
            .file_names()
            .filter_map(Result::ok)
            .find(|name| name.to_ascii_lowercase().ends_with(".acc"))
            .map(std::borrow::Cow::into_owned)
            .with_context(|| format!("no .acc entry in {}", path.display()))?;
        let entry = archive.by_name(&entry_name).with_context(|| {
            format!(
                "failed to open .acc entry '{entry_name}' in {}",
                path.display()
            )
        })?;
        if entry.size() > MAX_ACC_ZIP_DECOMPRESSED_BYTES {
            bail!(
                ".acc.zip entry '{entry_name}' declares {} bytes, exceeding safety cap of {MAX_ACC_ZIP_DECOMPRESSED_BYTES} bytes",
                entry.size()
            );
        }
        let mut bounded_entry = BoundedZipReader::new(entry, MAX_ACC_ZIP_DECOMPRESSED_BYTES);
        let entry_read: &mut (dyn Read + Send) = &mut bounded_entry;
        let mut stream = AccByteStream::Zip(BufReader::with_capacity(
            ACC_STREAM_BUFFER_BYTES,
            entry_read,
        ));
        f(&mut stream, progress)
    } else {
        progress.begin(SyncKind::Acc, Phase::Replaying);
        let mut stream =
            AccByteStream::File(BufReader::with_capacity(ACC_STREAM_BUFFER_BYTES, file));
        f(&mut stream, progress)
    }
}

/// Imports `.acc` records until `stop_height` (inclusive) is reached.
///
/// [`import_acc_file`] takes the limit from `NEO_IMPORT_STOP_HEIGHT`; the
/// explicit parameter keeps the boundary testable without mutating process-wide
/// environment variables.
#[cfg(test)]
pub(super) fn import_acc_file_until(
    system: &Arc<NeoSystem>,
    path: &Path,
    storage_path: Option<&str>,
    stop_height: Option<u32>,
) -> Result<ImportSummary> {
    import_acc_file_inner(system, path, storage_path, stop_height, None, 0)
}

pub(super) fn import_acc_file_until_with_default_empty_batch(
    system: &Arc<NeoSystem>,
    path: &Path,
    storage_path: Option<&str>,
    stop_height: Option<u32>,
    default_empty_batch_size: usize,
) -> Result<ImportSummary> {
    import_acc_file_inner(
        system,
        path,
        storage_path,
        stop_height,
        None,
        default_empty_batch_size,
    )
}

/// Imports `.acc` records with an explicit drain policy.
///
/// [`import_acc_file_until`] derives the policy from the process environment;
/// the explicit parameter keeps the batching boundaries testable without
/// mutating process-wide variables.
#[cfg(test)]
pub(super) fn import_acc_file_with_options(
    system: &Arc<NeoSystem>,
    path: &Path,
    storage_path: Option<&str>,
    stop_height: Option<u32>,
    policy_override: Option<ImportDrainPolicy>,
) -> Result<ImportSummary> {
    import_acc_file_inner(system, path, storage_path, stop_height, policy_override, 0)
}

fn import_acc_file_inner(
    system: &Arc<NeoSystem>,
    path: &Path,
    storage_path: Option<&str>,
    stop_height: Option<u32>,
    policy_override: Option<ImportDrainPolicy>,
    default_empty_batch_size: usize,
) -> Result<ImportSummary> {
    if !path.exists() {
        bail!("import file does not exist: {}", path.display());
    }

    with_acc_stream(path, SyncProgress::of(system), |reader, progress| {
        import_acc_stream_inner(
            system,
            path,
            reader,
            progress,
            storage_path,
            stop_height,
            policy_override,
            default_empty_batch_size,
        )
    })
}

fn feed_decoded_block(run: &mut ImportRun<'_>, decoded: DecodedBlock) -> Result<bool> {
    let next_txs = decoded.meta.transaction_count;
    let mut stopped = false;
    if !run.pending.is_empty() && run.pending_txs.saturating_add(next_txs) > MAX_MIXED_BATCH_TXS {
        stopped = run.drain(DrainTrigger::BatchCap)?;
    }
    if stopped {
        return Ok(true);
    }
    run.pending_txs = run.pending_txs.saturating_add(next_txs);
    run.pending.push(decoded);
    match empty_run_drain_trigger(
        run.pending.len(),
        run.imported,
        run.last_pending_height(),
        run.stop_height,
        run.heartbeat_due(),
        run.policy,
    ) {
        Some(trigger) => run.drain(trigger),
        None => Ok(false),
    }
}

fn decode_raw_chunk(
    raw_chunk: Vec<(u32, u32, Vec<u8>)>,
    settings: &neo_protocol::ProtocolSettings,
    fee_upper_bound: i64,
) -> (Vec<DecodedBlock>, Option<anyhow::Error>) {
    let decoded_results: Vec<Result<DecodedBlock>> = raw_chunk
        .into_par_iter()
        .map(|(item, declared_index, bytes)| {
            let mut block_reader = neo_primitives::codec::MemoryReader::new(&bytes);
            let block = <neo_protocol::payloads::block::Block as neo_primitives::codec::Serializable>::deserialize(
                &mut block_reader,
            )
            .with_context(|| format!("failed to deserialize block payload at item {item}"))?;
            if block_reader.remaining() != 0 {
                bail!(
                    "block payload at item {item} has {} trailing bytes after Block",
                    block_reader.remaining()
                );
            }
            let block_index = block.index();
            if block_index != declared_index {
                bail!(
                    "import block index mismatch at item {item}: declared {declared_index}, decoded {block_index}"
                );
            }
            let transaction_count = block.transactions.len();
            let hash = block
                .try_hash()
                .with_context(|| format!("failed to hash imported block {block_index}"))?;
            let prev_hash = *block.prev_hash();
            Ok(DecodedBlock {
                meta: crate::sync::import_batching::BlockMeta {
                    index: block_index,
                    hash,
                    prev_hash,
                    transaction_count,
                },
                block,
                header_preverified: false,
            })
        })
        .collect();

    let mut decoded = Vec::with_capacity(decoded_results.len());
    let mut first_err: Option<anyhow::Error> = None;
    for result in decoded_results {
        match result {
            Ok(block) => decoded.push(block),
            Err(err) => {
                first_err = Some(err);
                break;
            }
        }
    }

    if decoded.len() >= 2 {
        let headers_and_flags: Vec<bool> = (1..decoded.len())
            .into_par_iter()
            .map(|idx| {
                let prev = &decoded[idx - 1];
                let curr = &decoded[idx];
                curr.meta.index == prev.meta.index.saturating_add(1)
                    && curr.meta.prev_hash == prev.meta.hash
                    && curr.block.header.witness.script_hash()
                        == *prev.block.header.next_consensus()
                    && neo_execution::ledger::verify_block_integrity(&curr.block).is_ok()
                    && neo_execution::ledger::verify_header_after_stateless(
                        &prev.block.header,
                        &curr.block.header,
                        settings,
                        fee_upper_bound,
                    )
            })
            .collect();
        for (idx, preverified) in headers_and_flags.into_iter().enumerate() {
            decoded[idx + 1].header_preverified = preverified;
        }
    }

    (decoded, first_err)
}

#[allow(clippy::too_many_arguments)]
fn import_acc_stream_inner(
    system: &Arc<NeoSystem>,
    path: &Path,
    reader: &mut AccByteStream<'_>,
    progress: SyncProgress,
    storage_path: Option<&str>,
    stop_height: Option<u32>,
    policy_override: Option<ImportDrainPolicy>,
    default_empty_batch_size: usize,
) -> Result<ImportSummary> {
    let mut header = [0u8; 8];
    reader
        .read_exact(&mut header)
        .with_context(|| format!("failed to read import header from {}", path.display()))?;
    let declared_start = u32::from_le_bytes([header[0], header[1], header[2], header[3]]);
    let declared_count = u32::from_le_bytes([header[4], header[5], header[6], header[7]]);

    let current_height = system.current_block_index();
    let started_at = Instant::now();
    // ZIP entries are inflated as we read them. Once the header is known,
    // report the ledger frontier rather than compressed or decoded bytes.
    let target = declared_count
        .checked_sub(1)
        .and_then(|offset| declared_start.checked_add(offset))
        .map(|end| end.min(stop_height.unwrap_or(u32::MAX)));
    let replay = BlockProgress::new(progress.clone(), Phase::Replaying, current_height, target);

    // Stop-height boundary. A resumed import whose local height already meets
    // the limit must not read or import another archive record, so this returns
    // before the fast-sync switch, before profiling starts and before any resume
    // seek into the payload area.
    if let Some(limit) = stop_height
        && current_height >= limit
    {
        info!(
            target: "neo",
            file = %path.display(),
            declared_start,
            declared_count,
            local_height = current_height,
            stop_height = ?stop_height,
            imported = 0u64,
            skipped = 0u64,
            // Nothing was persisted by this invocation, so no checkpoint claim
            // is made here and `elapsed_secs` reports zero import work.
            checkpoint_verified = false,
            "acc import stop height already reached; no archive record was read"
        );
        return Ok(ImportSummary {
            declared_start,
            declared_count,
            imported: 0,
            skipped: 0,
            final_height: current_height,
            elapsed_secs: 0.0,
            counters: ImportCounters::default(),
            fast_path: FastPathDeltas::default(),
            parallel: ParallelDeltas::default(),
            profile: PersistenceProfileDeltas::default(),
            logs: LogsDeltas::default(),
        });
    }

    // A non-empty archive must include the next required height or start
    // earlier. Reject a declared gap even when the first record is beyond
    // the stop height, before either replay path tries to read that record.
    let next_height = current_height.saturating_add(1);
    if declared_count != 0 && declared_start > next_height {
        bail!("import sequence gap: expected block {next_height}, got {declared_start}");
    }

    let mut size_buf = [0u8; 4];
    let mut payload = Vec::<u8>::new();
    let progress_interval = import_progress_interval_from_env();
    let progress_heartbeat_secs = import_progress_heartbeat_secs_from_env();
    let flush_interval = import_flush_interval_from_env();

    // Local and downloaded ACC packages share a production batch size.
    // Operators can request single-block writes with 0 or 1. Clamp large
    // values to the persistence limit and log the effective size.
    let (configured_empty_batch_size, empty_batch_cap_clamped) = clamp_empty_batch_size(
        import_empty_batch_size_from_env_or(default_empty_batch_size),
    );
    if empty_batch_cap_clamped {
        warn!(
            target: "neo",
            configured_empty_batch_size,
            max_empty_batch_size = MAX_EMPTY_BATCH_SIZE,
            "NEO_IMPORT_EMPTY_BATCH_SIZE exceeds the persistence write-back limit; using the maximum"
        );
    }
    let policy = policy_override.unwrap_or_else(|| {
        ImportDrainPolicy::new(
            configured_empty_batch_size,
            flush_interval,
            progress_interval,
            progress_heartbeat_secs,
        )
    });
    let empty_batch_cap = policy.empty_batch_cap;

    // Run state. `imported` counts accepted blocks only, and `run` owns every
    // frontier so a failed unit can never advance the imported count.
    let mut run = ImportRun::new(
        system,
        storage_path,
        started_at,
        policy,
        stop_height,
        replay,
    )?;

    // Validate and seek before opening import sessions or switching write
    // modes. An invalid index must leave the node ready for a retry.
    let first_item = if matches!(reader, AccByteStream::File(_))
        && let Some(resume) =
            indexed_resume_position(path, declared_start, declared_count, current_height)?
    {
        reader
            .seek_start(resume.offset)
            .context("failed to seek ACC import to the persisted height")?;
        run.skipped = resume.skipped;
        info!(
            target: "neo",
            resume_height = next_height,
            first_item = resume.first_item,
            skipped = run.skipped,
            offset = resume.offset,
            seek_elapsed_ms = started_at.elapsed().as_millis(),
            "acc import offset seek completed"
        );
        resume.first_item
    } else {
        0
    };

    // ApplicationLogs batching session. Opening it switches the service from one
    // commit per block to one commit per checkpoint: every finished unit only
    // promotes its records, and the checkpoints below decide when they become
    // durable. The session opens after the stop-height return so an invocation
    // that imports nothing never leaves one behind.
    let mut logs_session = Some(LogsSession::begin(
        system,
        run.current_height,
        &run.last_accepted_hash,
    )?);

    // Import is an offline bootstrap path: keep fast-sync mode enabled to skip
    // expensive event fan-out. Every block is still verified and fully executed
    // before it is persisted.
    let was_fast_sync = system.context().is_fast_sync_mode();
    if !was_fast_sync {
        system.context().enable_fast_sync_mode();
    }

    let archive_last_height = declared_start
        .saturating_add(declared_count)
        .saturating_sub(1);
    let target_tip_height =
        stop_height.map_or(archive_last_height, |limit| limit.min(archive_last_height));
    let min_log_height = system
        .get_service::<ApplicationLogsService>()
        .ok()
        .flatten()
        .and_then(|logs| logs.retention_blocks())
        .and_then(|window| target_tip_height.checked_sub(window))
        .map_or(0, |cutoff| cutoff.saturating_add(1));
    let min_state_reads_height = system
        .state_reads()
        .retention_blocks()
        .and_then(|window| target_tip_height.checked_sub(window))
        .map_or(0, |cutoff| cutoff.saturating_add(1));

    let initial_state_reads_enabled = system.state_reads().is_enabled();
    if initial_state_reads_enabled {
        system.state_reads().enable_fast_sync_mode();
        if run.current_height == 0
            && min_state_reads_height == 0
            && system.state_reads().get_block(0).is_none()
        {
            system.state_reads().commit_empty_blocks(std::iter::once(0));
        }
    }

    // Start dual-lane parallel feature replay when batching is enabled and at
    // least one non-MPT feature (ApplicationLogs / TokensTracker / StateReads)
    // is active. Lane 0 then advances chain + MPT at full fast-path speed while
    // workers replay feature outputs off pinned MVCC snapshots in parallel.
    run.parallel_replay = ParallelReplayCoordinator::try_start(
        system,
        policy.batching_enabled(),
        min_log_height,
        min_state_reads_height,
    );
    let parallel_replay_active = run.parallel_replay.is_some();
    let parallel_logs_active = run
        .parallel_replay
        .as_ref()
        .is_some_and(ParallelReplayCoordinator::logs_active);

    system.store().enable_fast_sync_mode();
    if let Some(handlers) = system.state_commit_handlers() {
        handlers.set_async_fast_sync_skip_journal(true);
    }
    if let Ok(Some(logs)) = system.get_service::<ApplicationLogsService>() {
        logs.store().enable_fast_sync_mode();
    }
    if let Ok(Some(tracker)) =
        system.get_service::<neo_rpc_server::tokens_tracker::TokensTrackerService>()
    {
        tracker.store().enable_fast_sync_mode();
        if !parallel_replay_active {
            tracker.begin_batch_session();
        }
    }

    info!(
        target: "neo",
        file = %path.display(),
        declared_start,
        declared_count,
        local_height = current_height,
        stop_height = ?stop_height,
        progress_interval,
        progress_heartbeat_secs,
        flush_interval,
        empty_batch_cap,
        batching_enabled = policy.batching_enabled(),
        "starting .acc import"
    );

    // Persistence-stage timings are opt-in: every sampled stage reads two clocks
    // around work the pipeline performs anyway, so the import only starts a
    // sample when asked for one. Enabling here (instead of relying on the usual
    // metrics pump, which is never started for `--import-only`) is what makes the
    // summary deltas meaningful for an offline import.
    let stats = system.execution_stats();
    let profiling_started_by_import =
        import_persistence_profile_from_env() && !stats.profile_snapshot().enabled;
    if profiling_started_by_import {
        system.set_execution_profiling(true);
    }
    let fast_path_start = stats.fast_path_snapshot();
    let parallel_start = stats.parallel_snapshot();
    let profile_start = stats.profile_snapshot();

    // Replays the archive. `skipped` counts archive records that were already
    // persisted before this run; those never reach `counters`, so a resumed
    // import never reports pre-existing blocks as imported, empty, non-empty or
    // transaction-bearing.
    let loop_result: Result<()> = (|| {
        // Intersect the archive with [0, current_height], excluding records
        // already bypassed by a direct seek. Genesis is a record too.
        let mut scan = PrefixScan {
            progress,
            done: 0,
            total: (u64::from(current_height) + 1)
                .saturating_sub(u64::from(declared_start))
                .min(u64::from(declared_count))
                .saturating_sub(u64::from(first_item)),
            height: current_height,
            target,
        };
        if scan.total > 0 {
            scan.publish();
        }
        if !run.policy.batching_enabled() {
            for i in first_item..declared_count {
                let decoded = match read_decoded_block(
                    reader,
                    &mut payload,
                    &mut size_buf,
                    declared_start,
                    i,
                    &mut run,
                ) {
                    Ok(Some(decoded)) => decoded,
                    Ok(None) => {
                        scan.skipped();
                        continue;
                    }
                    Err(err) => {
                        run.drain(DrainTrigger::ReadFailure)?;
                        return Err(err);
                    }
                };
                if run.persist_one(decoded)? {
                    break;
                }
            }
            run.drain(DrainTrigger::EndOfArchive)?;
            return Ok(());
        }

        let start_height = run.current_height;
        let chunk_cap = run.policy.empty_batch_cap.max(1);
        let settings = system.settings().clone();
        let fee_upper_bound = i64::from(neo_execution::PolicyContract::MAX_EXEC_FEE_FACTOR)
            * neo_execution::application_engine::FEE_FACTOR;
        let (tx, rx) = mpsc::sync_channel::<ProducerMsg>(4);

        let result: Result<()> = std::thread::scope(|scope| {
            let producer = scope.spawn(move || {
                let mut raw_chunk: Vec<(u32, u32, Vec<u8>)> = Vec::with_capacity(chunk_cap);
                let mut raw_bytes = 0usize;
                let mut skipped_pending = 0u64;
                let mut skipped_total = run.skipped;
                let mut local_size_buf = [0u8; 4];

                let flush_chunk = |chunk: &mut Vec<(u32, u32, Vec<u8>)>,
                                   bytes: &mut usize,
                                   skipped_delta: &mut u64|
                 -> Option<Option<anyhow::Error>> {
                    if *skipped_delta > 0 {
                        let delta = *skipped_delta;
                        *skipped_delta = 0;
                        if tx.send(ProducerMsg::Skipped(delta)).is_err() {
                            return None;
                        }
                    }
                    if chunk.is_empty() {
                        return Some(None);
                    }
                    let taken = std::mem::take(chunk);
                    *bytes = 0;
                    let (decoded, decode_err) =
                        decode_raw_chunk(taken, &settings, fee_upper_bound);
                    if let Some(err) = decode_err {
                        let _ = tx.send(ProducerMsg::Error {
                            partial: decoded,
                            err,
                        });
                        return None;
                    }
                    if tx.send(ProducerMsg::Batch(decoded)).is_err() {
                        return None;
                    }
                    Some(None)
                };

                for i in first_item..declared_count {
                    let Some(declared_index) = declared_start.checked_add(i) else {
                        let _ = flush_chunk(&mut raw_chunk, &mut raw_bytes, &mut skipped_pending);
                        let _ = tx.send(ProducerMsg::Error {
                            partial: Vec::new(),
                            err: anyhow::anyhow!("declared block index overflow at item {i}"),
                        });
                        return;
                    };
                    if let Some(limit) = stop_height
                        && declared_index > limit
                    {
                        break;
                    }
                    if let Err(err) = reader
                        .read_exact(&mut local_size_buf)
                        .with_context(|| format!("failed to read block size at item {i}"))
                    {
                        if flush_chunk(&mut raw_chunk, &mut raw_bytes, &mut skipped_pending)
                            .is_none()
                        {
                            return;
                        }
                        let _ = tx.send(ProducerMsg::Error {
                            partial: Vec::new(),
                            err,
                        });
                        return;
                    }
                    let block_size = u32::from_le_bytes(local_size_buf) as usize;
                    if block_size == 0 || block_size > MAX_IMPORT_BLOCK_SIZE {
                        if flush_chunk(&mut raw_chunk, &mut raw_bytes, &mut skipped_pending)
                            .is_none()
                        {
                            return;
                        }
                        let _ = tx.send(ProducerMsg::Error {
                            partial: Vec::new(),
                            err: anyhow::anyhow!(
                                "invalid block payload size {block_size} at item {i} (max {MAX_IMPORT_BLOCK_SIZE})"
                            ),
                        });
                        return;
                    }
                    if declared_index <= start_height {
                        if let Err(err) = reader
                            .skip_bytes(block_size as u64)
                            .with_context(|| format!("failed to skip block payload at item {i}"))
                        {
                            let _ = tx.send(ProducerMsg::Error {
                                partial: Vec::new(),
                                err,
                            });
                            return;
                        }
                        skipped_pending += 1;
                        skipped_total += 1;
                        scan.skipped();
                        if skipped_total.is_multiple_of(100_000) {
                            info!(
                                target: "neo",
                                skipped = skipped_total,
                                current_height = start_height,
                                "acc import scan progress"
                            );
                        }
                        continue;
                    }
                    let mut buf = vec![0u8; block_size];
                    if let Err(err) = reader
                        .read_exact(&mut buf)
                        .with_context(|| format!("failed to read block payload at item {i}"))
                    {
                        if flush_chunk(&mut raw_chunk, &mut raw_bytes, &mut skipped_pending)
                            .is_none()
                        {
                            return;
                        }
                        let _ = tx.send(ProducerMsg::Error {
                            partial: Vec::new(),
                            err,
                        });
                        return;
                    }
                    raw_bytes = raw_bytes.saturating_add(block_size);
                    raw_chunk.push((i, declared_index, buf));
                    if (raw_chunk.len() >= chunk_cap || raw_bytes >= MAX_READ_AHEAD_BYTES)
                        && flush_chunk(&mut raw_chunk, &mut raw_bytes, &mut skipped_pending)
                            .is_none()
                    {
                        return;
                    }
                }
                let _ = flush_chunk(&mut raw_chunk, &mut raw_bytes, &mut skipped_pending);
            });

            let mut consumer_res: Result<()> = Ok(());
            let mut expected_height = run.next_decoded_height()?;
            'recv: while let Ok(msg) = rx.recv() {
                match msg {
                    ProducerMsg::Skipped(delta) => {
                        run.skipped = run.skipped.saturating_add(delta);
                    }
                    ProducerMsg::Batch(blocks) => {
                        for decoded in blocks {
                            if decoded.meta.index != expected_height {
                                let err = anyhow::anyhow!(
                                    "import sequence gap: expected block {expected_height}, got {}",
                                    decoded.meta.index
                                );
                                run.drain(DrainTrigger::ReadFailure)?;
                                consumer_res = Err(err);
                                break 'recv;
                            }
                            expected_height = expected_height.saturating_add(1);
                            if feed_decoded_block(&mut run, decoded)? {
                                break 'recv;
                            }
                        }
                    }
                    ProducerMsg::Error { partial, err } => {
                        for decoded in partial {
                            if decoded.meta.index != expected_height {
                                break;
                            }
                            expected_height = expected_height.saturating_add(1);
                            if feed_decoded_block(&mut run, decoded)? {
                                break 'recv;
                            }
                        }
                        run.drain(DrainTrigger::ReadFailure)?;
                        consumer_res = Err(err);
                        break 'recv;
                    }
                }
            }
            drop(rx);
            let _ = producer.join();
            consumer_res
        });

        result?;
        run.drain(DrainTrigger::EndOfArchive)?;
        Ok(())
    })();

    // Finish or abort dual-lane parallel feature replay BEFORE restoring write
    // modes and running the final checkpoint, so all workers release their MVCC
    // snapshot pins and all handlers/state_reads flags are restored cleanly.
    let mut loop_result = match loop_result {
        Ok(()) => {
            run.progress.flushing();
            if let Some(replay) = run.parallel_replay.take() {
                replay.finish(run.current_height)
            } else {
                Ok(())
            }
        }
        Err(err) => {
            if let Some(replay) = run.parallel_replay.take() {
                replay.abort();
            }
            Err(err)
        }
    };

    // Restore write mode before the checkpoint work, so the completion path
    // never leaves the store configured for offline-only writes.
    system.store().disable_fast_sync_mode();
    if initial_state_reads_enabled {
        system.state_reads().disable_fast_sync_mode();
    }
    if let Ok(Some(logs)) = system.get_service::<ApplicationLogsService>() {
        logs.store().disable_fast_sync_mode();
    }
    if let Ok(Some(tracker)) =
        system.get_service::<neo_rpc_server::tokens_tracker::TokensTrackerService>()
    {
        if !parallel_replay_active
            && let Err(err) =
                tracker.end_batch_session_at(run.current_height, run.last_accepted_hash)
        {
            // The final checkpoint cannot replay an already consumed batch.
            // Preserve any earlier archive error and always restore write mode.
            if loop_result.is_err() {
                warn!(
                    target: "neo",
                    error = %err,
                    "failed to commit token tracker writes after an import error"
                );
            } else {
                loop_result =
                    Err(anyhow::Error::msg(err)
                        .context("token-tracker batch commit failed (final)"));
            }
        }
        tracker.store().disable_fast_sync_mode();
    }
    if !was_fast_sync {
        system.context().disable_fast_sync_mode();
    }

    let outcome: Result<ImportSummary> = (|| {
        loop_result?;

        // The observation windows close as soon as the replay stops, so the
        // reported deltas describe the blocks this run persisted and nothing
        // that happened before it.
        let fast_path_end = stats.fast_path_snapshot();
        let parallel_end = stats.parallel_snapshot();
        let profile_end = stats.profile_snapshot();

        // Nothing is reported complete until the final checkpoint is durable
        // *and* its persisted hash is the exact hash of the last accepted
        // block. A checkpoint already verified at this exact height and hash
        // needs no second flush.
        let expected_checkpoint = PersistedCheckpoint {
            height: run.current_height,
            hash: run.last_accepted_hash,
        };
        let final_checkpoint = if run.last_verified_checkpoint == Some(expected_checkpoint) {
            expected_checkpoint
        } else {
            flush_and_verify_checkpoint_with_features(
                system,
                storage_path,
                run.current_height,
                &run.last_accepted_hash,
                run.imported,
                run.skipped,
                "final",
                initial_state_reads_enabled,
                parallel_logs_active,
                min_log_height,
                min_state_reads_height,
            )?
        };

        if run.imported > 0 {
            system
                .reanchor_runtime_caches_to_store_tip()
                .map_err(anyhow::Error::msg)
                .context(
                    "failed to re-anchor runtime ledger and header caches after .acc import",
                )?;
        }

        if let Some(handlers) = system.state_commit_handlers() {
            handlers.set_async_fast_sync_skip_journal(false);
        }

        // Close the session. Everything the final checkpoint left pending is
        // committed here, so the summary reports a settled logs store instead of
        // records that would only ever exist in memory.
        let logs_deltas = match logs_session.take() {
            Some(session) => session
                .end()
                .context("failed to close the application logs import session")?,
            None => LogsDeltas::default(),
        };

        // Timing is taken after the final verified checkpoint, so the reported
        // duration covers the durable end state rather than an unflushed tip.
        let elapsed = started_at.elapsed();
        let elapsed_secs = elapsed.as_secs_f64();
        let fast_path = FastPathDeltas::between(fast_path_start, fast_path_end);
        let parallel = ParallelDeltas::between(parallel_start, parallel_end);
        let profile = PersistenceProfileDeltas::between(&profile_start, &profile_end);

        info!(
            target: "neo",
            file = %path.display(),
            declared_start,
            declared_count,
            imported = run.imported,
            skipped = run.skipped,
            final_height = run.current_height,
            elapsed_secs,
            rate_blocks_per_sec = run.counters.blocks_per_sec(elapsed),
            final_height_hash = %final_checkpoint.hash,
            final_checkpoint_verified = true,
            imported_blocks = run.counters.imported_blocks,
            empty_blocks = run.counters.empty_blocks,
            non_empty_blocks = run.counters.non_empty_blocks,
            transactions = run.counters.transactions,
            empty_block_batches = run.counters.empty_block_batches,
            batched_empty_blocks = run.counters.batched_empty_blocks,
            batching_enabled = policy.batching_enabled(),
            empty_batch_cap = policy.empty_batch_cap,
            progress_emissions = run.progress_emissions,
            logs_flush_count = logs_deltas.flush_count,
            logs_flushed_records = logs_deltas.flushed_records,
            logs_flushed_bytes = logs_deltas.flushed_bytes,
            logs_pending_records = logs_deltas.pending_records,
            fast_path_direct_attempts = fast_path.direct_attempts,
            fast_path_direct_halts = fast_path.direct_halts,
            fast_path_direct_faults = fast_path.direct_faults,
            fast_path_eligibility_declines = fast_path.eligibility_declines,
            fast_path_canonical_fallbacks = fast_path.canonical_fallbacks,
            fast_path_verification_mismatches = fast_path.verification_mismatches,
            parallel_speculative_blocks = parallel.speculative_blocks,
            parallel_speculative_transactions = parallel.speculative_transactions,
            parallel_conflicts = parallel.conflicts,
            parallel_reexecutions = parallel.reexecutions,
            parallel_serial_fallbacks = parallel.serial_fallbacks,
            parallel_elapsed_ms = nanos_to_millis(parallel.parallel_nanos),
            serial_elapsed_ms = nanos_to_millis(parallel.serial_nanos),
            profile_state = profile.state_label(),
            profile_enabled_at_end = profile.end_enabled,
            profile_blocks = profile.blocks,
            profile_transaction_executions = profile.transaction_executions,
            profile_external_instructions = profile.external_instructions,
            profile_snapshot_open_ms = nanos_to_millis(profile.snapshot_open_nanos),
            profile_on_persist_ms = nanos_to_millis(profile.on_persist_nanos),
            profile_transaction_loop_ms = nanos_to_millis(profile.transaction_loop_nanos),
            profile_post_persist_ms = nanos_to_millis(profile.post_persist_nanos),
            profile_state_root_stage_ms = nanos_to_millis(profile.participant_precommit_nanos),
            profile_chain_commit_ms = nanos_to_millis(profile.store_commit_nanos),
            profile_transaction_hash_ms = nanos_to_millis(profile.transaction_hash_nanos),
            profile_transaction_vm_ms = nanos_to_millis(profile.transaction_vm_nanos),
            profile_state_change_extraction_ms =
                nanos_to_millis(profile.state_change_extraction_nanos),
            profile_mpt_ms = nanos_to_millis(profile.mpt_nanos),
            profile_store_writer_snapshot_open_ms =
                nanos_to_millis(profile.store_writer_snapshot_open_nanos),
            profile_store_change_application_ms =
                nanos_to_millis(profile.store_change_application_nanos),
            profile_store_write_batch_build_ms =
                nanos_to_millis(profile.store_write_batch_build_nanos),
            profile_store_cache_invalidation_ms =
                nanos_to_millis(profile.store_cache_invalidation_nanos),
            profile_store_database_write_ms =
                nanos_to_millis(profile.store_database_write_nanos),
            profile_runtime_update_ms = nanos_to_millis(profile.runtime_update_nanos),
            profile_post_commit_ms = nanos_to_millis(profile.post_commit_nanos),
            profile_mpt_update_ms = nanos_to_millis(profile.mpt_update_nanos),
            profile_mpt_commit_ms = nanos_to_millis(profile.mpt_commit_nanos),
            profile_mpt_root_hash_ms = nanos_to_millis(profile.mpt_root_hash_nanos),
            profile_mpt_hash_ms = nanos_to_millis(profile.mpt_hash_nanos),
            profile_mpt_serialization_ms = nanos_to_millis(profile.mpt_serialization_nanos),
            profile_mpt_hash256_ms = nanos_to_millis(profile.mpt_hash256_nanos),
            profile_mpt_node_cache_ms = nanos_to_millis(profile.mpt_node_cache_nanos),
            profile_mpt_node_read_ms = nanos_to_millis(profile.mpt_node_read_nanos),
            profile_mpt_node_deserialize_ms = nanos_to_millis(profile.mpt_node_deserialize_nanos),
            profile_mpt_node_encode_ms = nanos_to_millis(profile.mpt_node_encode_nanos),
            profile_mpt_node_write_ms = nanos_to_millis(profile.mpt_node_write_nanos),
            profile_empty_block_blocks = profile.empty_blocks.blocks,
            profile_empty_block_snapshot_open_ms =
                nanos_to_millis(profile.empty_blocks.snapshot_open_nanos),
            profile_empty_block_on_persist_ms =
                nanos_to_millis(profile.empty_blocks.on_persist_nanos),
            profile_empty_block_transaction_loop_ms =
                nanos_to_millis(profile.empty_blocks.transaction_loop_nanos),
            profile_empty_block_post_persist_ms =
                nanos_to_millis(profile.empty_blocks.post_persist_nanos),
            profile_empty_block_state_root_stage_ms =
                nanos_to_millis(profile.empty_blocks.participant_precommit_nanos),
            profile_empty_block_state_change_extraction_ms =
                nanos_to_millis(profile.empty_blocks.state_change_extraction_nanos),
            profile_empty_block_mpt_ms = nanos_to_millis(profile.empty_blocks.mpt_nanos),
            profile_empty_block_mpt_update_ms =
                nanos_to_millis(profile.empty_blocks.mpt_update_nanos),
            profile_empty_block_mpt_commit_ms =
                nanos_to_millis(profile.empty_blocks.mpt_commit_nanos),
            profile_empty_block_mpt_hash_ms =
                nanos_to_millis(profile.empty_blocks.mpt_hash_nanos),
            profile_empty_block_mpt_serialization_ms =
                nanos_to_millis(profile.empty_blocks.mpt_serialization_nanos),
            profile_empty_block_mpt_hash256_ms =
                nanos_to_millis(profile.empty_blocks.mpt_hash256_nanos),
            profile_empty_block_mpt_node_cache_ms =
                nanos_to_millis(profile.empty_blocks.mpt_node_cache_nanos),
            profile_empty_block_mpt_node_read_ms =
                nanos_to_millis(profile.empty_blocks.mpt_node_read_nanos),
            profile_empty_block_mpt_node_deserialize_ms =
                nanos_to_millis(profile.empty_blocks.mpt_node_deserialize_nanos),
            profile_empty_block_mpt_node_encode_ms =
                nanos_to_millis(profile.empty_blocks.mpt_node_encode_nanos),
            profile_empty_block_mpt_node_write_ms =
                nanos_to_millis(profile.empty_blocks.mpt_node_write_nanos),
            profile_empty_block_chain_commit_ms =
                nanos_to_millis(profile.empty_blocks.store_commit_nanos),
            profile_empty_block_store_database_write_ms =
                nanos_to_millis(profile.empty_blocks.store_database_write_nanos),
            profile_empty_block_runtime_update_ms =
                nanos_to_millis(profile.empty_blocks.runtime_update_nanos),
            profile_empty_block_post_commit_ms =
                nanos_to_millis(profile.empty_blocks.post_commit_nanos),
            profile_stage_nesting = PERSISTENCE_STAGE_NESTING,
            "completed .acc import"
        );

        Ok(ImportSummary {
            declared_start,
            declared_count,
            imported: run.imported,
            skipped: run.skipped,
            final_height: run.current_height,
            elapsed_secs,
            counters: run.counters,
            fast_path,
            parallel,
            profile,
            logs: logs_deltas,
        })
    })();

    if outcome.is_err() {
        if let Some(handlers) = system.state_commit_handlers() {
            handlers.set_async_fast_sync_skip_journal(false);
        }
        // Best effort only: this path never reports the import as complete, so
        // the fail-closed durable flush above remains the only success gate.
        system.store().flush();
        // Preserve whatever state roots were computed before the failure so a
        // restart can still serve them (the state store is a separate store
        // and is not covered by `system.store().flush()`).
        if let Ok(Some(state_store)) = system.state_store() {
            state_store.flush();
        }
        // Closing the session writes whatever the finished units promoted. Those
        // records belong to a chain state that was already committed, so they are
        // kept even though the import itself failed; the unit of the failing block
        // was aborted and contributes nothing.
        if let Some(session) = logs_session.take()
            && let Err(err) = session.end()
        {
            warn!(
                target: "neo",
                error = %err,
                "failed to write accepted application logs after an import error"
            );
        }
        if let Ok(Some(logs)) = system.get_service::<ApplicationLogsService>() {
            logs.flush();
        }
        if let Ok(Some(tracker)) =
            system.get_service::<neo_rpc_server::tokens_tracker::TokensTrackerService>()
        {
            // The serial session ended above. Flush only committed rows.
            tracker.flush();
        }
        if initial_state_reads_enabled {
            system.state_reads().flush();
        }
        info!(
            target: "neo",
            "storage flush completed after .acc import error"
        );
    }

    // Profiling is switched on by this import only when it asked for it, so an
    // opt-in observation run never leaves the runtime instrumented.
    if profiling_started_by_import {
        system.set_execution_profiling(false);
    }

    outcome
}
