//
// actor.rs - Actor trait implementation for Blockchain
//

use super::*;

/// Interval at which the blockchain actor checks its unverified cache for
/// blocks that are ready to persist.  Without this timer, a stall can occur
/// when the TaskManager stops sending InventoryBlock messages (e.g. because
/// all blocks in the window are already in `received_block`) — the drain
/// would never run again.
const DRAIN_TIMER_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);

#[async_trait]
impl Actor for Blockchain {
    async fn pre_start(&mut self, ctx: &mut ActorContext) -> ActorResult {
        self._drain_timer = Some(ctx.schedule_tell_repeatedly_cancelable(
            DRAIN_TIMER_INTERVAL,
            DRAIN_TIMER_INTERVAL,
            &ctx.self_ref(),
            BlockchainCommand::DrainUnverified,
            None,
        ));
        Ok(())
    }

    async fn post_stop(&mut self, _ctx: &mut ActorContext) -> ActorResult {
        self._drain_timer.take();
        Ok(())
    }

    async fn handle(
        &mut self,
        envelope: Box<dyn Any + Send>,
        ctx: &mut ActorContext,
    ) -> ActorResult {
        let started = std::time::Instant::now();
        let result = self.dispatch(envelope, ctx).await;
        self.pipeline_perf.handled(started.elapsed());
        self.pipeline_perf.report_due(self.ledger.current_height());
        result
    }

    async fn on_failure(
        &mut self,
        _ctx: &mut ActorContext,
        error: &neo_actors::ActorRuntimeError,
    ) -> neo_actors::SupervisorDirective {
        tracing::error!(
            target: "neo",
            %error,
            "blockchain actor failed while handling message; restarting actor to preserve pipeline"
        );
        neo_actors::SupervisorDirective::Restart
    }
}

impl Blockchain {
    async fn dispatch(
        &mut self,
        envelope: Box<dyn Any + Send>,
        ctx: &mut ActorContext,
    ) -> ActorResult {
        // `Box::downcast` consumes the envelope; the failed cast returns it by
        // value, so the system envelope is probed from the `Err` arm.
        match envelope.downcast::<BlockchainCommand>() {
            Ok(message) => {
                match *message {
                    BlockchainCommand::PersistCompleted(persist) => {
                        self.handle_persist_completed(persist).await;
                    }
                    BlockchainCommand::Import(import) => self.handle_import(import, ctx).await,
                    BlockchainCommand::FillMemoryPool(fill) => {
                        self.handle_fill_memory_pool(fill, ctx).await;
                    }
                    BlockchainCommand::Reverify(reverify) => {
                        self.handle_reverify(reverify, ctx).await;
                    }
                    BlockchainCommand::InventoryBlock { block, relay } => {
                        self.handle_block_inventory(block, relay, ctx).await?;
                    }
                    BlockchainCommand::InventoryExtensible { payload, relay } => {
                        self.handle_extensible_inventory(payload, relay, ctx)
                            .await?;
                    }
                    BlockchainCommand::PreverifyCompleted(preverify) => {
                        self.handle_preverify_completed(preverify, ctx).await;
                    }
                    BlockchainCommand::Headers(headers) => {
                        self.handle_headers(headers).await;
                    }
                    BlockchainCommand::Idle => self.handle_idle(ctx).await,
                    BlockchainCommand::DrainUnverified => self.handle_drain_unverified(ctx).await,
                    BlockchainCommand::FillCompleted(_) => {}
                    BlockchainCommand::RelayResult(result) => {
                        self.handle_relay_result(result).await;
                    }
                    BlockchainCommand::Initialize => self.initialize().await,
                }
                Ok(())
            }
            // System attachment lives in this crate (see `BlockchainSystemCommand`),
            // so it arrives as a distinct envelope type downcast after
            // `BlockchainCommand`.
            Err(envelope) => match envelope.downcast::<BlockchainSystemCommand>() {
                Ok(message) => {
                    match *message {
                        BlockchainSystemCommand::AttachSystem(context) => {
                            *self.shared_system_context.write() = Some(Arc::clone(&context));
                            self.system_context = Some(context);
                        }
                    }
                    Ok(())
                }
                Err(_) => Ok(()),
            },
        }
    }
}
