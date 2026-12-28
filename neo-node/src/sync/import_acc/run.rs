use super::checkpoint::*;
use super::logs::*;
use super::parallel_replay::ParallelReplayCoordinator;
use crate::sync::import_batching::{BlockMeta, DrainTrigger, ImportDrainPolicy};
use crate::sync::import_telemetry::ImportCounters;
use crate::sync::progress::BlockProgress;
use anyhow::{Context, Result, bail};
use neo_primitives::UInt256;
use neo_primitives::codec::{MemoryReader, Serializable};
use neo_protocol::payloads::block::Block;
use neo_system::NeoSystem;
use std::io::Read;
use std::sync::Arc;
use std::time::Instant;
use tracing::info;

/// Stream over an `.acc` payload backed either by a raw file (seekable) or a
/// streaming entry inside a `.zip`/`.acc.zip` archive (skip by discarding bytes).
pub(super) enum AccByteStream<'a> {
    File(std::io::BufReader<std::fs::File>),
    Zip(std::io::BufReader<&'a mut (dyn Read + Send)>),
}

impl AccByteStream<'_> {
    pub(super) fn seek_start(&mut self, offset: u64) -> std::io::Result<()> {
        use std::io::{Seek, SeekFrom};
        match self {
            Self::File(reader) => {
                reader.seek(SeekFrom::Start(offset))?;
                Ok(())
            }
            Self::Zip(_) => Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "random seek is unsupported on streaming zip archives",
            )),
        }
    }

    pub(super) fn skip_bytes(&mut self, len: u64) -> std::io::Result<()> {
        match self {
            Self::File(reader) => {
                let offset = i64::try_from(len).map_err(|_| {
                    std::io::Error::new(std::io::ErrorKind::InvalidInput, "skip overflow")
                })?;
                if len <= reader.buffer().len() as u64 {
                    return reader.seek_relative(offset);
                }
                // A file seek can succeed past EOF. Across a buffer boundary
                // read the final payload byte, even if no record follows it.
                reader.seek_relative(offset - 1)?;
                reader.read_exact(&mut [0])
            }
            Self::Zip(reader) => {
                let mut limited = reader.by_ref().take(len);
                let copied = std::io::copy(&mut limited, &mut std::io::sink())?;
                if copied != len {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "truncated zip stream while skipping block payload",
                    ));
                }
                Ok(())
            }
        }
    }
}

impl Read for AccByteStream<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Self::File(reader) => reader.read(buf),
            Self::Zip(reader) => reader.read(buf),
        }
    }
}

/// One decoded archive record that the chain has not accepted yet.
pub(super) struct DecodedBlock {
    pub(super) meta: BlockMeta,
    pub(super) block: Block,
    /// `true` when the background Rayon decoder already verified body integrity
    /// and the BFT multisig header witness against the prior header in the batch.
    /// Transaction verification still runs before persist.
    pub(super) header_preverified: bool,
}

/// What one successful persistence unit accepted.
pub(super) struct UnitOutcome {
    pub(super) accepted: u64,
    pub(super) height: u32,
    pub(super) hash: UInt256,
    pub(super) committed_blocks: Vec<Arc<Block>>,
}
/// Mutable state of one `.acc` replay.
///
/// The three frontiers are explicit:
///
/// - **decoded**: `current_height + pending.len()`, the height of the newest
///   record read ahead of the chain,
/// - **accepted**: `current_height`, advanced only when a persistence unit
///   returns successfully,
/// - **verified-durable**: `last_verified_checkpoint`, advanced only by a checked
///   checkpoint flush.
///
/// `imported` therefore counts accepted blocks, never decoded ones, so a failed
/// run cannot report a height it did not commit.
pub(super) struct ImportRun<'a> {
    pub(super) system: &'a Arc<NeoSystem>,
    pub(super) storage_path: Option<&'a str>,
    pub(super) started_at: Instant,
    pub(super) policy: ImportDrainPolicy,
    pub(super) stop_height: Option<u32>,
    pub(super) current_height: u32,
    pub(super) imported: u64,
    pub(super) skipped: u64,
    pub(super) counters: ImportCounters,
    pub(super) last_accepted_hash: UInt256,
    pub(super) chain_parent: Option<UInt256>,
    pub(super) last_verified_checkpoint: Option<PersistedCheckpoint>,
    pub(super) pending: Vec<DecodedBlock>,
    pub(super) pending_txs: usize,
    pub(super) empty_block_batches: u64,
    pub(super) last_drain: Option<DrainTrigger>,
    pub(super) progress_window_started_at: Instant,
    pub(super) progress_window_height: u32,
    pub(super) progress_window_counters: ImportCounters,
    pub(super) progress_emissions: u64,
    pub(super) progress: BlockProgress,
    pub(super) parallel_replay: Option<ParallelReplayCoordinator>,
}

