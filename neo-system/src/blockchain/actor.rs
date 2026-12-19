//
// actor.rs - Typed Tokio event loop for Blockchain
//

use super::*;

/// Interval at which the blockchain loop checks its unverified cache for
/// blocks that are ready to persist.
const DRAIN_TIMER_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);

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

    loop {
        tokio::select! {
            biased;
            () = shutdown.cancelled() => break,
            cmd = rx.recv() => {
                let Some(cmd) = cmd else { break };
                if state.system_context.is_none() {
                    state.system_context = shared_ctx.get().cloned();
                }
                let started = std::time::Instant::now();
                state.dispatch(cmd, &self_tx).await;
                state.pipeline_perf.handled(started.elapsed());
                state.pipeline_perf.report_due(state.ledger.current_height());
            }
            _ = drain_timer.tick() => {
                if state.system_context.is_none() {
                    state.system_context = shared_ctx.get().cloned();
                }
                let started = std::time::Instant::now();
                state.handle_drain_unverified(&self_tx).await;
                state.pipeline_perf.handled(started.elapsed());
                state.pipeline_perf.report_due(state.ledger.current_height());
            }
        }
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
                self.handle_fill_memory_pool(fill, self_tx).await;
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
                self.handle_preverify_completed(completed, reply).await;
            }
            BlockchainCommand::Headers(headers) => {
                self.handle_headers(headers).await;
            }
            BlockchainCommand::Idle => self.handle_idle(self_tx).await,
            BlockchainCommand::DrainUnverified => self.handle_drain_unverified(self_tx).await,
            BlockchainCommand::Initialize => self.initialize().await,
        }
    }
}
