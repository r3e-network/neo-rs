//! Live WebSocket event forwarding (`block_added`, `transaction_added`,
//! `transaction_removed`, commit-atomic `notification`) and HMAC-SHA256 outbound
//! webhooks.
//!
//! Strictly opt-in so default sync/benchmark fast paths keep zero extra
//! `CommittedHandler`, `CommittingHandler`, or mempool-callback overhead:
//! * `NEO_WS_ENABLED=1` enables `/ws` and forwards committed blocks, contract
//!   notifications, and mempool add/remove events to `WsEventBridge`.
//! * `NEO_WEBHOOK_URL` enables bounded async HTTP delivery signed with
//!   `NEO_WEBHOOK_SECRET_FILE`, systemd credential `neo_webhook_secret`, or
//!   `NEO_WEBHOOK_SECRET`. This also enables `/ws` unless explicitly disabled.

use super::wallet::read_labeled_secret_file;
use crate::startup::tasks::BackgroundTasks;
use anyhow::{Context, Result, bail};
use neo_execution::ledger::ApplicationExecuted;
use neo_primitives::{UInt160, UInt256};
use neo_protocol::payloads::Block;
use neo_rpc_server::webhook::{
    WEBHOOK_SIGNATURE_HEADER, WEBHOOK_TIMESTAMP_HEADER, WebhookConfig, WebhookDelivery,
    WebhookDispatcher, WebhookTarget, WebhookTransport, spawn_ws_webhook_pump,
};
use neo_rpc_server::{RpcServer, WsEventBridge, stack_item_to_ws_json};
use neo_storage::persistence::PersistenceDataCache;
use neo_system::NeoSystem;
use neo_system::events::handlers::{CommittedHandler, CommittingHandler};
use neo_system::mempool::MemoryPool;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tracing::{info, warn};
use zeroize::Zeroizing;

const SYSTEMD_WEBHOOK_CREDENTIAL_NAME: &str = "neo_webhook_secret";
const DEFAULT_WS_BRIDGE_CAPACITY: usize = 1024;
const MAX_PENDING_WS_NOTIFS_PER_BLOCK: usize = 8_192;
const MAX_PENDING_WS_BLOCKS: usize = 256;
const MAX_WS_NOTIF_ITEM_BYTES: usize = 16_384;

struct PendingWsNotification {
    contract: UInt160,
    event_name: String,
    state: serde_json::Value,
    tx_hash: Option<UInt256>,
    notification_index: Option<u32>,
}

struct WsBlockEventHandler {
    bridge: Arc<WsEventBridge>,
    pending: Mutex<HashMap<u32, Vec<PendingWsNotification>>>,
}

impl WsBlockEventHandler {
    fn new(bridge: Arc<WsEventBridge>) -> Self {
        Self {
            bridge,
            pending: Mutex::new(HashMap::new()),
        }
    }
}

impl CommittingHandler for WsBlockEventHandler {
    fn run_during_fast_sync(&self) -> bool {
        false
    }

    fn needs_execution_receipts(&self) -> bool {
        self.bridge.has_listeners()
    }

    fn requires_ledger_writes_visible_in_snapshot(&self) -> bool {
        false
    }