impl<'a> ImportRun<'a> {
    pub(super) fn new(
        system: &'a Arc<NeoSystem>,
        storage_path: Option<&'a str>,
        started_at: Instant,
        policy: ImportDrainPolicy,
        stop_height: Option<u32>,
        progress: BlockProgress,
    ) -> Result<Self> {
        // The parent of the first decoded block is the tip this process starts
        // from. It is only unknown for a store that has no current block, in
        // which case the header validator stays responsible for that block
        // exactly as it is on the single-block path.
        let accepted_hash = read_local_checkpoint(system)
            .context("ACC import refused: persisted checkpoint unreadable")?
            .hash;
        let chain_parent = (accepted_hash != UInt256::default()).then_some(accepted_hash);
        let current_height = system.current_block_index();
        Ok(Self {
            system,
            storage_path,
            started_at,
            policy,
            stop_height,
            current_height,
            imported: 0,
            skipped: 0,
            counters: ImportCounters::default(),
            last_accepted_hash: accepted_hash,
            chain_parent,
            last_verified_checkpoint: None,
            pending: Vec::new(),
            pending_txs: 0,
            empty_block_batches: 0,
            last_drain: None,
            progress_window_started_at: started_at,
            progress_window_height: current_height,
            progress_window_counters: ImportCounters::default(),
            progress_emissions: 0,
            progress,
            parallel_replay: None,
        })
    }

    /// Height of the newest decoded record, including pending read-ahead.
    pub(super) fn decoded_height(&self) -> u32 {
        let pending = u32::try_from(self.pending.len()).unwrap_or(u32::MAX);
        self.current_height.saturating_add(pending)
    }

    /// Height the next decoded record must carry.
    pub(super) fn next_decoded_height(&self) -> Result<u32> {
        let pending = u32::try_from(self.pending.len()).unwrap_or(u32::MAX);
        self.current_height
            .checked_add(pending)
            .and_then(|height| height.checked_add(1))
            .ok_or_else(|| {
                anyhow::anyhow!("import height overflow: the archive exceeds u32::MAX blocks")
            })
    }

    pub(super) fn last_pending_height(&self) -> u32 {
        self.pending
            .last()
            .map_or(self.current_height, |decoded| decoded.meta.index)
    }

    pub(super) fn heartbeat_due(&self) -> bool {
        self.progress_window_started_at.elapsed().as_secs() >= self.policy.progress_heartbeat_secs
    }

    /// Persists the decoded run. Returns whether the import must stop.
    pub(super) fn drain(&mut self, trigger: DrainTrigger) -> Result<bool> {
        if self.pending.is_empty() {
            return Ok(false);
        }
        let run = std::mem::take(&mut self.pending);
        self.pending_txs = 0;
        let len = run.len();
        let first_height = run[0].meta.index;
        let tx_counts: Vec<usize> = run.iter().map(|d| d.meta.transaction_count).collect();
        let all_empty = tx_counts.iter().all(|&c| c == 0);
        let retain_for_replay = self.parallel_replay.is_some();
        if let Some(replay) = self.parallel_replay.as_mut() {
            replay.ensure_range_started(self.system, first_height)?;
        }
        let mut outcome = if len == 1 {
            let decoded = run
                .into_iter()
                .next()
                .expect("a run of one block holds one block");
            persist_single_block(self.system, self.chain_parent, decoded, retain_for_replay)
                .with_context(|| {
                    format!("failed to persist the decoded block ({})", trigger.as_str())
                })?
        } else {
            persist_empty_run(
                self.system,
                self.chain_parent,
                run,
                trigger,
                retain_for_replay,
            )
            .with_context(|| {
                format!(
                    "failed to persist a decoded batch of {len} blocks ({})",
                    trigger.as_str()
                )
            })?
        };
        let committed_blocks = std::mem::take(&mut outcome.committed_blocks);
        if let Some(replay) = self.parallel_replay.as_mut() {
            replay.push_committed_blocks(committed_blocks)?;
        }
        self.accept(outcome);
        if len >= 2 && all_empty {
            self.counters.record_empty_batch(len);
            self.empty_block_batches = self.empty_block_batches.saturating_add(1);
        } else {
            for tx_count in tx_counts {
                self.counters.record_block(tx_count);
            }
        }
        self.last_drain = Some(trigger);
        self.after_unit()
    }

