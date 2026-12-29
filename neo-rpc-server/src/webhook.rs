//! Enterprise HMAC-SHA256 signed webhook envelopes and replay-resistant verification.
//!
//! Produces deterministic `X-Neo-Signature-256: sha256=<hex>` headers signed over
//! `<unix_timestamp>.<raw_json_body>` so subscribers can verify authenticity and
//! reject replayed deliveries outside the configured clock-skew window.

use crate::rpc_error::RpcError;
use crate::ws::{WsEvent, WsEventBridge};
use neo_cryptography::{Hex, ct_hash_eq, hmac_sha256};
use serde::{Deserialize, Serialize};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{broadcast, mpsc};
use tokio::task::JoinHandle;
use tracing::{debug, warn};
use zeroize::Zeroizing;

/// HTTP header carrying the Unix timestamp (seconds) bound into the signature.
pub const WEBHOOK_TIMESTAMP_HEADER: &str = "X-Neo-Timestamp";

/// HTTP header carrying the `sha256=<64-hex>` HMAC-SHA256 signature.
pub const WEBHOOK_SIGNATURE_HEADER: &str = "X-Neo-Signature-256";

/// Default maximum accepted clock skew for webhook replay protection (5 minutes).
pub const DEFAULT_MAX_WEBHOOK_SKEW_SECS: u64 = 300;

/// Serializable webhook delivery envelope emitted by Neo RPC event dispatchers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebhookEnvelope {
    /// Event topic (`block_added`, `notification`, `state_root`, `hardfork_alert`).
    pub event: String,
    /// Monotonic delivery timestamp in Unix seconds.
    pub timestamp_unix_secs: u64,
    /// Network magic identifying the emitting Neo N3 network.
    pub network: u32,
    /// Event payload body.
    pub data: serde_json::Value,
}

/// Returns `true` when `ip` targets a disallowed internal/private address
/// according to the shared [`neo_p2p::ssrf::is_internal_ip`] policy.
#[must_use]
pub fn is_disallowed_webhook_ip(ip: std::net::IpAddr) -> bool {
    neo_p2p::ssrf::is_internal_ip(ip)
}

/// Validates that a webhook destination URL uses `http://` or `https://` with a
/// non-empty host, rejecting loopback, private, link-local/metadata, and
/// `localhost` destinations unless `allow_private` is explicitly `true`.
pub fn validate_webhook_url_with_policy(
    raw_url: &str,
    allow_private: bool,
) -> Result<(), RpcError> {
    if raw_url.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(RpcError::invalid_params()
            .with_data("webhook URL must not contain whitespace or control characters"));
    }
    let Some(rest) = raw_url
        .strip_prefix("https://")
        .or_else(|| raw_url.strip_prefix("http://"))
    else {
        return Err(
            RpcError::invalid_params().with_data("webhook URL must start with https:// or http://")
        );
    };
    if rest.is_empty() || matches!(rest.as_bytes()[0], b'/' | b'?' | b'#' | b':') {
        return Err(
            RpcError::invalid_params().with_data("webhook URL must include a non-empty host")
        );
    }
    let parsed = url::Url::parse(raw_url).map_err(|err| {
        RpcError::invalid_params().with_data(format!("invalid webhook URL: {err}"))
    })?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(
            RpcError::invalid_params().with_data("webhook URL must start with https:// or http://")
        );
    }
    let Some(host) = parsed.host() else {
        return Err(
            RpcError::invalid_params().with_data("webhook URL must include a non-empty host")
        );
    };
    match host {
        url::Host::Ipv4(v4) => {
            if neo_p2p::ssrf::is_blocked_by_ssrf_policy(std::net::IpAddr::V4(v4), allow_private) {
                return Err(RpcError::invalid_params().with_data(if allow_private {
                    format!("webhook URL IP '{v4}' is blocked by SSRF policy")
                } else {
                    format!(
                        "webhook URL IP '{v4}' is blocked by SSRF policy (set allow_private to override)"
                    )
                }));
            }
        }
        url::Host::Ipv6(v6) => {
            if neo_p2p::ssrf::is_blocked_by_ssrf_policy(std::net::IpAddr::V6(v6), allow_private) {
                return Err(RpcError::invalid_params().with_data(if allow_private {
                    format!("webhook URL IP '{v6}' is blocked by SSRF policy")
                } else {
                    format!(
                        "webhook URL IP '{v6}' is blocked by SSRF policy (set allow_private to override)"
                    )
                }));
            }
        }
        url::Host::Domain(domain) => {
            let lower = domain.trim_end_matches('.').to_ascii_lowercase();
            if lower.is_empty() {
                return Err(RpcError::invalid_params()
                    .with_data("webhook URL must include a non-empty host"));
            }
            if neo_p2p::ssrf::is_cloud_metadata_hostname(domain) {
                return Err(RpcError::invalid_params().with_data(format!(
                    "webhook URL host '{domain}' is blocked by SSRF policy"
                )));
            }
            if !allow_private && neo_p2p::ssrf::is_localhost_name(domain) {
                return Err(RpcError::invalid_params().with_data(format!(
                    "webhook URL host '{domain}' is blocked by SSRF policy (set allow_private to override)"
                )));
            }
        }
    }
    Ok(())
}