    fn blockchain_committing_handler(
        &self,
        _system: Option<&NeoSystem>,
        block: &Block,
        _snapshot: &PersistenceDataCache,
        application_executed_list: &[ApplicationExecuted],
    ) {
        if !self.bridge.has_listeners() {
            return;
        }
        let mut captured = Vec::new();
        let mut truncated = false;
        'outer: for exec in application_executed_list {
            // Only forward notifications from HALTed executions. FAULTed
            // executions revert all state mutations and must never trigger
            // deposit or event alerts on WebSocket/Webhook subscribers.
            if exec.vm_state != neo_vm::VmState::HALT {
                continue;
            }
            let tx_hash = exec.transaction.as_ref().map(|tx| tx.hash());
            for (notif_idx, notif) in exec.notifications.iter().enumerate() {
                if captured.len() >= MAX_PENDING_WS_NOTIFS_PER_BLOCK {
                    truncated = true;
                    break 'outer;
                }
                let state_items: Vec<serde_json::Value> = notif
                    .state
                    .iter()
                    .map(|item| stack_item_to_ws_json(item, MAX_WS_NOTIF_ITEM_BYTES))
                    .collect();
                captured.push(PendingWsNotification {
                    contract: notif.script_hash,
                    event_name: notif.event_name.clone().into_owned(),
                    state: serde_json::Value::Array(state_items),
                    tx_hash,
                    notification_index: u32::try_from(notif_idx).ok(),
                });
            }
        }
        if truncated {
            warn!(
                target: "neo::ws",
                block_index = block.index(),
                limit = MAX_PENDING_WS_NOTIFS_PER_BLOCK,
                "block notifications exceeded WebSocket/webhook per-block buffer limit; truncating"
            );
        }
        if !captured.is_empty() {
            let mut pending = self.pending.lock();
            if pending.len() >= MAX_PENDING_WS_BLOCKS
                && let Some(oldest) = pending.keys().copied().min()
            {
                pending.remove(&oldest);
                warn!(
                    target: "neo::ws",
                    evicted_height = oldest,
                    limit = MAX_PENDING_WS_BLOCKS,
                    "evicted oldest pending WebSocket notification block at buffer limit"
                );
            }
            pending.insert(block.index(), captured);
        }
    }

    fn blockchain_rollback_handler(
        &self,
        _system: Option<&NeoSystem>,
        block: &Block,
        _snapshot: &PersistenceDataCache,
    ) -> std::result::Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.pending.lock().remove(&block.index());
        Ok(())
    }
}

impl CommittedHandler for WsBlockEventHandler {
    fn needs_runtime_block_cache_on_commit(&self) -> bool {
        // Reads `&Block` directly; never queries the runtime committed-block cache.
        false
    }

    fn blockchain_committed_handler(&self, _system: Option<&NeoSystem>, block: &Block) {
        let height = block.index();
        let block_hash = block.try_hash().ok();
        if let Some(hash) = block_hash.as_ref() {
            self.bridge.notify_block_added(hash, height);
        }
        if let Some(notifs) = self.pending.lock().remove(&height) {
            for notif in notifs {
                self.bridge.notify_contract_event_detailed(
                    height,
                    block_hash.as_ref(),
                    notif.tx_hash.as_ref(),
                    notif.notification_index,
                    &notif.contract,
                    &notif.event_name,
                    notif.state,
                );
            }
        }
    }
}

/// Chains mempool `transaction_added` and `transaction_removed` callbacks onto
/// `bridge` without replacing previously registered handlers (e.g. TEE mirror).
fn attach_ws_mempool_hooks(pool: &mut MemoryPool, bridge: &Arc<WsEventBridge>) {
    let existing_added = pool.transaction_added.take();
    let bridge_for_added = Arc::clone(bridge);
    pool.transaction_added = Some(Box::new(move |mempool, tx| {
        if let Some(handler) = &existing_added {
            handler(mempool, tx);
        }
        bridge_for_added.notify_transaction_added(&tx.hash());
    }));

    let existing_removed = pool.transaction_removed.take();
    let bridge_for_removed = Arc::clone(bridge);
    pool.transaction_removed = Some(Box::new(move |mempool, args| {
        if let Some(handler) = &existing_removed {
            handler(mempool, args);
        }
        if !args.transactions.is_empty() {
            let hashes: Vec<UInt256> = args
                .transactions
                .iter()
                .map(neo_protocol::payloads::Transaction::hash)
                .collect();
            let reason = format!("{:?}", args.reason);
            bridge_for_removed.notify_transaction_removed(&hashes, &reason);
        }
    }));
}