    /// Persists one transaction-bearing block. Returns whether the import must stop.
    pub(super) fn persist_one(&mut self, decoded: DecodedBlock) -> Result<bool> {
        let transaction_count = decoded.meta.transaction_count;
        let first_height = decoded.meta.index;
        let retain_for_replay = self.parallel_replay.is_some();
        if let Some(replay) = self.parallel_replay.as_mut() {
            replay.ensure_range_started(self.system, first_height)?;
        }
        let mut outcome =
            persist_single_block(self.system, self.chain_parent, decoded, retain_for_replay)?;
        let committed_blocks = std::mem::take(&mut outcome.committed_blocks);
        if let Some(replay) = self.parallel_replay.as_mut() {
            replay.push_committed_blocks(committed_blocks)?;
        }
        self.accept(outcome);
        self.counters.record_block(transaction_count);
        self.last_drain = None;
        self.after_unit()
    }

    /// Advances the accepted frontier after a successful persistence unit.
    pub(super) fn accept(&mut self, outcome: UnitOutcome) {
        self.current_height = outcome.height;
        self.last_accepted_hash = outcome.hash;
        self.chain_parent = Some(outcome.hash);
        self.imported = self.imported.saturating_add(outcome.accepted);
        self.progress.accepted(self.current_height);
    }

    /// Runs the checkpoint, stop-height and progress steps of an accepted unit.
    pub(super) fn after_unit(&mut self) -> Result<bool> {
        let stopping = self
            .stop_height
            .is_some_and(|limit| self.current_height >= limit);
        if stopping {
            self.progress.flushing();
        }
        let periodic_flush_due = self.imported.is_multiple_of(self.policy.flush_interval);
        if periodic_flush_due {
            self.checkpoint("periodic")?;
        }

        if stopping {
            if !periodic_flush_due {
                self.checkpoint("stop-height")?;
            }
            info!(
                target: "neo",
                imported = self.imported,
                current_height = self.current_height,
                stop_height = ?self.stop_height,
                "reached NEO_IMPORT_STOP_HEIGHT; ending import early"
            );
            return Ok(true);
        }

        if self.imported.is_multiple_of(self.policy.progress_interval) || self.heartbeat_due() {
            self.emit_progress();
        }
        Ok(false)
    }

    pub(super) fn checkpoint(&mut self, reason: &str) -> Result<()> {
        let mut state_reads_active = self.system.state_reads().is_enabled();
        let mut parallel_logs_active = false;
        let mut min_log_height = 0u32;
        let mut min_state_reads_height = 0u32;
        if let Some(replay) = self.parallel_replay.as_mut() {
            replay.flush_and_wait_until(self.current_height)?;
            state_reads_active = replay.state_reads_active();
            parallel_logs_active = replay.logs_active();
            min_log_height = replay.min_log_height();
            min_state_reads_height = replay.min_state_reads_height();
        }
        self.last_verified_checkpoint = Some(flush_and_verify_checkpoint_with_features(
            self.system,
            self.storage_path,
            self.current_height,
            &self.last_accepted_hash,
            self.imported,
            self.skipped,
            reason,
            state_reads_active,
            parallel_logs_active,
            min_log_height,
            min_state_reads_height,
        )?);
        Ok(())
    }