/// Validates a webhook destination URL with SSRF protections enabled (`allow_private = false`).
pub fn validate_webhook_url(raw_url: &str) -> Result<(), RpcError> {
    validate_webhook_url_with_policy(raw_url, false)
}

/// Builds the signed HMAC-SHA256 header value (`sha256=<hex>`) over
/// `<timestamp_unix_secs>.<body_bytes>`.
pub fn sign_webhook_body(
    secret: &[u8],
    timestamp_unix_secs: u64,
    body: &[u8],
) -> Result<String, RpcError> {
    if secret.is_empty() {
        return Err(
            RpcError::invalid_params().with_data("webhook signing secret must not be empty")
        );
    }
    let prefix = format!("{timestamp_unix_secs}.");
    let mut signed = Vec::with_capacity(prefix.len() + body.len());
    signed.extend_from_slice(prefix.as_bytes());
    signed.extend_from_slice(body);
    let mac = hmac_sha256(secret, &signed)
        .map_err(|e| RpcError::internal_server_error().with_data(e.to_string()))?;
    Ok(format!("sha256={}", Hex::encode(mac)))
}

/// Verifies a received webhook signature in constant time and enforces `max_skew_secs`.
pub fn verify_webhook_signature(
    secret: &[u8],
    timestamp_unix_secs: u64,
    now_unix_secs: u64,
    body: &[u8],
    signature_header: &str,
    max_skew_secs: u64,
) -> Result<(), RpcError> {
    if secret.is_empty() {
        return Err(
            RpcError::invalid_params().with_data("webhook signing secret must not be empty")
        );
    }
    let skew = now_unix_secs.abs_diff(timestamp_unix_secs);
    if skew > max_skew_secs {
        return Err(RpcError::invalid_params().with_data(format!(
            "webhook timestamp skew {skew}s exceeds limit {max_skew_secs}s"
        )));
    }
    let hex_sig = signature_header
        .trim()
        .strip_prefix("sha256=")
        .ok_or_else(|| {
            RpcError::invalid_params().with_data("webhook signature must begin with 'sha256='")
        })?;
    let provided_vec = Hex::decode(hex_sig)
        .map_err(|_| RpcError::invalid_params().with_data("invalid hex signature"))?;
    let provided: [u8; 32] = provided_vec
        .try_into()
        .map_err(|_| RpcError::invalid_params().with_data("webhook signature must be 32 bytes"))?;

    let prefix = format!("{timestamp_unix_secs}.");
    let mut signed = Vec::with_capacity(prefix.len() + body.len());
    signed.extend_from_slice(prefix.as_bytes());
    signed.extend_from_slice(body);
    let expected = hmac_sha256(secret, &signed)
        .map_err(|e| RpcError::internal_server_error().with_data(e.to_string()))?;
    if !ct_hash_eq(&expected, &provided) {
        return Err(RpcError::invalid_params().with_data("webhook HMAC-SHA256 signature mismatch"));
    }
    Ok(())
}

/// Default bounded queue capacity for outbound webhook events.
pub const DEFAULT_WEBHOOK_QUEUE_CAPACITY: usize = 256;

/// Default maximum retry attempts after the initial failed delivery.
pub const DEFAULT_WEBHOOK_MAX_RETRIES: usize = 3;

