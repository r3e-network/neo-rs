//
// actor.rs - Typed Tokio event loop for Blockchain
//

use super::*;

/// Interval at which the blockchain loop checks its unverified cache for
/// blocks that are ready to persist.
const DRAIN_TIMER_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);

use std::collections::VecDeque;

/// Maximum commands coalesced from the mailbox per wake-up so in-order P2P
/// block bursts commit in 512-block MDBX batches instead of 1 txn/block.
const MAX_COALESCED_COMMANDS: usize = 256;

pub(super) async fn run_blockchain(
    mut state: Blockchain,
    self_tx: mpsc::Sender<BlockchainCommand>,
    mut rx: mpsc::Receiver<BlockchainCommand>,
    shared_ctx: Arc<OnceLock<Arc<NeoSystemContext>>>,
    shutdown: CancellationToken,
) {
    let mut drain_timer = tokio::time::interval_at(
        tokio::time::Instant::now() + DRAIN_TIMER_INTERVAL,
        DRAIN_TIMER_INTERVAL,
    );
    drain_timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut deferred: VecDeque<BlockchainCommand> = VecDeque::new();

    loop {
        let next_cmd = if let Some(cmd) = deferred.pop_front() {
            cmd
        } else {
            tokio::select! {
                biased;
                () = shutdown.cancelled() => break,
                // A continuously nonempty mailbox must not starve the tick
                // that detects a still-running first admission and retries
                // deferred pool work. Shutdown keeps highest priority.
                scheduled = drain_timer.tick() => {
                    if state.system_context.is_none() {
                        state.system_context = shared_ctx.get().cloned();
                    }
                    let started = std::time::Instant::now();
                    if let Some(context) = &state.system_context {
                        context.tx_firewall().isolate_stalled_admissions(
                            neo_primitives::time_provider::unix_millis(),
                            tokio::time::Instant::now().into_std(),
                        );
                    }
                    state.handle_drain_unverified(&self_tx).await;
                    if let Some(context) = state.system_context.as_ref()
                        && context.memory_pool().lock().unverified_count() > 0
                    {
                        state.handle_idle(&self_tx);
                    }
                    state.pipeline_perf.handled(started.elapsed());
                    state.pipeline_perf.report_due(state.ledger.current_height());
                    // A very slow drain must give the mailbox a turn, too.
                    if scheduled.elapsed() >= DRAIN_TIMER_INTERVAL {
                        drain_timer.reset();
                    }
                    continue;
                }
                cmd = rx.recv() => {
                    let Some(cmd) = cmd else { break };
                    cmd
                }
            }
        };

        if state.system_context.is_none() {
            state.system_context = shared_ctx.get().cloned();
        }
        let started = std::time::Instant::now();
        if matches!(
            next_cmd,
            BlockchainCommand::Headers { .. } | BlockchainCommand::InventoryBlock { .. }
        ) {
            let mut headers_cmds = Vec::new();
            let mut block_cmds = Vec::new();
            let mut others = Vec::new();
            match next_cmd {
                BlockchainCommand::Headers { .. } => headers_cmds.push(next_cmd),
                BlockchainCommand::InventoryBlock { .. } => block_cmds.push(next_cmd),
                other => others.push(other),
            }
            for _ in 1..MAX_COALESCED_COMMANDS {
                match rx.try_recv() {
                    Ok(cmd @ BlockchainCommand::Headers { .. }) => headers_cmds.push(cmd),
                    Ok(cmd @ BlockchainCommand::InventoryBlock { .. }) => block_cmds.push(cmd),
                    Ok(other) => others.push(other),
                    Err(_) => break,
                }
            }
            // Process Headers first so header_cache advances before blocks arrive.
            for cmd in headers_cmds {
                state.dispatch(cmd, &self_tx).await;
            }
            // When multiple blocks arrived in one burst, process higher heights
            // first so they stage into `cache.unverified` and the frontier block
            // immediately coalesces the whole run into one MDBX batch commit.
            if block_cmds.len() >= 2 {
                block_cmds.sort_by_key(|cmd| match cmd {
                    BlockchainCommand::InventoryBlock { block, .. } => {
                        std::cmp::Reverse(block.index())
                    }
                    _ => std::cmp::Reverse(0),
                });
            }
            for cmd in block_cmds {
                state.dispatch(cmd, &self_tx).await;
            }
            deferred.extend(others);
        } else {
            state.dispatch(next_cmd, &self_tx).await;
        }
        state.pipeline_perf.handled(started.elapsed());
        state
            .pipeline_perf
            .report_due(state.ledger.current_height());
    }
}

impl Blockchain {
    async fn dispatch(
        &mut self,
        command: BlockchainCommand,
        self_tx: &mpsc::Sender<BlockchainCommand>,
    ) {
        match command {
            BlockchainCommand::PersistCompleted(persist) => {
                self.handle_persist_completed(persist).await;
            }
            BlockchainCommand::Import(import) => self.handle_import(import).await,
            BlockchainCommand::FillMemoryPool(fill) => {
                self.handle_fill_memory_pool(fill, self_tx);
            }
            BlockchainCommand::Reverify(reverify) => {
                self.handle_reverify(reverify, self_tx).await;
            }
            BlockchainCommand::InventoryBlock {
                block,
                relay,
                sender_id,
                reply,
            } => {
                self.handle_block_inventory(block, relay, sender_id, reply, self_tx)
                    .await;
            }
            BlockchainCommand::InventoryExtensible {
                payload,
                relay,
                reply,
            } => {
                self.handle_extensible_inventory(payload, relay, reply)
                    .await;
            }
            BlockchainCommand::PreverifyCompleted { completed, reply } => {
                self.handle_preverify_completed(completed, reply);
            }
            BlockchainCommand::Headers { headers, on_done } => {
                self.handle_headers(headers, on_done).await;
            }
            BlockchainCommand::Idle => self.handle_idle(self_tx),
            BlockchainCommand::DrainUnverified => self.handle_drain_unverified(self_tx).await,
            BlockchainCommand::Initialize => self.initialize(),
        }
    }
}
