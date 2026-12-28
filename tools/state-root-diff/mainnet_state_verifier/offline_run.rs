use super::offline::{OfflineBlock, OfflineBlockSource, read_last_audit_record};
use super::profile::{ExecutionStageProfile, MptNodeCacheProfile, ReplayProfile};
use super::receipt_samples::{SampleSummary, Samples};
use super::*;
use super::{indexed_source, indexes};
use crate::{reference, reference_index::HeightHashIndex};
use neo_validator::state::VerifiedPoint;

#[derive(Clone, Copy, PartialEq, Eq)]
enum OfflineBatchMode {
    Single,
    EmptyOnly,
    Import,
}

struct Checks<'a> {
    roots: Option<ReferenceGate>,
    samples: Samples,
    indexes: Option<&'a indexes::Indexes>,
}

#[derive(Debug, Serialize)]
struct OfflineRunSummary {
    network: String,
    source: String,
    package_start: u32,
    package_end: u32,
    execution_mode: String,
    local_replay_only: bool,
    reference_roots: Option<String>,
    reference_roots_compared: u64,
    receipts_verified: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    receipt_samples_compared: Option<SampleSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    receipt_archive_compared: Option<SampleSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    indexed_source: Option<indexed_source::SourceSummary>,
    batch_durable: bool,
    empty_block_write_back: bool,
    offline_block_batch: bool,
    mpt_node_cache: MptNodeCacheProfile,
    process_memory: Option<ProcessMemoryProfile>,
    execution_profile: Option<ExecutionStageProfile>,
    initial_height: Option<u32>,
    verified_through: Option<u32>,
    target_height: u32,
    blocks_executed_this_run: u64,
    direct_transfers_this_run: u64,
    elapsed_seconds: f64,
    replay_profile: ReplayProfile,
    complete_for_target: bool,
}

pub(super) async fn run_offline(mut args: Args, package: &Path) -> Result<()> {
    if args.verify_receipts {
        bail!("offline packages do not contain upstream execution receipts");
    }
    if args.new_audit_at_checkpoint {
        bail!("offline replay does not permit skipping audit history at a checkpoint");
    }
    if args.offline_run_seconds == Some(0) {
        bail!("--offline-run-seconds must be positive");
    }
    let mut source = OfflineBlockSource::open(package)?;
    let target = match args.end {
        Some(target) if target > source.end => {
            bail!(
                "requested target {target} exceeds offline package end {}",
                source.end
            )
        }
        Some(target) => target,
        None => source.end,
    };
    let build = indexed_source::Build::prepare(&mut args, &mut source, target)?;
    let executor = NeoExecutor::open_with_batch_durability_checkpoint_replay(
        ProtocolSettings::mainnet(),
        &args.data_path,
        args.batch_durable,
    )?;
    let output_dir = args.audit_path.parent().unwrap_or_else(|| Path::new("."));
    let result = (|| -> Result<_> {
        let observers = build
            .as_ref()
            .map(|b| indexes::attach(executor.replay_system(), &b.work))
            .transpose()?;
        let summary = replay_package(
            &args,
            package,
            source,
            target,
            &executor,
            output_dir,
            observers.as_ref(),
        )?;
        if let Some(indexes) = observers {
            let tip = executor
                .checkpoint()?
                .context("missing indexed ledger tip")?;
            anyhow::ensure!(
                tip.height == target && summary.complete_for_target,
                "incomplete indexed replay"
            );
            executor.flush_durable()?;
            indexes.finish(tip.height, tip.block_hash)?;
        }
        Ok(summary)
    })();
    // Always close the store, including on invalid checkpoints and reference files.
    // A failed speculative batch must never produce a success summary.
    let shutdown = executor.shutdown().await;
    drop(executor);
    let summary = result?;
    shutdown?;
    let summary = serde_json::to_string_pretty(&summary)?;
    if let Some(build) = build {
        build.publish(&summary)?;
    } else {
        fs::write(output_dir.join("last-run.json"), &summary)?;
    }
    println!("{summary}");
    Ok(())
}

