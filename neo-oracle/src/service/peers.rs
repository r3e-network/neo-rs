//! Operator-visible Oracle signature exchange. An RPC acknowledgement
//! never establishes threshold approval, local admission or finality.

use super::SIGNATURE_SEND_TIMEOUT;
use crate::OracleHttpsProtocol;
use futures::{StreamExt, stream};
use serde_json::Value;
use std::sync::atomic::{AtomicU64, Ordering};

/// Counts since this process started, including retries. No endpoint,
/// transaction, signature or request body is included in a status report.
#[derive(Clone, Copy, Debug, Default, serde::Serialize)]
pub struct OracleProgress {
    /// Operator-configured RPC destinations. Their availability is unknown.
    pub endpoints: usize,
    /// Requests currently being processed locally.
    pub in_flight: usize,
    /// Pending response tasks, including those awaiting signatures.
    pub pending: usize,
    /// Inbound submissions that completed the local RPC method successfully.
    pub submissions_received: u64,
    /// Outbound submissions acknowledged by the remote RPC method.
    pub peer_acks: u64,
    /// Outbound attempts without a matching successful JSON-RPC response.
    pub peer_failures: u64,
    /// Responses accepted by the local relay queue for further verification.
    pub relay_queued: u64,
    /// Attempts that could not enter the local relay queue.
    pub relay_errors: u64,
    /// Responses whose host reported successful local admission.
    pub admitted: u64,
    /// Responses the host already had in the ledger or pool.
    pub already_known: u64,
    /// Responses that did not pass local admission, excluding duplicates.
    pub not_admitted: u64,
    /// Last negative host verdict. Never includes transaction or request data.
    pub last_rejection: Option<&'static str>,
    /// Single resubmissions of signed responses after a local failure.
    pub retries_queued: u64,
    /// Queued submissions for which the host has not reported an outcome.
    pub unconfirmed: u64,
}

#[derive(Debug, Default)]
pub(super) struct Coordination {
    pub(super) submissions_received: AtomicU64,
    pub(super) relay_queued: AtomicU64,
    pub(super) relay_errors: AtomicU64,
    peer_acks: AtomicU64,
    peer_failures: AtomicU64,
}

impl Coordination {
    pub(super) fn progress(
        &self,
        endpoints: usize,
        in_flight: usize,
        pending: usize,
    ) -> OracleProgress {
        let queued = self.relay_queued.load(Ordering::Relaxed);
        OracleProgress {
            endpoints,
            in_flight,
            pending,
            submissions_received: self.submissions_received.load(Ordering::Relaxed),
            peer_acks: self.peer_acks.load(Ordering::Relaxed),
            peer_failures: self.peer_failures.load(Ordering::Relaxed),
            relay_queued: queued,
            relay_errors: self.relay_errors.load(Ordering::Relaxed),
            unconfirmed: queued,
            ..OracleProgress::default()
        }
    }

    pub(super) async fn broadcast(
        &self,
        https: &OracleHttpsProtocol,
        nodes: &[String],
        payload: &Value,
        rpc_id: u64,
    ) {
        let Ok(client) = https.peer_client() else {
            self.peer_failures
                .fetch_add(nodes.len() as u64, Ordering::Relaxed);
            tracing::warn!(target: "neo::oracle", "could not initialize Oracle peer client");
            return;
        };
        // One slow endpoint should not serialize the entire response group.
        // Keep endpoint URLs and untrusted reply contents out of diagnostics.
        stream::iter(nodes.iter().enumerate())
            .for_each_concurrent(4, |(index, node)| async move {
                let reply = client
                    .post(node)
                    .timeout(SIGNATURE_SEND_TIMEOUT)
                    .json(payload)
                    .send()
                    .await;
                let confirmed = match reply {
                    Ok(response) => acknowledged(response, rpc_id).await,
                    Err(_) => false,
                };
                if confirmed {
                    self.peer_acks.fetch_add(1, Ordering::Relaxed);
                } else {
                    self.peer_failures.fetch_add(1, Ordering::Relaxed);
                    tracing::warn!(
                        target: "neo::oracle", index, rpc_id,
                        "Oracle peer did not acknowledge submission"
                    );
                }
            })
            .await;
    }
}

// Both this node and Neo v3.11.6 return an empty object on success.
// A peer can reply with HTTP 200 and a JSON-RPC error.
const MAX_REPLY: usize = 8192;

async fn acknowledged(mut response: reqwest::Response, rpc_id: u64) -> bool {
    if !response.status().is_success() {
        return false;
    }
    let mut body = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) if chunk.len() <= MAX_REPLY - body.len() => {
                body.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            _ => return false,
        }
    }
    serde_json::from_slice::<Value>(&body).is_ok_and(|reply| {
        reply["jsonrpc"] == "2.0"
            && reply["id"].as_u64() == Some(rpc_id)
            && reply["error"].is_null()
            && reply["result"].is_object()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn only_matching_successful_rpc_replies_are_acknowledged() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let valid = json!({"jsonrpc":"2.0","id":7,"result":{}});
        let mut padded = valid.to_string();
        padded.extend(std::iter::repeat_n(' ', MAX_REPLY - padded.len()));
        let replies = [
            (200, valid.to_string()),
            (200, padded.clone()),
            (200, padded + " "),
            (
                200,
                json!({"jsonrpc":"2.0","id":7,"error":{"code":-508}}).to_string(),
            ),
            (
                200,
                json!({"jsonrpc":"2.0","id":7,"error":{"code":-1},"result":{}}).to_string(),
            ),
            (200, json!({"jsonrpc":"2.0","id":6,"result":{}}).to_string()),
            (
                200,
                json!({"jsonrpc":"2.0","id":7,"result":false}).to_string(),
            ),
            (200, "not-json".into()),
            (503, valid.to_string()),
        ];
        let count = replies.len();
        let server = tokio::spawn(async move {
            for (status, reply) in replies {
                let (mut connection, _) = listener.accept().await.unwrap();
                let mut buffer = [0; 1024];
                let mut used = 0;
                loop {
                    let n = connection.read(&mut buffer[used..]).await.unwrap();
                    assert!(n > 0);
                    used += n;
                    let data = String::from_utf8_lossy(&buffer[..used]);
                    if let Some((headers, body)) = data.split_once("\r\n\r\n") {
                        let length: usize = headers
                            .to_ascii_lowercase()
                            .lines()
                            .find_map(|line| line.strip_prefix("content-length: ")?.parse().ok())
                            .unwrap();
                        if body.len() == length {
                            break;
                        }
                    }
                }
                let msg = format!(
                    "HTTP/1.1 {status} Test\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                    reply.len()
                );
                connection.write_all(msg.as_bytes()).await.unwrap();
            }
        });
        let telemetry = Coordination::default();
        let nodes = vec![format!("http://{address}/"); count];
        telemetry
            .broadcast(&OracleHttpsProtocol::new(), &nodes, &json!({"id":7}), 7)
            .await;
        server.await.unwrap();
        let result = telemetry.progress(count, 0, 0);
        assert_eq!(result.peer_acks, 2);
        assert_eq!(result.peer_failures, count as u64 - 2);
        assert_eq!(result.submissions_received, 0);
        assert_eq!(result.relay_queued, 0);
    }
}
