//! Handshake bootstrap and reader lifecycle for `RemoteNode`.
use super::{RemoteNode, RemoteNodeCommand};
use crate::p2p::connection::{ConnectionState, ReceiveStep};
use crate::p2p::error::P2PError as NetworkError;
use crate::p2p::messages::{NetworkMessage, ProtocolMessage};
use crate::p2p::timeouts;
use neo_actors::{ActorContext, ActorResult};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use tokio::task::yield_now;
use tracing::{debug, warn};

/// Pause between stepwise reads while no bytes have arrived, so queued writers
/// acquire the connection lock between read steps (R11).
const RECEIVE_STEP_YIELD: Duration = Duration::from_millis(1);

fn should_retry_read_timeout(handshake_done: bool) -> bool {
    !handshake_done
}

impl RemoteNode {
    pub(super) async fn start_protocol(&mut self, ctx: &mut ActorContext) -> ActorResult {
        debug!(
            target: "neo",
            endpoint = %self.endpoint,
            reader_spawned = self.reader_spawned,
            "starting protocol handshake"
        );
        self.ensure_timer(ctx);
        self.arm_handshake_timeout(ctx);
        self.spawn_reader(ctx);

        let mut connection = self.connection.lock().await;
        connection.set_state(ConnectionState::Handshaking);

        // Check if compression is allowed based on capabilities (C# parity)
        let allow_compression = !self.local_version.capabilities.iter().any(|c| {
            matches!(
                c,
                crate::p2p::capabilities::NodeCapability::DisableCompression
            )
        });
        connection.compression_allowed = allow_compression && self.config.enable_compression;

        let message = NetworkMessage::new(ProtocolMessage::Version(self.local_version.clone()));

        // Send version message
        if let Err(err) = connection.send_message(&message).await {
            drop(connection);
            let network_error = NetworkError::ConnectionError(err.to_string());
            return self.fail(ctx, network_error).await;
        }

        // Flush immediately for handshake messages to ensure timely delivery
        if let Err(err) = connection.flush().await {
            drop(connection);
            let network_error =
                NetworkError::ConnectionError(format!("Failed to flush version: {err}"));
            return self.fail(ctx, network_error).await;
        }

        drop(connection);
        self.last_sent = Instant::now();
        Ok(())
    }

    pub(super) fn spawn_reader(&mut self, ctx: &ActorContext) {
        if self.reader_spawned {
            return;
        }

        let actor = ctx.self_ref();
        let connection = Arc::clone(&self.connection);
        let endpoint = self.endpoint;
        let handshake_done = Arc::clone(&self.handshake_done);
        let cancellation = self.reader_cancellation.child_token();
        // Detached tracked reader task: dropping the handle (rather than
        // awaiting) is intentional; the tracker owns cancellation/teardown.
        drop(self.reader_tasks.spawn(async move {
            loop {
                let result = tokio::select! {
                    () = cancellation.cancelled() => break,
                    result = async {
                        // R11: receive in short steps and RELEASE the
                        // connection lock between steps, so outbound sends
                        // are not blocked for a whole read timeout while the
                        // peer is silent. `receive_message_step` enforces the
                        // overall active read deadline across steps.
                        let done = handshake_done.load(Ordering::Relaxed);
                        loop {
                            let step = {
                                let mut guard = connection.lock().await;
                                guard.receive_message_step(done).await
                            };
                            match step {
                                Ok(ReceiveStep::Message(message)) => {
                                    return Ok((message, done));
                                }
                                // The lock is already released here, so queued
                                // writers get their turn either way. Bytes that
                                // arrived are decoded at once: sleeping first
                                // taxed every streamed block with a full
                                // millisecond.
                                Ok(ReceiveStep::Pending) => yield_now().await,
                                Ok(ReceiveStep::Idle) => {
                                    tokio::time::sleep(RECEIVE_STEP_YIELD).await;
                                }
                                // Preserve the mode that selected this read's deadline. The
                                // actor may complete the handshake while the read is in flight.
                                Err(err) => return Err((err, done)),
                            }
                        }
                    } => result,
                };

                match result {
                    Ok((message, _done)) => {
                        let command = message.command();
                        let delivered = tokio::select! {
                            () = cancellation.cancelled() => break,
                            delivered = actor.tell_async(RemoteNodeCommand::Inbound(message)) => delivered,
                        };
                        if let Err(err) = delivered {
                            warn!(target: "neo", error = %err, "failed to deliver inbound message to remote node actor");
                            break;
                        } else {
                            debug!(
                                target: "neo",
                                endpoint = %endpoint,
                                ?command,
                                "enqueued inbound message to actor"
                            );
                        }
                    }
                    Err((error, done)) => {
                        let is_timeout = error.is_timeout();
                        if is_timeout && should_retry_read_timeout(done) {
                            warn!(
                                target: "neo",
                                endpoint = %endpoint,
                                "handshake read timed out"
                            );
                            timeouts::inc_handshake_timeout();
                            // Keep the reader alive; the explicit handshake timer owns teardown.
                            continue;
                        }
                        if is_timeout {
                            debug!(
                                target: "neo",
                                endpoint = %endpoint,
                                "read loop timed out during active session"
                            );
                            timeouts::inc_read_timeout();
                        }

                        debug!(
                            target: "neo",
                            endpoint = %endpoint,
                            error = %error,
                            "read loop encountered network error"
                        );
                        let _ = actor.tell(RemoteNodeCommand::ConnectionError { error });
                        break;
                    }
                }

                tokio::select! {
                    () = cancellation.cancelled() => break,
                    () = yield_now() => {}
                }
            }
        }));
        self.reader_spawned = true;
    }

    pub(super) async fn stop_reader(&mut self) {
        self.reader_cancellation.cancel();
        self.reader_tasks.close();
        if tokio::time::timeout(
            super::READER_TASK_SHUTDOWN_TIMEOUT,
            self.reader_tasks.wait(),
        )
        .await
        .is_err()
        {
            warn!(
                target: "neo",
                endpoint = %self.endpoint,
                "timed out waiting for remote node reader task to stop"
            );
        }
    }

    pub(super) fn arm_handshake_timeout(&mut self, ctx: &ActorContext) {
        if self.handshake_timeout.is_some() {
            return;
        }

        let actor = ctx.self_ref();
        let handle = ctx.schedule_tell_once_cancelable(
            self.config.handshake_timeout,
            &actor,
            RemoteNodeCommand::HandshakeTimeout,
            None,
        );
        self.handshake_timeout = Some(handle);
    }

    pub(super) fn cancel_handshake_timeout(&mut self) {
        if let Some(timeout) = self.handshake_timeout.take() {
            timeout.cancel();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::should_retry_read_timeout;

    #[test]
    fn handshake_read_timeout_waits_for_explicit_deadline() {
        assert!(should_retry_read_timeout(false));
    }

    #[test]
    fn active_read_timeout_is_terminal() {
        assert!(!should_retry_read_timeout(true));
    }
}