fn replay_package(
    args: &Args,
    package: &Path,
    mut source: OfflineBlockSource,
    target: u32,
    executor: &NeoExecutor,
    output_dir: &Path,
    indexes: Option<&indexes::Indexes>,
) -> Result<OfflineRunSummary> {
    let mode = ExecutionMode::from(args.execution_mode);
    let batch_mode = if args.offline_block_batch {
        OfflineBatchMode::Import
    } else if args.disable_empty_block_batch {
        OfflineBatchMode::Single
    } else {
        OfflineBatchMode::EmptyOnly
    };
    let (mut process_memory, initial_height) = configure_executor(executor, mode, args, target)?;
    let checkpoint = executor.checkpoint()?;
    if initial_height.is_some() != checkpoint.is_some() {
        bail!("validator height and checkpoint availability disagree");
    }
    let mut audit = open_audit_file(args)?;
    validate_audit_resume(&mut audit, checkpoint.as_ref(), false)?;
    if let Some(checkpoint) = checkpoint.as_ref() {
        let record = read_last_audit_record(&mut audit)?;
        source.resume(checkpoint, &record)?;
    }
    let mut audit = BufWriter::new(audit);
    let samples = match (
        args.receipt_samples.as_deref(),
        args.receipt_archive.as_deref(),
    ) {
        (None, None) => Samples::default(),
        (Some(_), Some(_)) => bail!("use either --receipt-samples or --receipt-archive"),
        _ if initial_height.is_some() => {
            bail!("--receipt-samples and --receipt-archive require a fresh empty store");
        }
        (Some(path), None) => Samples::load(path, source.start, target)?,
        (None, Some(path)) => Samples::archive(path, source.start, target)?,
    };
    let roots = match args.reference_roots.as_deref() {
        Some(path) => {
            if initial_height.is_some() {
                bail!(
                    "--reference-roots requires a fresh empty store so every compared height is executed in one run"
                );
            }
            Some(ReferenceGate::build(
                path,
                source.start,
                target,
                output_dir,
            )?)
        }
        None => None,
    };
    let mut checks = Checks {
        roots,
        samples,
        indexes,
    };
    let started = Instant::now();
    let mut executed = 0_u64;
    let mut replay_profile = ReplayProfile::default();
    let next = match initial_height {
        Some(height) => height.checked_add(1).context("initial height overflow")?,
        None => source.start,
    };
    replay_offline_range(
        executor,
        &mut source,
        next,
        target,
        args.batch_size,
        args.batch_durable,
        batch_mode,
        args.offline_run_seconds,
        &mut audit,
        &mut executed,
        &mut replay_profile,
        &mut process_memory,
        &mut checks,
    )?;
    audit.flush()?;
    let verified_through = executor.height()?;
    if let Some(monitor) = process_memory.as_mut() {
        monitor.sample()?;
    }
    let mut compared = checks.samples.finish()?;
    let archive = args.receipt_archive.as_ref().and_then(|_| compared.take());
    let indexed_source = if checks.indexes.is_some() {
        let package_sha256 = args
            .package_sha256
            .clone()
            .context("missing package SHA-256")?;
        source.check_replay_digest(&package_sha256)?;
        let count = u64::from(target) + 1;
        let receipts = archive
            .as_ref()
            .context("missing execution receipt coverage")?;
        anyhow::ensure!(
            initial_height.is_none()
                && executed == count
                && checks
                    .roots
                    .as_ref()
                    .is_some_and(|gate| gate.compared == count)
                && receipts.heights == count
                && receipts.system_receipts == 2 * count,
            "incomplete root or receipt coverage"
        );
        let tip = executor.checkpoint()?.context("missing final checkpoint")?;
        Some(indexed_source::SourceSummary {
            package_sha256,
            block_hash: tip.block_hash.to_string(),
            state_root: tip.state_root.to_string(),
            header_witnesses_checked: target,
        })
    } else {
        None
    };
    Ok(OfflineRunSummary {
        network: "mainnet".to_owned(),
        source: package.display().to_string(),
        package_start: source.start,
        package_end: source.end,
        execution_mode: mode.as_str().to_owned(),
        local_replay_only: checks.roots.is_none(),
        reference_roots: args
            .reference_roots
            .as_ref()
            .map(|path| path.display().to_string()),
        reference_roots_compared: checks.roots.as_ref().map_or(0, |gate| gate.compared),
        receipts_verified: false,
        receipt_samples_compared: compared,
        receipt_archive_compared: archive,
        indexed_source,
        batch_durable: args.batch_durable,
        empty_block_write_back: batch_mode != OfflineBatchMode::Single,
        offline_block_batch: batch_mode == OfflineBatchMode::Import,
        mpt_node_cache: executor.mpt_node_cache_stats().into(),
        process_memory: process_memory.as_ref().map(ProcessMemoryMonitor::profile),
        execution_profile: args
            .profile_execution
            .then(|| executor.execution_profile().into()),
        initial_height,
        verified_through,
        target_height: target,
        blocks_executed_this_run: executed,
        direct_transfers_this_run: executor.direct_transfer_count(),
        elapsed_seconds: started.elapsed().as_secs_f64(),
        replay_profile,
        complete_for_target: verified_through == Some(target),
    })
}

