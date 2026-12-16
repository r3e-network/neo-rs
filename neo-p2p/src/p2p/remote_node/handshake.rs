//! Handshake bootstrap and reader lifecycle for `RemoteNode`.
use super::{RemoteNode, RemoteNodeCommand};
use crate::p2p::connection::ConnectionState;
use crate::p2p::error::P2PError as NetworkError;
use crate::p2p::messages::{NetworkMessage, ProtocolMessage};
use crate::p2p::timeouts;
use neo_actors::{ActorContext, ActorResult};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Instant;
use tracing::{debug, warn};

fn should_retry_read_timeout(handshake_done: bool) -> bool {
    !handshake_done
}

async fn wait_for_handshake_ready(
    handshake_done: &std::sync::atomic::AtomicBool,
    handshake_notify: &tokio::sync::Notify,
    cancellation: &tokio_util::sync::CancellationToken,
) -> bool {
    loop {
        let notified = handshake_notify.notified();
        if handshake_done.load(Ordering::Acquire) {
            return true;
        }
        tokio::select! {
            () = cancellation.cancelled() => return false,
            () = notified => {}
        }
    }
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

        self.writer.set_state(ConnectionState::Handshaking);

        // Check if compression is allowed based on capabilities (C# parity)
        let allow_compression = !self.local_version.capabilities.iter().any(|c| {
            matches!(
                c,
                crate::p2p::capabilities::NodeCapability::DisableCompression
            )
        });
        self.writer.compression_allowed = allow_compression && self.config.enable_compression;

        self.spawn_reader(ctx);

        let message = NetworkMessage::new(ProtocolMessage::Version(self.local_version.clone()));

        // Send version message immediately on the split write half.
        if let Err(err) = self.writer.send_message_immediate(&message).await {
            let network_error = NetworkError::ConnectionError(err.to_string());
            return self.fail(ctx, network_error).await;
        }

        self.last_sent = Instant::now();
        Ok(())
    }

    pub(super) fn spawn_reader(&mut self, ctx: &ActorContext) {
        if self.reader_spawned {
            return;
        }
        let Some(mut reader) = self.reader.take() else {
            return;
        };

        let actor = ctx.self_ref();
        let endpoint = self.endpoint;
        let handshake_done = Arc::clone(&self.handshake_done);
        let handshake_notify = Arc::clone(&self.handshake_notify);
        let inbound_queued_bytes = Arc::clone(&self.inbound_queued_bytes);
        let inbound_budget_notify = Arc::clone(&self.inbound_budget_notify);
        let cancellation = self.reader_cancellation.child_token();
        // Detached tracked reader task: dropping the handle (rather than
        // awaiting) is intentional; the tracker owns cancellation/teardown.
        drop(self.reader_tasks.spawn(async move {
            loop {
                let done = handshake_done.load(Ordering::Acquire);
                let result = tokio::select! {
                    () = cancellation.cancelled() => break,
                    res = reader.receive_message(done) => res.map(|msg| (msg, done)).map_err(|err| (err, done)),
                };

                match result {
                    Ok((message, was_done)) => {
                        let command = message.command();
                        let weight = super::inbound_message_weight(&message);
                        loop {
                            let current = inbound_queued_bytes.load(Ordering::Acquire);
                            if current == 0
                                || current.saturating_add(weight)
                                    <= super::MAX_INBOUND_QUEUED_BYTES
                            {
                                inbound_queued_bytes.fetch_add(weight, Ordering::AcqRel);
                                break;
                            }
                            let notified = inbound_budget_notify.notified();
                            if inbound_queued_bytes
                                .load(Ordering::Acquire)
                                .saturating_add(weight)
                                <= super::MAX_INBOUND_QUEUED_BYTES
                            {
                                continue;
                            }
                            tokio::select! {
                                () = cancellation.cancelled() => return,
                                () = notified => {}
                            }
                        }
                        let delivered = tokio::select! {
                            () = cancellation.cancelled() => {
                                let _ = inbound_queued_bytes.try_update(
                                    Ordering::AcqRel,
                                    Ordering::Acquire,
                                    |cur| Some(cur.saturating_sub(weight)),
                                );
                                break;
                            }
                            delivered = actor.tell_async(RemoteNodeCommand::Inbound(message)) => delivered,
                        };
                        if let Err(err) = delivered {
                            let _ = inbound_queued_bytes.try_update(
                                Ordering::AcqRel,
                                Ordering::Acquire,
                                |cur| Some(cur.saturating_sub(weight)),
                            );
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
                        if !was_done && command == crate::p2p::MessageCommand::Verack {
                            // Wait for RemoteNode::on_verack to promote handshake_done
                            // before decoding the next frame, avoiding false 16 KiB caps
                            // on pipelined active messages.
                            if !wait_for_handshake_ready(
                                &handshake_done,
                                &handshake_notify,
                                &cancellation,
                            )
                            .await
                            {
                                break;
                            }
                        } else {
                            // Yield once after delivering a message so the actor and
                            // downstream consumers can make progress before another
                            // buffered frame is decoded on the same task poll.
                            tokio::select! {
                                () = cancellation.cancelled() => break,
                                () = tokio::task::yield_now() => {}
                            }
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

    #[tokio::test]
    async fn pipelined_verack_and_large_post_handshake_frame_waits_for_promotion() {
        use super::*;
        use crate::p2p::connection::PeerConnection;
        use crate::p2p::framed::FrameConfig;
        use crate::p2p::payloads::VersionPayload;
        use crate::p2p::payloads::extensible_payload::ExtensiblePayload;
        use std::sync::atomic::AtomicBool;
        use tokio::io::AsyncWriteExt;
        use tokio::net::{TcpListener, TcpStream};
        use tokio::sync::Notify;
        use tokio_util::sync::CancellationToken;

        let Ok(listener) = TcpListener::bind("127.0.0.1:0").await else {
            return;
        };
        let addr = listener.local_addr().expect("listener addr");
        let (client_res, server_res) = tokio::join!(TcpStream::connect(addr), listener.accept());
        let Ok(client_stream) = client_res else {
            return;
        };
        let Ok((mut peer_stream, _)) = server_res else {
            return;
        };

        let mut frame = Vec::new();
        let version = NetworkMessage::new(ProtocolMessage::Version(VersionPayload::create(
            0x4f454e,
            1,
            "/peer".to_string(),
            Vec::new(),
        )));
        frame.extend_from_slice(&version.to_bytes(false).expect("version bytes"));
        let verack = NetworkMessage::new(ProtocolMessage::Verack);
        frame.extend_from_slice(&verack.to_bytes(false).expect("verack bytes"));

        // Post-handshake Extensible (> 16 KiB handshake cap).
        let mut ext = ExtensiblePayload::new();
        ext.category = "test".to_string();
        ext.valid_block_start = 1;
        ext.valid_block_end = 2;
        ext.sender = ext.witness.script_hash();
        ext.data = vec![0x40; 20_000];
        let large_ext = NetworkMessage::new(ProtocolMessage::Extensible(ext));
        let large_bytes = large_ext.to_bytes(false).expect("extensible bytes");
        assert!(large_bytes.len() > 16 * 1024);
        frame.extend_from_slice(&large_bytes);

        peer_stream.write_all(&frame).await.expect("pipeline write");

        let conn = PeerConnection::new(client_stream, addr, true, FrameConfig::default());
        let (mut reader, _writer) = conn.into_split();

        let handshake_done = Arc::new(AtomicBool::new(false));
        let handshake_notify = Arc::new(Notify::new());
        let cancel = CancellationToken::new();

        let m1 = reader
            .receive_message(handshake_done.load(Ordering::Acquire))
            .await
            .expect("version");
        assert_eq!(m1.command(), crate::p2p::MessageCommand::Version);
        let m2 = reader
            .receive_message(handshake_done.load(Ordering::Acquire))
            .await
            .expect("verack");
        assert_eq!(m2.command(), crate::p2p::MessageCommand::Verack);

        let waiter_done = Arc::clone(&handshake_done);
        let waiter_notify = Arc::clone(&handshake_notify);
        let waiter_cancel = cancel.clone();
        let waiter = tokio::spawn(async move {
            wait_for_handshake_ready(&waiter_done, &waiter_notify, &waiter_cancel).await
        });

        tokio::task::yield_now().await;
        handshake_done.store(true, Ordering::Release);
        handshake_notify.notify_waiters();
        assert!(waiter.await.expect("waiter join"));

        let m3 = reader
            .receive_message(handshake_done.load(Ordering::Acquire))
            .await
            .expect("large post-verack Extensible must decode after handshake promotion");
        assert_eq!(m3.command(), crate::p2p::MessageCommand::Extensible);
    }
}