/// Default base exponential backoff delay between failed deliveries.
pub const DEFAULT_WEBHOOK_BASE_BACKOFF: Duration = Duration::from_millis(100);

/// Default per-delivery timeout enforced by [`WebhookDispatcher`].
pub const DEFAULT_WEBHOOK_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// Validated webhook subscriber target with zeroized HMAC signing secret.
#[derive(Clone)]
pub struct WebhookTarget {
    url: String,
    secret: Zeroizing<Vec<u8>>,
    events: Vec<String>,
}

impl std::fmt::Debug for WebhookTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebhookTarget")
            .field("url", &"<redacted>")
            .field("events", &self.events)
            .field("secret", &"<redacted>")
            .finish()
    }
}

impl WebhookTarget {
    /// Creates a validated webhook target with SSRF protection enabled
    /// (`events` empty subscribes to all topics).
    pub fn new(
        url: impl Into<String>,
        secret: Vec<u8>,
        events: Vec<String>,
    ) -> Result<Self, RpcError> {
        Self::new_with_policy(url, secret, events, false)
    }

    /// Creates a validated webhook target with explicit private-address policy.
    pub fn new_with_policy(
        url: impl Into<String>,
        secret: Vec<u8>,
        events: Vec<String>,
        allow_private: bool,
    ) -> Result<Self, RpcError> {
        let url = url.into();
        validate_webhook_url_with_policy(&url, allow_private)?;
        if secret.is_empty() {
            return Err(
                RpcError::invalid_params().with_data("webhook signing secret must not be empty")
            );
        }
        Ok(Self {
            url,
            secret: Zeroizing::new(secret),
            events,
        })
    }

    /// Destination URL for this target.
    #[must_use]
    pub fn url(&self) -> &str {
        &self.url
    }

    /// Returns whether this target subscribes to `event_name`.
    #[must_use]
    pub fn matches_event(&self, event_name: &str) -> bool {
        self.events.is_empty() || self.events.iter().any(|e| e == event_name)
    }
}

/// Signed outbound webhook HTTP delivery request passed to a [`WebhookTransport`].
#[derive(Clone, PartialEq, Eq)]
pub struct WebhookDelivery {
    /// Target URL to receive the HTTP POST request.
    pub url: String,
    /// Event topic matching [`WebhookEnvelope::event`].
    pub event: String,
    /// Unix timestamp bound into the HMAC-SHA256 signature.
    pub timestamp_unix_secs: u64,
    /// Value for [`WEBHOOK_SIGNATURE_HEADER`].
    pub signature_header: String,
    /// UTF-8 JSON body bytes matching [`WebhookEnvelope`].
    pub body: Vec<u8>,
}

impl std::fmt::Debug for WebhookDelivery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebhookDelivery")
            .field("event", &self.event)
            .field("timestamp_unix_secs", &self.timestamp_unix_secs)
            .field("body_len", &self.body.len())
            .finish_non_exhaustive()
    }
}

/// Async transport callback performing one outbound HTTP POST delivery.
pub type WebhookTransport = Arc<
    dyn Fn(WebhookDelivery) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send>>
        + Send
        + Sync,
>;

/// Runtime configuration for [`WebhookDispatcher`].
#[derive(Debug, Clone)]
pub struct WebhookConfig {
    /// Configured webhook targets.
    pub targets: Vec<WebhookTarget>,
    /// Bounded queue size; events arriving when full are dropped without blocking consensus.
    pub queue_capacity: usize,
    /// Retry attempts after an initial delivery failure.
    pub max_retries: usize,
    /// Base delay for exponential backoff (`base_backoff * 2^attempt`).
    pub base_backoff: Duration,
    /// Per-attempt timeout.
    pub request_timeout: Duration,
}

impl Default for WebhookConfig {
    fn default() -> Self {
        Self {
            targets: Vec::new(),
            queue_capacity: DEFAULT_WEBHOOK_QUEUE_CAPACITY,
            max_retries: DEFAULT_WEBHOOK_MAX_RETRIES,
            base_backoff: DEFAULT_WEBHOOK_BASE_BACKOFF,
            request_timeout: DEFAULT_WEBHOOK_REQUEST_TIMEOUT,
        }
    }
}