pub(super) struct ReferenceGate {
    index: HeightHashIndex,
    expected_next: u32,
    compared: u64,
}

impl ReferenceGate {
    pub(super) fn build(path: &Path, start: u32, target: u32, scratch_dir: &Path) -> Result<Self> {
        if start > target {
            bail!("reference gate range {start}..={target} is empty");
        }
        let mut index = HeightHashIndex::create(scratch_dir, false)?;
        reference::build(path, start, Some(target), &mut index, |_| {})?;
        if index.stats().duplicate_conflicting > 0 {
            bail!(
                "reference roots contain conflicting duplicate heights (first at {:?})",
                index.stats().first_conflict_height
            );
        }
        let expected_heights = u64::from(target) - u64::from(start) + 1;
        if index.stats().heights != expected_heights {
            bail!(
                "reference roots do not densely cover {start}..={target}: indexed={}, expected={expected_heights}",
                index.stats().heights
            );
        }
        index.seal()?;
        Ok(Self {
            index,
            expected_next: start,
            compared: 0,
        })
    }

    pub(super) fn verify(
        &mut self,
        height: u32,
        local_root: neo_primitives::UInt256,
    ) -> Result<()> {
        if height != self.expected_next {
            bail!(
                "reference gate height order broken: got {height}, expected {}",
                self.expected_next
            );
        }
        let expected = self
            .index
            .get(height)?
            .with_context(|| format!("reference state root missing at height {height}"))?;
        if local_root.to_array() != expected {
            bail!(
                "offline state root mismatch at height {height}: local={local_root} reference={}",
                neo_primitives::UInt256::from(expected)
            );
        }
        self.expected_next = height.checked_add(1).context("height overflow")?;
        self.compared += 1;
        Ok(())
    }
}

fn replay_offline_range(
    executor: &NeoExecutor,
    source: &mut OfflineBlockSource,
    start: u32,
    target: u32,
    batch_size: u32,
    batch_durable: bool,
    batch_mode: OfflineBatchMode,
    run_seconds: Option<u64>,
    audit: &mut impl Write,
    executed: &mut u64,
    profile: &mut ReplayProfile,
    process_memory: &mut Option<ProcessMemoryMonitor>,
    checks: &mut Checks<'_>,
) -> Result<()> {
    if start > target {
        return Ok(());
    }
    let started = Instant::now();
    let mut batch_start = start;
    while batch_start <= target {
        let batch_end = batch_start.saturating_add(batch_size - 1).min(target);
        let stage = Instant::now();
        let batch = source.read_batch(batch_start, batch_end)?;
        profile.upstream_seconds += stage.elapsed().as_secs_f64();
        let result =
            run_audited_batch(executor, batch_durable, audit, profile, |audit, profile| {
                let indexes = checks.indexes.filter(|_| batch_durable);
                let process = || {
                    process_offline_batch(
                        executor,
                        batch,
                        !batch_durable,
                        batch_mode,
                        audit,
                        executed,
                        profile,
                        checks,
                    )
                };
                match indexes {
                    Some(indexes) => indexes.durable_batch(batch_end, process),
                    None => process(),
                }
            });
        result?;
        if let Some(monitor) = process_memory.as_mut() {
            monitor.sample()?;
        }
        println!(
            "offline-verified={batch_end} target={target} batch={batch_start}-{batch_end} executed={} rate={:.2} blocks/s read={:.2}s execute={:.2}s audit={:.2}s",
            *executed,
            *executed as f64 / started.elapsed().as_secs_f64().max(f64::EPSILON),
            profile.upstream_seconds,
            profile.local_execution_seconds,
            profile.audit_seconds,
        );
        batch_start = batch_end.checked_add(1).context("block height overflow")?;
        if run_seconds.is_some_and(|seconds| started.elapsed() >= Duration::from_secs(seconds)) {
            println!("offline-run-time-limit reached at a durable batch boundary");
            break;
        }
    }
    Ok(())
}