/// Read the policy and credentials once during startup preflight. The target
/// check and the HTTP resolver must use the same private-network setting.
#[derive(Default)]
pub(crate) struct RpcEvents {
    expose_ws: bool,
    webhook: Option<WebhookConfig>,
    allow_private: bool,
}

impl RpcEvents {
    #[cfg(feature = "admin")]
    pub(crate) fn webhook_configured(&self) -> bool {
        self.webhook.is_some()
    }

    pub(crate) fn from_env(rpc_enabled: bool) -> Result<Self> {
        if !rpc_enabled {
            return Ok(Self::default());
        }
        let allow_private = crate::env::flag("NEO_WEBHOOK_ALLOW_PRIVATE", false);
        let webhook = parse_webhook_config_from_env(allow_private)?;
        Ok(Self {
            expose_ws: crate::env::flag("NEO_WS_ENABLED", webhook.is_some()),
            webhook,
            allow_private,
        })
    }
}

fn parse_webhook_config_from_env(allow_private: bool) -> Result<Option<WebhookConfig>> {
    let Some(url) = crate::env::value("NEO_WEBHOOK_URL") else {
        return Ok(None);
    };
    let secret_file = std::env::var_os("NEO_WEBHOOK_SECRET_FILE").map(PathBuf::from);
    let secret_env = std::env::var("NEO_WEBHOOK_SECRET").ok().map(Zeroizing::new);
    let events_env = std::env::var("NEO_WEBHOOK_EVENTS").ok();
    let cred_dir = std::env::var_os("CREDENTIALS_DIRECTORY").map(PathBuf::from);
    parse_webhook_config_from(
        Some(&url),
        secret_file.as_deref(),
        secret_env.as_deref().map(String::as_str),
        events_env.as_deref(),
        cred_dir.as_deref(),
        allow_private,
    )
}

fn parse_webhook_config_from(
    url: Option<&str>,
    secret_file: Option<&Path>,
    secret_env: Option<&str>,
    events_env: Option<&str>,
    cred_dir: Option<&Path>,
    allow_private: bool,
) -> Result<Option<WebhookConfig>> {
    let Some(raw_url) = url.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };

    let secret = if let Some(path) = secret_file {
        read_labeled_secret_file(path, "webhook secret file")?
    } else if let Some(dir) = cred_dir {
        let cred_path = dir.join(SYSTEMD_WEBHOOK_CREDENTIAL_NAME);
        if cred_path.is_file() {
            read_labeled_secret_file(&cred_path, "webhook secret file")?
        } else if let Some(s) = secret_env.filter(|s| !s.is_empty()) {
            Zeroizing::new(s.to_string())
        } else {
            bail!(
                "NEO_WEBHOOK_URL requires NEO_WEBHOOK_SECRET_FILE, systemd credential \
                 {SYSTEMD_WEBHOOK_CREDENTIAL_NAME}, or NEO_WEBHOOK_SECRET"
            );
        }
    } else if let Some(s) = secret_env.filter(|s| !s.is_empty()) {
        Zeroizing::new(s.to_string())
    } else {
        bail!(
            "NEO_WEBHOOK_URL requires NEO_WEBHOOK_SECRET_FILE, systemd credential \
             {SYSTEMD_WEBHOOK_CREDENTIAL_NAME}, or NEO_WEBHOOK_SECRET"
        );
    };

    let events: Vec<String> = events_env.map_or_default(|raw| {
        raw.split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect()
    });

    let target =
        WebhookTarget::new_with_policy(raw_url, secret.as_bytes().to_vec(), events, allow_private)
            .map_err(|err| anyhow::anyhow!("invalid webhook configuration: {err}"))?;
    Ok(Some(WebhookConfig {
        targets: vec![target],
        ..WebhookConfig::default()
    }))
}