/// Snapshot of webhook delivery counters.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WebhookStatsSnapshot {
    /// Total envelopes accepted into the bounded queue.
    pub enqueued: u64,
    /// Total target deliveries acknowledged as succeeded.
    pub delivered: u64,
    /// Total envelopes dropped due to queue saturation or shutdown.
    pub dropped: u64,
    /// Total target deliveries that exhausted all retries.
    pub failed: u64,
    /// Total retry attempts issued after initial failures.
    pub retries: u64,
}

#[derive(Debug, Default)]
struct WebhookStats {
    enqueued: AtomicU64,
    delivered: AtomicU64,
    dropped: AtomicU64,
    failed: AtomicU64,
    retries: AtomicU64,
}

impl WebhookStats {
    fn snapshot(&self) -> WebhookStatsSnapshot {
        WebhookStatsSnapshot {
            enqueued: self.enqueued.load(Ordering::Relaxed),
            delivered: self.delivered.load(Ordering::Relaxed),
            dropped: self.dropped.load(Ordering::Relaxed),
            failed: self.failed.load(Ordering::Relaxed),
            retries: self.retries.load(Ordering::Relaxed),
        }
    }
}

/// Cloneable producer handle feeding a background [`WebhookDispatcher`].
#[derive(Debug, Clone)]
pub struct WebhookHandle {
    tx: mpsc::Sender<WebhookEnvelope>,
    stats: Arc<WebhookStats>,
}

impl WebhookHandle {
    /// Non-blocking enqueue; returns `false` and increments `dropped` if the queue is full or closed.
    pub fn try_enqueue(&self, envelope: WebhookEnvelope) -> bool {
        match self.tx.try_send(envelope) {
            Ok(()) => {
                self.stats.enqueued.fetch_add(1, Ordering::Relaxed);
                true
            }
            Err(_) => {
                self.stats.dropped.fetch_add(1, Ordering::Relaxed);
                false
            }
        }
    }

    /// Returns a snapshot of dispatcher delivery counters.
    #[must_use]
    pub fn stats(&self) -> WebhookStatsSnapshot {
        self.stats.snapshot()
    }
}

/// Bounded asynchronous webhook dispatcher with HMAC-SHA256 signing and retry backoff.
#[derive(Debug)]
pub struct WebhookDispatcher;