fn process_offline_batch(
    executor: &NeoExecutor,
    batch: Vec<OfflineBlock>,
    flush_each_block: bool,
    batch_mode: OfflineBatchMode,
    audit: &mut dyn Write,
    executed: &mut u64,
    profile: &mut ReplayProfile,
    checks: &mut Checks<'_>,
) -> Result<()> {
    let decode_started = Instant::now();
    let mut prepared = Vec::with_capacity(batch.len());
    let mut blocks = Vec::with_capacity(batch.len());
    for item in batch {
        let block = decode_block(&item.raw, item.height)?;
        prepared.push((item, block.hash(), block.transactions.len()));
        blocks.push(block);
    }
    profile.decode_compare_seconds += decode_started.elapsed().as_secs_f64();

    let mut blocks = blocks.into_iter();
    let mut offset = 0_usize;
    while offset < prepared.len() {
        let limit =
            (offset + neo_system::NeoSystem::MAX_EMPTY_BLOCK_WRITE_BACK_BLOCKS).min(prepared.len());
        let first_height = prepared[offset].0.height;
        // Import batches omit receipts. Isolate each sampled height so its
        // real execution is compared before publishing this audit batch.
        let sample = checks.samples.next();
        let sampled = sample == Some(first_height);
        let limit = match sample {
            Some(height) if height < first_height => bail!("skipped receipt sample at {height}"),
            Some(height) => {
                limit.min(offset.saturating_add(((height - first_height) as usize).max(1)))
            }
            None => limit,
        };
        let end = match batch_mode {
            OfflineBatchMode::Import if first_height != 0 => limit,
            OfflineBatchMode::EmptyOnly if prepared[offset].2 == 0 => {
                let mut end = offset + 1;
                while end < limit && prepared[end].2 == 0 {
                    end += 1;
                }
                end
            }
            _ => offset + 1,
        };
        let run = &prepared[offset..end];
        let last_height = run[run.len() - 1].0.height;
        let stage = Instant::now();
        let mut receipt_duration = Duration::ZERO;
        if checks.indexes.is_some() {
            anyhow::ensure!(
                sampled && run.len() == 1,
                "missing receipt coverage at {first_height}"
            );
        }
        let points = if run.len() == 1 {
            let block = blocks.next().context("missing decoded offline block")?;
            if checks.indexes.is_some() {
                indexed_source::verify_commitment(executor, &block, &run[0].0.raw)?;
            }
            let ids = sampled.then(|| {
                block
                    .transactions
                    .iter()
                    .map(neo_protocol::payloads::Transaction::hash)
                    .collect::<Vec<_>>()
            });
            let outcome = executor.execute(block).with_context(|| {
                format!("neo-rs failed to execute offline block {first_height}")
            })?;
            if let Some(ids) = ids {
                let compare = Instant::now();
                checks.samples.verify(
                    first_height,
                    outcome.block_hash,
                    &ids,
                    outcome.executions.as_deref(),
                )?;
                receipt_duration = compare.elapsed();
                profile.receipt_compare_seconds += receipt_duration.as_secs_f64();
            }
            vec![VerifiedPoint {
                height: first_height,
                block_hash: outcome.block_hash,
                state_root: outcome.state_root,
            }]
        } else {
            let batch = blocks.by_ref().take(run.len()).collect();
            let context =
                || format!("neo-rs failed to execute offline blocks {first_height}-{last_height}");
            if batch_mode == OfflineBatchMode::Import {
                executor.execute_root_batch(batch).with_context(context)?
            } else {
                executor
                    .execute_empty_blocks(batch)
                    .with_context(context)?
                    .into_iter()
                    .zip(run)
                    .map(|(outcome, (item, _, _))| VerifiedPoint {
                        height: item.height,
                        block_hash: outcome.block_hash,
                        state_root: outcome.state_root,
                    })
                    .collect()
            }
        };
        profile.local_execution_seconds += stage
            .elapsed()
            .saturating_sub(receipt_duration)
            .as_secs_f64();
        if points.len() != run.len() {
            bail!(
                "offline execution returned the wrong outcome count at {first_height}-{last_height}"
            );
        }

        let stage = Instant::now();
        for ((item, block_hash, transaction_count), outcome) in run.iter().zip(points) {
            if outcome.height != item.height || outcome.block_hash != *block_hash {
                bail!(
                    "local block identity changed during execution at {}",
                    item.height
                );
            }
            if let Some(gate) = checks.roots.as_mut() {
                gate.verify(item.height, outcome.state_root)?;
            }
            serde_json::to_writer(
                &mut *audit,
                &AuditRecord {
                    height: item.height,
                    block_hash: block_hash.to_string(),
                    state_root: outcome.state_root.to_string(),
                    transaction_count: *transaction_count,
                    receipts_verified: false,
                    receipt_count: 0,
                    offline_block_offset: Some(item.block_offset),
                    offline_next_offset: Some(item.next_offset),
                },
            )?;
            audit.write_all(b"\n")?;
            if flush_each_block {
                audit.flush()?;
            }
            *executed += 1;
        }
        profile.audit_seconds += stage.elapsed().as_secs_f64();
        offset = end;
    }
    Ok(())
}