    pub(super) fn emit_progress(&mut self) {
        let window_elapsed = self.progress_window_started_at.elapsed();
        let run_elapsed = self.started_at.elapsed();
        let window = self.counters.delta_since(self.progress_window_counters);
        let window_height_delta =
            u64::from(self.current_height).saturating_sub(u64::from(self.progress_window_height));
        self.progress_emissions += 1;
        let decoded_height = self.decoded_height();
        // `rate_blocks_per_sec` keeps its historical meaning (lifetime average
        // for this run); `window_rate_blocks_per_sec` is the rate since the
        // previous emission only, so a stalled or speeding import is visible
        // instead of being averaged away. Durable verification runs in
        // `checkpoint()`, so progress logging avoids opening extra MDBX snapshots.
        info!(
            target: "neo",
            imported = self.imported,
            skipped = self.skipped,
            current_height = self.current_height,
            decoded_height,
            local_view_height = self.current_height,
            current_hash_written = (self.imported > 0 || self.current_height > 0),
            rate_blocks_per_sec = self.counters.blocks_per_sec(run_elapsed),
            window_rate_blocks_per_sec = window.blocks_per_sec(window_elapsed),
            window_secs = window_elapsed.as_secs_f64(),
            window_height_delta,
            window_imported_blocks = window.imported_blocks,
            window_empty_blocks = window.empty_blocks,
            window_non_empty_blocks = window.non_empty_blocks,
            window_transactions = window.transactions,
            window_empty_block_batches = window.empty_block_batches,
            window_batched_empty_blocks = window.batched_empty_blocks,
            imported_blocks = self.counters.imported_blocks,
            empty_blocks = self.counters.empty_blocks,
            non_empty_blocks = self.counters.non_empty_blocks,
            transactions = self.counters.transactions,
            empty_block_batches = self.counters.empty_block_batches,
            batched_empty_blocks = self.counters.batched_empty_blocks,
            batching_enabled = self.policy.batching_enabled(),
            empty_batch_cap = self.policy.empty_batch_cap,
            drain_trigger = self.last_drain.map(DrainTrigger::as_str),
            progress_emissions = self.progress_emissions,
            "acc import progress"
        );
        self.progress_window_started_at = Instant::now();
        self.progress_window_height = self.current_height;
        self.progress_window_counters = self.counters;
    }
}

/// Hard upper bound on a single archived block record (64 MiB).
pub(super) const MAX_IMPORT_BLOCK_SIZE: usize = 64 * 1024 * 1024;

/// Reads and decodes one archive record.
///
/// Returns `None` for a record the local chain already holds, which is how an
/// indexed resume skips persisted heights without decoding them.
pub(super) fn read_decoded_block(
    reader: &mut AccByteStream<'_>,
    payload: &mut Vec<u8>,
    size_buf: &mut [u8; 4],
    declared_start: u32,
    item: u32,
    run: &mut ImportRun<'_>,
) -> Result<Option<DecodedBlock>> {
    reader
        .read_exact(&mut size_buf[..])
        .with_context(|| format!("failed to read block size at item {item}"))?;
    let block_size = u32::from_le_bytes(*size_buf) as usize;
    if block_size == 0 || block_size > MAX_IMPORT_BLOCK_SIZE {
        bail!(
            "invalid block payload size {block_size} at item {item} (max {MAX_IMPORT_BLOCK_SIZE})"
        );
    }

    let Some(declared_index) = declared_start.checked_add(item) else {
        bail!("declared block index overflow at item {item}");
    };

    if declared_index <= run.current_height {
        reader
            .skip_bytes(block_size as u64)
            .with_context(|| format!("failed to skip block payload at item {item}"))?;
        run.skipped += 1;
        if run.skipped.is_multiple_of(100_000) {
            info!(
                target: "neo",
                skipped = run.skipped,
                current_height = run.current_height,
                "acc import scan progress"
            );
        }
        return Ok(None);
    }

    payload.resize(block_size, 0u8);
    reader
        .read_exact(&mut payload[..block_size])
        .with_context(|| format!("failed to read block payload at item {item}"))?;

    let mut block_reader = MemoryReader::new(&payload[..block_size]);
    let block = <Block as Serializable>::deserialize(&mut block_reader)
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

    // The sequence check runs against the *decoded* frontier, because blocks that
    // are still pending are read ahead of the chain tip but already consumed
    // their archive slot.
    let expected = run.next_decoded_height()?;
    if block_index != expected {
        bail!("import sequence gap at item {item}: expected block {expected}, got {block_index}");
    }

    // The hash is computed from the decoded header before the block is moved into
    // persistence, so the checkpoint verified later must reproduce exactly this
    // value.
    let transaction_count = block.transactions.len();
    let hash = block
        .try_hash()
        .with_context(|| format!("failed to hash imported block {block_index}"))?;
    let prev_hash = *block.prev_hash();
    Ok(Some(DecodedBlock {
        meta: BlockMeta {
            index: block_index,
            hash,
            prev_hash,
            transaction_count,
        },
        block,
        header_preverified: false,
    }))
}