impl WebhookDispatcher {
    /// Spawns a background dispatcher consuming envelopes until all [`WebhookHandle`]s drop.
    pub fn spawn(
        config: WebhookConfig,
        transport: WebhookTransport,
    ) -> (WebhookHandle, JoinHandle<()>) {
        let (tx, mut rx) = mpsc::channel::<WebhookEnvelope>(config.queue_capacity.max(1));
        let stats = Arc::new(WebhookStats::default());
        let worker_stats = Arc::clone(&stats);
        let worker = tokio::spawn(async move {
            while let Some(envelope) = rx.recv().await {
                let body = match serde_json::to_vec(&envelope) {
                    Ok(body) => body,
                    Err(err) => {
                        warn!(target: "neo::rpc::webhook", error = %err, "failed to serialize webhook envelope");
                        worker_stats.failed.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                };
                for (target_index, target) in config.targets.iter().enumerate() {
                    if !target.matches_event(&envelope.event) {
                        continue;
                    }
                    let signature_header = match sign_webhook_body(
                        &target.secret,
                        envelope.timestamp_unix_secs,
                        &body,
                    ) {
                        Ok(sig) => sig,
                        Err(err) => {
                            warn!(target: "neo::rpc::webhook", target_index, error = %err, "failed to sign webhook");
                            worker_stats.failed.fetch_add(1, Ordering::Relaxed);
                            continue;
                        }
                    };
                    let delivery = WebhookDelivery {
                        url: target.url.clone(),
                        event: envelope.event.clone(),
                        timestamp_unix_secs: envelope.timestamp_unix_secs,
                        signature_header,
                        body: body.clone(),
                    };
                    deliver_with_retry(&transport, delivery, &config, &worker_stats, target_index)
                        .await;
                }
            }
        });
        (WebhookHandle { tx, stats }, worker)
    }
}

async fn deliver_with_retry(
    transport: &WebhookTransport,
    delivery: WebhookDelivery,
    config: &WebhookConfig,
    stats: &WebhookStats,
    target_index: usize,
) {
    for attempt in 0..=config.max_retries {
        if attempt > 0 {
            stats.retries.fetch_add(1, Ordering::Relaxed);
            let shift = (attempt - 1).min(10) as u32;
            let delay = config.base_backoff.saturating_mul(1u32 << shift);
            tokio::time::sleep(delay).await;
        }
        let outcome =
            tokio::time::timeout(config.request_timeout, transport(delivery.clone())).await;
        match outcome {
            Ok(Ok(())) => {
                stats.delivered.fetch_add(1, Ordering::Relaxed);
                return;
            }
            Ok(Err(err)) => {
                debug!(
                    target: "neo::rpc::webhook",
                    target_index,
                    event = %delivery.event,
                    attempt,
                    error = %err,
                    "webhook delivery failed"
                );
            }
            Err(_) => {
                debug!(
                    target: "neo::rpc::webhook",
                    target_index,
                    event = %delivery.event,
                    attempt,
                    "webhook delivery timed out"
                );
            }
        }
    }
    stats.failed.fetch_add(1, Ordering::Relaxed);
}

/// Converts a live [`WsEvent`] into a signed-ready [`WebhookEnvelope`].
#[must_use]
pub fn envelope_from_ws_event(
    event: &WsEvent,
    network: u32,
    timestamp_unix_secs: u64,
) -> WebhookEnvelope {
    let data = serde_json::to_value(event).unwrap_or(serde_json::Value::Null);
    WebhookEnvelope {
        event: event.event_type().as_str().to_string(),
        timestamp_unix_secs,
        network,
        data,
    }
}

/// Subscribes to `bridge` and forwards events into `handle` without blocking producers.
pub fn spawn_ws_webhook_pump(
    bridge: Arc<WsEventBridge>,
    handle: WebhookHandle,
    network: u32,
) -> JoinHandle<()> {
    let mut rx = bridge.subscribe();
    tokio::spawn(async move {
        loop {
            match rx.recv().await {
                Ok(event) => {
                    let now = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map_or(0, |d| d.as_secs());
                    let _ = handle.try_enqueue(envelope_from_ws_event(&event, network, now));
                }
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    warn!(target: "neo::rpc::webhook", skipped, "webhook WS bridge lagged");
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn webhook_diagnostics_omit_delivery_credentials_and_payloads() {
        let url = "https://events.example.test/push?dest=private-route";
        let target = WebhookTarget::new(url, b"private-secret".to_vec(), vec![]).unwrap();
        let delivery = WebhookDelivery {
            url: url.into(),
            event: "notification".into(),
            timestamp_unix_secs: 1,
            signature_header: "private-signature".into(),
            body: b"private-body".to_vec(),
        };
        let report = format!("{target:?} {delivery:?}");
        assert!(!report.contains("private-"));
        assert!(!report.contains(&format!("{:?}", delivery.body)));
        assert!(!report.contains(&format!("{:?}", b"private-secret")));
        assert!(report.contains("notification"));
    }

    #[test]
    fn webhook_hmac_signs_verifies_and_rejects_tamper_wrong_secret_and_replay() {
        let secret = b"super-secret-signing-key";
        let env = WebhookEnvelope {
            event: "block_added".to_string(),
            timestamp_unix_secs: 1_700_000_000,
            network: 860_833_102,
            data: serde_json::json!({ "height": 12345 }),
        };
        let body = serde_json::to_vec(&env).expect("serialize");
        let sig = sign_webhook_body(secret, env.timestamp_unix_secs, &body).expect("sign");
        assert!(sig.starts_with("sha256="));

        verify_webhook_signature(
            secret,
            env.timestamp_unix_secs,
            env.timestamp_unix_secs + 12,
            &body,
            &sig,
            DEFAULT_MAX_WEBHOOK_SKEW_SECS,
        )
        .expect("valid signature");

        let mut tampered = body.clone();
        tampered[0] ^= 0x01;
        assert!(
            verify_webhook_signature(
                secret,
                env.timestamp_unix_secs,
                env.timestamp_unix_secs,
                &tampered,
                &sig,
                DEFAULT_MAX_WEBHOOK_SKEW_SECS,
            )
            .is_err()
        );
        assert!(
            verify_webhook_signature(
                b"other-secret",
                env.timestamp_unix_secs,
                env.timestamp_unix_secs,
                &body,
                &sig,
                DEFAULT_MAX_WEBHOOK_SKEW_SECS,
            )
            .is_err()
        );
        assert!(
            verify_webhook_signature(
                secret,
                env.timestamp_unix_secs,
                env.timestamp_unix_secs + DEFAULT_MAX_WEBHOOK_SKEW_SECS + 1,
                &body,
                &sig,
                DEFAULT_MAX_WEBHOOK_SKEW_SECS,
            )
            .is_err()
        );

        validate_webhook_url("https://hooks.example.com/neo").expect("https valid");
        validate_webhook_url_with_policy("http://127.0.0.1:8080/hook", true)
            .expect("explicit allow_private permits loopback");
        assert!(validate_webhook_url("http://127.0.0.1:8080/hook").is_err());
        assert!(validate_webhook_url("http://169.254.169.254/latest/meta-data/").is_err());
        assert!(validate_webhook_url("http://10.0.0.1/hook").is_err());
        assert!(validate_webhook_url("http://[::1]:8080/hook").is_err());
        assert!(validate_webhook_url("http://[::ffff:169.254.169.254]/hook").is_err());
        assert!(validate_webhook_url("http://2852039166/latest/meta-data/").is_err());
        assert!(validate_webhook_url("http://0xA9FEa9fe/latest/meta-data/").is_err());
        assert!(validate_webhook_url("http://0177.0.0.1/hook").is_err());
        assert!(validate_webhook_url("http://127.1/hook").is_err());
        assert!(validate_webhook_url("http://localhost:8080/hook").is_err());
        assert!(validate_webhook_url("http://localhost./hook").is_err());
        assert!(validate_webhook_url("http://metadata.google.internal./").is_err());
        assert!(validate_webhook_url("ftp://hooks.example.com").is_err());
        assert!(validate_webhook_url("https:///missing-host").is_err());
    }

    #[tokio::test]
    async fn dispatcher_signs_filters_retries_and_drops_when_full() {
        use std::sync::Mutex;
        let secret = b"dispatch-secret".to_vec();
        let target = WebhookTarget::new(
            "https://hooks.example.com/neo",
            secret.clone(),
            vec!["block_added".to_string()],
        )
        .expect("valid target");
        let attempts = Arc::new(AtomicU64::new(0));
        let received = Arc::new(Mutex::new(Vec::<WebhookDelivery>::new()));
        let transport_attempts = Arc::clone(&attempts);
        let transport_received = Arc::clone(&received);
        let transport: WebhookTransport = Arc::new(move |delivery| {
            let n = transport_attempts.fetch_add(1, Ordering::SeqCst);
            let received = Arc::clone(&transport_received);
            Box::pin(async move {
                if n == 0 {
                    return Err("transient 503".to_string());
                }
                received.lock().expect("lock").push(delivery);
                Ok(())
            })
        });

        let (handle, worker) = WebhookDispatcher::spawn(
            WebhookConfig {
                targets: vec![target],
                queue_capacity: 4,
                max_retries: 2,
                base_backoff: Duration::from_millis(5),
                request_timeout: Duration::from_secs(2),
            },
            transport,
        );

        let now = 1_700_000_123;
        assert!(handle.try_enqueue(WebhookEnvelope {
            event: "transaction_added".to_string(),
            timestamp_unix_secs: now,
            network: 860_833_102,
            data: serde_json::json!({ "hash": "0x01" }),
        }));
        assert!(handle.try_enqueue(WebhookEnvelope {
            event: "block_added".to_string(),
            timestamp_unix_secs: now,
            network: 860_833_102,
            data: serde_json::json!({ "height": 77 }),
        }));
        let stats_ref = Arc::clone(&handle.stats);
        drop(handle);
        worker.await.expect("worker exits cleanly");

        let stats = stats_ref.snapshot();
        assert_eq!(stats.enqueued, 2);
        assert_eq!(stats.delivered, 1);
        assert_eq!(stats.retries, 1);
        assert_eq!(stats.failed, 0);
        let captured = received.lock().expect("lock");
        assert_eq!(captured.len(), 1);
        verify_webhook_signature(
            &secret,
            captured[0].timestamp_unix_secs,
            now + 5,
            &captured[0].body,
            &captured[0].signature_header,
            DEFAULT_MAX_WEBHOOK_SKEW_SECS,
        )
        .expect("dispatched signature valid");
    }

    #[tokio::test]
    async fn dispatcher_drops_when_queue_saturated_and_ws_pump_forwards_events() {
        let (block_tx, block_rx) = tokio::sync::oneshot::channel::<()>();
        let gate = Arc::new(tokio::sync::Mutex::new(Some(block_rx)));
        let delivered = Arc::new(AtomicU64::new(0));
        let delivered_clone = Arc::clone(&delivered);
        let transport: WebhookTransport = Arc::new(move |_| {
            let gate = Arc::clone(&gate);
            let delivered = Arc::clone(&delivered_clone);
            Box::pin(async move {
                if let Some(rx) = gate.lock().await.take() {
                    let _ = rx.await;
                }
                delivered.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
        });
        let target = WebhookTarget::new_with_policy(
            "http://127.0.0.1:9999/hook",
            b"k".to_vec(),
            Vec::new(),
            true,
        )
        .expect("valid target");
        let (handle, worker) = WebhookDispatcher::spawn(
            WebhookConfig {
                targets: vec![target],
                queue_capacity: 1,
                max_retries: 0,
                base_backoff: Duration::from_millis(1),
                request_timeout: Duration::from_secs(2),
            },
            transport,
        );

        let bridge = Arc::new(WsEventBridge::new(8));
        let pump = spawn_ws_webhook_pump(Arc::clone(&bridge), handle.clone(), 123);
        bridge.notify_block_added(&neo_primitives::UInt256::from([0x11; 32]), 1);
        tokio::time::sleep(Duration::from_millis(20)).await;
        // Fill the single slot while worker is blocked on the first delivery.
        assert!(handle.try_enqueue(WebhookEnvelope {
            event: "block_added".to_string(),
            timestamp_unix_secs: 1,
            network: 123,
            data: serde_json::json!({ "height": 2 }),
        }));
        assert!(!handle.try_enqueue(WebhookEnvelope {
            event: "block_added".to_string(),
            timestamp_unix_secs: 2,
            network: 123,
            data: serde_json::json!({ "height": 3 }),
        }));
        assert_eq!(handle.stats().dropped, 1);

        let _ = block_tx.send(());
        drop(bridge);
        pump.await.expect("pump exits on bridge close");
        drop(handle);
        worker.await.expect("worker exits cleanly");
        assert_eq!(delivered.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn validate_webhook_url_rejects_query_or_fragment_without_host_and_controls() {
        assert!(validate_webhook_url("https://example.com/hook").is_ok());
        assert!(validate_webhook_url("https://example.com?a=1").is_ok());
        assert!(validate_webhook_url("https://?evil").is_err());
        assert!(validate_webhook_url("https://#evil").is_err());
        assert!(validate_webhook_url("https://example.com/a b").is_err());
        assert!(validate_webhook_url("https://example.com/\r\nX-Injected: 1").is_err());
        for bad in [
            "https://hooks.example.com/neo\r\n",
            " https://hooks.example.com/neo",
            "https://hooks.example.com/neo\t",
        ] {
            assert!(validate_webhook_url_with_policy(bad, false).is_err());
            assert!(WebhookTarget::new(bad, b"secret".to_vec(), vec![]).is_err());
        }
    }

    #[test]
    fn test_webhook_allow_priv() {
        assert!(validate_webhook_url_with_policy("http://127.0.0.1:8080/hook", true).is_ok());
        assert!(validate_webhook_url_with_policy("http://10.0.0.5:8080/hook", true).is_ok());
        assert!(
            validate_webhook_url_with_policy("http://169.254.169.254/latest/meta-data/", true)
                .is_err()
        );
        assert!(
            validate_webhook_url_with_policy("http://metadata.google.internal/", true).is_err()
        );
        assert!(validate_webhook_url_with_policy("http://[fd00:ec2::254]/", true).is_err());
        assert!(validate_webhook_url_with_policy("http://127.0.0.1:8080/hook", false).is_err());
    }
}