/// Builds a `reqwest`-backed HTTP POST transport that disables redirects to
/// prevent leaking HMAC-signed headers to unexpected origins.
pub(crate) fn build_reqwest_webhook_transport(client: reqwest::Client) -> WebhookTransport {
    Arc::new(move |delivery: WebhookDelivery| {
        let client = client.clone();
        Box::pin(async move {
            let response = client
                .post(&delivery.url)
                .header("Content-Type", "application/json")
                .header(
                    WEBHOOK_TIMESTAMP_HEADER,
                    delivery.timestamp_unix_secs.to_string(),
                )
                .header(WEBHOOK_SIGNATURE_HEADER, &delivery.signature_header)
                .body(delivery.body)
                .send()
                .await
                .map_err(|err| format!("webhook delivery request failed: {}", err.without_url()))?;
            if !response.status().is_success() {
                return Err(format!("webhook returned HTTP {}", response.status()));
            }
            Ok(())
        })
    })
}

/// Share one event stream when both transports are enabled. A webhook-only
/// node needs neither a public subscription route nor a replay buffer.
pub(crate) fn start_ws_and_webhooks_if_enabled(
    background_tasks: &BackgroundTasks,
    system: &Arc<NeoSystem>,
    server: &mut RpcServer,
    network: u32,
    events: RpcEvents,
) -> Result<()> {
    let bridge = if events.expose_ws {
        info!(target: "neo", "WebSocket event stream (/ws) enabled");
        server.enable_websocket(DEFAULT_WS_BRIDGE_CAPACITY)
    } else if events.webhook.is_some() {
        Arc::new(WsEventBridge::with_replay_capacity(
            DEFAULT_WS_BRIDGE_CAPACITY,
            0,
        ))
    } else {
        return Ok(());
    };
    let handler = Arc::new(WsBlockEventHandler::new(Arc::clone(&bridge)));
    system
        .register_committing_handler(
            Arc::clone(&handler) as Arc<dyn CommittingHandler + Send + Sync>
        )
        .map_err(|err| anyhow::anyhow!(err.to_string()))
        .context("failed to register WebSocket block committing handler")?;
    system
        .register_committed_handler(handler as Arc<dyn CommittedHandler + Send + Sync>)
        .map_err(|err| anyhow::anyhow!(err.to_string()))
        .context("failed to register WebSocket block committed handler")?;
    {
        let mempool = system.mempool();
        let mut guard = mempool.lock();
        attach_ws_mempool_hooks(&mut guard, &bridge);
    }
    if let Some(config) = events.webhook {
        let target_count = config.targets.len();
        let resolver = if events.allow_private {
            neo_oracle::SsrfGuardDnsResolver::ALLOW_PRIVATE
        } else {
            neo_oracle::SsrfGuardDnsResolver::STRICT
        };
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(config.request_timeout)
            .dns_resolver(Arc::new(resolver))
            .build()
            .context("failed to build webhook HTTP client")?;
        let transport = build_reqwest_webhook_transport(client);
        let (handle, mut dispatcher_task) = WebhookDispatcher::spawn(config, transport);
        let mut pump_task = spawn_ws_webhook_pump(bridge, handle, network);

        let pump_cancel = background_tasks.cancellation_token();
        background_tasks.spawn("webhook-ws-pump", async move {
            tokio::select! {
                _ = pump_cancel.cancelled() => {
                    pump_task.abort();
                    let _ = pump_task.await;
                }
                _ = &mut pump_task => {}
            }
        });

        let dispatch_cancel = background_tasks.cancellation_token();
        background_tasks.spawn("webhook-dispatcher", async move {
            tokio::select! {
                _ = dispatch_cancel.cancelled() => {
                    dispatcher_task.abort();
                    let _ = dispatcher_task.await;
                }
                _ = &mut dispatcher_task => {}
            }
        });

        info!(
            target: "neo",
            target_count,
            "HMAC-SHA256 webhook dispatcher started"
        );
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Bytes;
    use axum::http::{HeaderMap, StatusCode};
    use axum::routing::post;
    use neo_rpc_server::webhook::{DEFAULT_MAX_WEBHOOK_SKEW_SECS, verify_webhook_signature};
    use tokio::sync::Mutex;

    #[test]
    fn parse_webhook_config_enforces_secret_sources_and_events() {
        assert!(
            parse_webhook_config_from(None, None, None, None, None, false)
                .expect("unset")
                .is_none()
        );
        assert!(
            parse_webhook_config_from(
                Some("https://example.test/hook"),
                None,
                None,
                None,
                None,
                false
            )
            .is_err()
        );

        let dir = tempfile::tempdir().expect("tempdir");
        let secret_path = dir.path().join("hook.secret");
        std::fs::write(&secret_path, "top-secret-key\n").expect("write secret");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&secret_path, std::fs::Permissions::from_mode(0o600))
                .expect("chmod secret");
        }
        let cfg = parse_webhook_config_from(
            Some("https://example.test/hook"),
            Some(&secret_path),
            None,
            Some("block_added, notification ,"),
            None,
            false,
        )
        .expect("valid file config")
        .expect("some config");
        assert_eq!(cfg.targets.len(), 1);
        assert!(cfg.targets[0].matches_event("block_added"));
        assert!(cfg.targets[0].matches_event("notification"));
        assert!(!cfg.targets[0].matches_event("state_root"));

        let cred_dir = dir.path().join("creds");
        std::fs::create_dir(&cred_dir).expect("mkdir");
        let cred_path = cred_dir.join(SYSTEMD_WEBHOOK_CREDENTIAL_NAME);
        std::fs::write(&cred_path, "cred-secret\r\n").expect("write cred");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&cred_path, std::fs::Permissions::from_mode(0o600))
                .expect("chmod cred");
        }
        assert!(
            parse_webhook_config_from(
                Some("http://127.0.0.1:9999/hook"),
                None,
                None,
                None,
                Some(&cred_dir),
                false,
            )
            .is_err(),
            "loopback webhook URL must be rejected by default SSRF policy"
        );
        let cred_cfg = parse_webhook_config_from(
            Some("https://hooks.example.com/hook"),
            None,
            None,
            None,
            Some(&cred_dir),
            false,
        )
        .expect("systemd cred config")
        .expect("some config");
        assert!(cred_cfg.targets[0].matches_event("anything"));
    }

    #[tokio::test]
    async fn reqwest_webhook_transport_sends_verified_hmac_and_rejects_non_2xx() {
        let captured = Arc::new(Mutex::new(Vec::<(String, String, Vec<u8>)>::new()));
        let sink = Arc::clone(&captured);
        let app = axum::Router::new()
            .route(
                "/ok",
                post(move |headers: HeaderMap, body: Bytes| {
                    let sink = Arc::clone(&sink);
                    async move {
                        let ts = headers
                            .get(WEBHOOK_TIMESTAMP_HEADER)
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("")
                            .to_string();
                        let sig = headers
                            .get(WEBHOOK_SIGNATURE_HEADER)
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("")
                            .to_string();
                        sink.lock().await.push((ts, sig, body.to_vec()));
                        StatusCode::NO_CONTENT
                    }
                }),
            )
            .route("/fail", post(|| async { StatusCode::BAD_GATEWAY }));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let svc = hyper_util::service::TowerToHyperService::new(app.clone());
                let io = hyper_util::rt::TokioIo::new(stream);
                tokio::spawn(async move {
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(io, svc)
                        .await;
                });
            }
        });

        let secret = b"webhook-live-test-secret".to_vec();
        let ts = 1_700_000_123u64;
        let body = br#"{"event":"block_added"}"#.to_vec();
        let sig = neo_rpc_server::webhook::sign_webhook_body(&secret, ts, &body).expect("sign");

        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("client");
        let transport = build_reqwest_webhook_transport(client);

        transport(WebhookDelivery {
            url: format!("http://{addr}/ok"),
            event: "block_added".to_string(),
            timestamp_unix_secs: ts,
            signature_header: sig.clone(),
            body: body.clone(),
        })
        .await
        .expect("204 succeeds");

        let received = captured.lock().await;
        assert_eq!(received.len(), 1);
        let (rx_ts, rx_sig, rx_body) = &received[0];
        assert_eq!(rx_ts, &ts.to_string());
        verify_webhook_signature(
            &secret,
            ts,
            ts + 5,
            rx_body,
            rx_sig,
            DEFAULT_MAX_WEBHOOK_SKEW_SECS,
        )
        .expect("hmac verifies");
        drop(received);

        let err = transport(WebhookDelivery {
            url: format!("http://{addr}/fail"),
            event: "block_added".to_string(),
            timestamp_unix_secs: ts,
            signature_header: sig,
            body,
        })
        .await
        .expect_err("502 must fail so retry triggers");
        assert!(err.contains("502"));

        server.abort();
    }

    #[test]
    fn attach_ws_mempool_hooks_chains_existing_handlers_and_forwards_events() {
        use neo_primitives::TransactionRemovalReason;
        use neo_protocol::payloads::Transaction;
        use neo_rpc_server::WsEvent;
        use neo_system::mempool::TransactionRemovedEventArgs;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let mut pool = MemoryPool::new(&neo_protocol::ProtocolSettings::default());
        let prev_added = Arc::new(AtomicUsize::new(0));
        let prev_removed = Arc::new(AtomicUsize::new(0));
        let pa = Arc::clone(&prev_added);
        let pr = Arc::clone(&prev_removed);
        pool.transaction_added = Some(Box::new(move |_pool, _tx| {
            pa.fetch_add(1, Ordering::Relaxed);
        }));
        pool.transaction_removed = Some(Box::new(move |_pool, args| {
            pr.fetch_add(args.transactions.len(), Ordering::Relaxed);
        }));

        let bridge = Arc::new(WsEventBridge::new(8));
        let mut rx = bridge.subscribe();
        attach_ws_mempool_hooks(&mut pool, &bridge);

        let tx = Transaction::new();
        let expected_hash = tx.hash();
        let added_cb = pool.transaction_added.take().expect("added hook");
        added_cb(&pool, &tx);

        let removed_cb = pool.transaction_removed.take().expect("removed hook");
        let args = TransactionRemovedEventArgs {
            transactions: vec![tx],
            reason: TransactionRemovalReason::NoLongerValid,
        };
        removed_cb(&pool, &args);

        assert_eq!(prev_added.load(Ordering::Relaxed), 1);
        assert_eq!(prev_removed.load(Ordering::Relaxed), 1);

        match rx.try_recv().expect("tx added event") {
            WsEvent::TransactionAdded { hash } => assert_eq!(hash, expected_hash.to_string()),
            other => panic!("unexpected event: {other:?}"),
        }
        match rx.try_recv().expect("tx removed event") {
            WsEvent::TransactionRemoved { hashes, reason } => {
                assert_eq!(hashes, vec![expected_hash.to_string()]);
                assert!(
                    reason.contains("NoLongerValid"),
                    "unexpected reason: {reason}"
                );
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn ws_block_event_handler_flushes_notifications_on_commit_and_drops_on_rollback() {
        use neo_primitives::{TriggerType, UInt160};
        use neo_rpc_server::WsEvent;
        use neo_vm::{NotifyEventArgs, StackItem, VmState};

        let bridge = Arc::new(WsEventBridge::new(8));
        let mut rx = bridge.subscribe();
        let handler = WsBlockEventHandler::new(Arc::clone(&bridge));
        let snapshot = PersistenceDataCache::new(false);
        let contract = UInt160::from([0x22; 20]);

        let notif = NotifyEventArgs::new_with_optional_container(
            None,
            contract,
            "Transfer".to_string(),
            vec![StackItem::from_int(42)],
        );
        let tx = neo_protocol::payloads::Transaction::new();
        let expected_tx_hash = tx.hash();
        let fault_notif = NotifyEventArgs::new_with_optional_container(
            None,
            contract,
            "Transfer".to_string(),
            vec![StackItem::from_int(999)],
        );
        let executed = vec![
            ApplicationExecuted {
                transaction: Some(Arc::new(tx)),
                trigger: TriggerType::Application,
                vm_state: VmState::HALT,
                exception: None,
                gas_consumed: 100,
                stack: Vec::new(),
                notifications: vec![notif],
                logs: Vec::new(),
            },
            ApplicationExecuted {
                transaction: Some(Arc::new(neo_protocol::payloads::Transaction::new())),
                trigger: TriggerType::Application,
                vm_state: VmState::FAULT,
                exception: Some("reverted".to_string()),
                gas_consumed: 100,
                stack: Vec::new(),
                notifications: vec![fault_notif],
                logs: Vec::new(),
            },
        ];

        let mut rolled_back = Block::default();
        rolled_back.header.set_index(7);
        handler.blockchain_committing_handler(None, &rolled_back, &snapshot, &executed);
        handler
            .blockchain_rollback_handler(None, &rolled_back, &snapshot)
            .expect("rollback");
        handler.blockchain_committed_handler(None, &rolled_back);
        match rx.try_recv().expect("block added for rolled back block") {
            WsEvent::BlockAdded { height, .. } => assert_eq!(height, 7),
            other => panic!("unexpected event: {other:?}"),
        }
        assert!(
            rx.try_recv().is_err(),
            "rolled-back notifications must never leak"
        );

        let mut committed = Block::default();
        committed.header.set_index(8);
        let expected_block_hash = committed.try_hash().expect("block hash");
        handler.blockchain_committing_handler(None, &committed, &snapshot, &executed);
        handler.blockchain_committed_handler(None, &committed);
        match rx.try_recv().expect("block added") {
            WsEvent::BlockAdded { height, .. } => assert_eq!(height, 8),
            other => panic!("unexpected event: {other:?}"),
        }
        match rx.try_recv().expect("notification") {
            WsEvent::Notification {
                contract: c,
                event_name,
                state,
                tx_hash,
                block_hash,
                block_height,
                notification_index,
            } => {
                assert_eq!(c, contract.to_string());
                assert_eq!(event_name, "Transfer");
                assert!(state.is_array());
                assert_eq!(tx_hash, Some(expected_tx_hash.to_string()));
                assert_eq!(block_hash, Some(expected_block_hash.to_string()));
                assert_eq!(block_height, Some(8));
                assert_eq!(notification_index, Some(0));
            }
            other => panic!("unexpected event: {other:?}"),
        }
        assert!(
            rx.try_recv().is_err(),
            "FAULT execution notifications must never be emitted to WebSocket/Webhook consumers"
        );
        assert_eq!(bridge.events_since_block(8).len(), 2);

        // Even after all live WebSocket subscribers disconnect (rolling scanner
        // deploy), replay buffering stays active so HALT notifications are still
        // recorded for `from_block` reconnect replay.
        drop(rx);
        assert_eq!(bridge.receiver_count(), 0);
        assert!(bridge.has_listeners());
        let mut block_during_deploy = Block::default();
        block_during_deploy.header.set_index(9);
        handler.blockchain_committing_handler(None, &block_during_deploy, &snapshot, &executed);
        handler.blockchain_committed_handler(None, &block_during_deploy);
        let replayed = bridge.events_since_block(9);
        assert_eq!(
            replayed.len(),
            2,
            "block_added and HALT notification must both survive brief disconnect in replay ring"
        );
    }
}
