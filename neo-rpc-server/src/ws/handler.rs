//! WebSocket connection handler

use super::events::{WsEvent, WsEventType, WsNotification};
use super::subscription::{ConnectionSubscription, SubscriptionManager};
use axum::extract::ws::{Message, WebSocket};
use bytes::Bytes;
use futures::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tokio::sync::broadcast;
use tracing::{debug, info, warn};

/// JSON-RPC 2.0 WebSocket request
#[derive(Debug, Deserialize)]
struct WsRequest {
    jsonrpc: String,
    id: Option<serde_json::Value>,
    method: String,
    #[serde(default)]
    params: Option<Vec<serde_json::Value>>,
}

/// JSON-RPC 2.0 WebSocket response
#[derive(Debug, Serialize)]
struct WsResponse {
    jsonrpc: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<WsError>,
}

#[derive(Debug, Serialize)]
struct WsError {
    code: i32,
    message: String,
}

impl WsResponse {
    const fn success(id: Option<serde_json::Value>, result: serde_json::Value) -> Self {
        Self {
            jsonrpc: "2.0",
            id,
            result: Some(result),
            error: None,
        }
    }

    fn error(id: Option<serde_json::Value>, code: i32, message: &str) -> Self {
        Self {
            jsonrpc: "2.0",
            id,
            result: None,
            error: Some(WsError {
                code,
                message: message.to_string(),
            }),
        }
    }

    fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| "{}".to_string())
    }
}

/// Handle a WebSocket connection
///
/// # Arguments
/// * `ws` - The WebSocket connection
/// * `event_rx` - Receiver for blockchain events
/// * `subscription_mgr` - Shared subscription manager
const WS_PING_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);
const WS_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(90);
const WS_WRITE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
const WS_MAX_LIFETIME: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);
const WS_RATE_LIMIT_RPS: f64 = 60.0;
const WS_RATE_LIMIT_BURST: f64 = 120.0;
const MAX_WS_REPLAY_EVENTS: usize = 1_024;
const WS_REPLAY_COOLDOWN: std::time::Duration = std::time::Duration::from_secs(5);
const WS_REPLAY_TOKEN_COST: f64 = 20.0;

async fn send_ws_with_timeout(
    tx: &mut futures::stream::SplitSink<WebSocket, Message>,
    msg: Message,
    write_timeout: std::time::Duration,
    context: &str,
) -> bool {
    match tokio::time::timeout(write_timeout, tx.send(msg)).await {
        Ok(Ok(())) => true,
        Ok(Err(e)) => {
            warn!("Failed to send {context}: {e}");
            false
        }
        Err(_) => {
            warn!("Timed out sending {context} after {write_timeout:?}; disconnecting slow client");
            false
        }
    }
}

/// Handle a WebSocket connection without reconnect replay history.
pub async fn ws_handler(
    ws: WebSocket,
    event_rx: broadcast::Receiver<WsEvent>,
    subscription_mgr: Arc<SubscriptionManager>,
) {
    ws_handler_with_replay_timeout(ws, event_rx, subscription_mgr, None, WS_WRITE_TIMEOUT).await;
}

/// Handle a WebSocket connection with optional `from_block` reconnect replay
/// backed by [`super::bridge::WsEventBridge`].
pub async fn ws_handler_with_replay(
    ws: WebSocket,
    event_rx: broadcast::Receiver<WsEvent>,
    subscription_mgr: Arc<SubscriptionManager>,
    replay_bridge: Option<Arc<super::bridge::WsEventBridge>>,
) {
    ws_handler_with_replay_timeout(
        ws,
        event_rx,
        subscription_mgr,
        replay_bridge,
        WS_WRITE_TIMEOUT,
    )
    .await;
}

enum WsEventStream {
    Plain(broadcast::Receiver<WsEvent>),
    Sequenced(broadcast::Receiver<(u64, Arc<WsEvent>)>),
    CachedSequenced(broadcast::Receiver<(u64, Arc<super::bridge::CachedWsEvent>)>),
}

enum ReceivedWsEvent {
    Plain(Arc<WsEvent>),
    Cached(Arc<super::bridge::CachedWsEvent>),
}

impl ReceivedWsEvent {
    fn event(&self) -> &WsEvent {
        match self {
            Self::Plain(ev) => ev.as_ref(),
            Self::Cached(ev) => ev.event(),
        }
    }

    fn notification_utf8(&self) -> axum::extract::ws::Utf8Bytes {
        match self {
            Self::Plain(ev) => WsNotification::from_event(ev.as_ref()).to_json().into(),
            Self::Cached(ev) => ev.notification_utf8(),
        }
    }
}

impl WsEventStream {
    async fn recv(
        &mut self,
    ) -> Result<(Option<u64>, ReceivedWsEvent), broadcast::error::RecvError> {
        match self {
            Self::Plain(rx) => rx
                .recv()
                .await
                .map(|ev| (None, ReceivedWsEvent::Plain(Arc::new(ev)))),
            Self::Sequenced(rx) => rx
                .recv()
                .await
                .map(|(seq, ev)| (Some(seq), ReceivedWsEvent::Plain(ev))),
            Self::CachedSequenced(rx) => rx
                .recv()
                .await
                .map(|(seq, ev)| (Some(seq), ReceivedWsEvent::Cached(ev))),
        }
    }
}

/// Handle a WebSocket connection with optional `from_block` reconnect replay
/// backed by a sequenced receiver aligned with [`super::bridge::WsEventBridge`].
pub async fn ws_handler_sequenced(
    ws: WebSocket,
    event_rx: broadcast::Receiver<(u64, Arc<WsEvent>)>,
    subscription_mgr: Arc<SubscriptionManager>,
    replay_bridge: Arc<super::bridge::WsEventBridge>,
) {
    ws_handler_inner(
        ws,
        WsEventStream::Sequenced(event_rx),
        subscription_mgr,
        Some(replay_bridge),
        WS_WRITE_TIMEOUT,
    )
    .await;
}

pub(crate) async fn ws_handler_cached_sequenced(
    ws: WebSocket,
    event_rx: broadcast::Receiver<(u64, Arc<super::bridge::CachedWsEvent>)>,
    subscription_mgr: Arc<SubscriptionManager>,
    replay_bridge: Arc<super::bridge::WsEventBridge>,
) {
    ws_handler_inner(
        ws,
        WsEventStream::CachedSequenced(event_rx),
        subscription_mgr,
        Some(replay_bridge),
        WS_WRITE_TIMEOUT,
    )
    .await;
}

/// Handle a WebSocket connection with optional `from_block` reconnect replay
/// and an explicit per-frame write timeout to evict slow consumers.
pub async fn ws_handler_with_replay_timeout(
    ws: WebSocket,
    event_rx: broadcast::Receiver<WsEvent>,
    subscription_mgr: Arc<SubscriptionManager>,
    replay_bridge: Option<Arc<super::bridge::WsEventBridge>>,
    write_timeout: std::time::Duration,
) {
    ws_handler_inner(
        ws,
        WsEventStream::Plain(event_rx),
        subscription_mgr,
        replay_bridge,
        write_timeout,
    )
    .await;
}

async fn ws_handler_inner(
    ws: WebSocket,
    mut event_rx: WsEventStream,
    subscription_mgr: Arc<SubscriptionManager>,
    replay_bridge: Option<Arc<super::bridge::WsEventBridge>>,
    write_timeout: std::time::Duration,
) {
    let (mut tx, mut rx) = ws.split();
    let mut subscription: Option<ConnectionSubscription> = None;
    let mut min_live_seq: u64 = 0;
    let mut ping_interval = tokio::time::interval_at(
        tokio::time::Instant::now() + WS_PING_INTERVAL,
        WS_PING_INTERVAL,
    );
    ping_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let session_deadline = tokio::time::Instant::now() + WS_MAX_LIFETIME;
    let mut last_activity = tokio::time::Instant::now();
    let mut tokens: f64 = WS_RATE_LIMIT_BURST;
    let mut last_refill = tokio::time::Instant::now();
    let mut last_replay: Option<tokio::time::Instant> = None;

    info!("WebSocket client connected");

    'session: loop {
        let idle_deadline = last_activity + WS_IDLE_TIMEOUT;
        let timeout_deadline = idle_deadline.min(session_deadline);
        tokio::select! {
            _ = tokio::time::sleep_until(timeout_deadline) => {
                debug!("WebSocket connection closed due to idle or max lifetime");
                let _ = send_ws_with_timeout(&mut tx, Message::Close(None), write_timeout, "WebSocket close").await;
                break;
            }
            _ = ping_interval.tick() => {
                if !send_ws_with_timeout(&mut tx, Message::Ping(Bytes::new()), write_timeout, "WebSocket ping").await {
                    break;
                }
            }
            // Handle incoming WebSocket messages
            msg = rx.next() => {
                match msg {
                    Some(Ok(Message::Pong(_))) => {
                        last_activity = tokio::time::Instant::now();
                    }
                    Some(Ok(Message::Text(text))) => {
                        let now = tokio::time::Instant::now();
                        last_activity = now;
                        let elapsed = now.saturating_duration_since(last_refill).as_secs_f64();
                        tokens = (tokens + elapsed * WS_RATE_LIMIT_RPS).min(WS_RATE_LIMIT_BURST);
                        last_refill = now;
                        if tokens < 1.0 {
                            let response = WsResponse::error(None, -32029, "WebSocket rate limit exceeded");
                            if !send_ws_with_timeout(
                                &mut tx,
                                Message::Text(response.to_json().into()),
                                write_timeout,
                                "WebSocket rate-limit error",
                            )
                            .await
                            {
                                break;
                            }
                            continue;
                        }
                        tokens -= 1.0;

                        match serde_json::from_str::<WsRequest>(text.as_str()) {
                            Ok(req) => {
                                if replay_bridge.is_some() && request_wants_replay(&req) {
                                    let on_cooldown = last_replay.is_some_and(|prev| {
                                        now.saturating_duration_since(prev) < WS_REPLAY_COOLDOWN
                                    });
                                    if on_cooldown || tokens < WS_REPLAY_TOKEN_COST {
                                        let limited = WsResponse::error(
                                            req.id.clone(),
                                            -32029,
                                            "WebSocket replay rate limit exceeded",
                                        );
                                        if !send_ws_with_timeout(
                                            &mut tx,
                                            Message::Text(limited.to_json().into()),
                                            write_timeout,
                                            "WebSocket replay rate-limit error",
                                        )
                                        .await
                                        {
                                            break;
                                        }
                                        continue;
                                    }
                                    tokens -= WS_REPLAY_TOKEN_COST;
                                    last_replay = Some(now);
                                }
                                let (response, replay_from_block) =
                                    handle_request(&req, &subscription_mgr, &mut subscription);
                                if !send_ws_with_timeout(
                                    &mut tx,
                                    Message::Text(response.to_json().into()),
                                    write_timeout,
                                    "WebSocket response",
                                )
                                .await
                                {
                                    break;
                                }
                                if let (Some(from_block), Some(bridge), Some(sub)) = (
                                    replay_from_block,
                                    replay_bridge.as_ref(),
                                    subscription.as_ref(),
                                ) {
                                    let (events, watermark) = bridge
                                        .events_since_block_cached_with_watermark(
                                            from_block,
                                            MAX_WS_REPLAY_EVENTS,
                                            |ev| sub.is_subscribed(ev.event_type()),
                                        );
                                    min_live_seq = min_live_seq.max(watermark);
                                    for cached in events {
                                        if tokio::time::Instant::now() >= session_deadline {
                                            break 'session;
                                        }
                                        last_activity = tokio::time::Instant::now();
                                        if !send_ws_with_timeout(
                                            &mut tx,
                                            Message::Text(cached.notification_utf8()),
                                            write_timeout,
                                            "replayed WebSocket notification",
                                        )
                                        .await
                                        {
                                            break 'session;
                                        }
                                    }
                                }
                            }
                            Err(e) => {
                                let response = WsResponse::error(None, -32700, &format!("Parse error: {e}"));
                                if !send_ws_with_timeout(
                                    &mut tx,
                                    Message::Text(response.to_json().into()),
                                    write_timeout,
                                    "WebSocket error",
                                )
                                .await
                                {
                                    break;
                                }
                            }
                        }
                    }
                    Some(Ok(Message::Close(_))) => {
                        debug!("WebSocket client sent close");
                        break;
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        let now = tokio::time::Instant::now();
                        last_activity = now;
                        let elapsed = now.saturating_duration_since(last_refill).as_secs_f64();
                        tokens = (tokens + elapsed * WS_RATE_LIMIT_RPS).min(WS_RATE_LIMIT_BURST);
                        last_refill = now;
                        if tokens < 1.0 {
                            continue;
                        }
                        tokens -= 1.0;
                        if !send_ws_with_timeout(
                            &mut tx,
                            Message::Pong(payload),
                            write_timeout,
                            "WebSocket pong",
                        )
                        .await
                        {
                            break;
                        }
                    }
                    Some(Err(e)) => {
                        warn!("WebSocket error: {e}");
                        break;
                    }
                    None => {
                        debug!("WebSocket stream ended");
                        break;
                    }
                    _ => {}
                }
            }

            // Forward matching blockchain events
            event = event_rx.recv() => {
                match event {
                    Ok((seq, ws_event)) => {
                        if let Some(seq) = seq
                            && seq <= min_live_seq
                        {
                            continue;
                        }
                        if let Some(subscription) = &subscription
                            && subscription.is_subscribed(ws_event.event().event_type())
                            && !send_ws_with_timeout(
                                &mut tx,
                                Message::Text(ws_event.notification_utf8()),
                                write_timeout,
                                "event notification",
                            )
                            .await
                        {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        warn!("WebSocket client lagged by {n} events");
                        // Continue anyway, just log the lag
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        info!("Event channel closed");
                        break;
                    }
                }
            }
        }
    }

    if let Some(subscription) = subscription {
        debug!("Dropped subscription {} on disconnect", subscription.id());
    }

    info!("WebSocket client disconnected");
}

/// Handle a JSON-RPC request, returning `(response, optional_from_block_replay)`.
fn handle_request(
    req: &WsRequest,
    subscription_mgr: &SubscriptionManager,
    current_subscription: &mut Option<ConnectionSubscription>,
) -> (WsResponse, Option<u32>) {
    if req.jsonrpc != "2.0" {
        return (
            WsResponse::error(req.id.clone(), -32600, "Invalid JSON-RPC version"),
            None,
        );
    }

    match req.method.as_str() {
        "subscribe" => handle_subscribe(req, subscription_mgr, current_subscription),
        "unsubscribe" => (handle_unsubscribe(req, current_subscription), None),
        _ => (
            WsResponse::error(
                req.id.clone(),
                -32601,
                &format!("Method not found: {}", req.method),
            ),
            None,
        ),
    }
}

fn event_type_names(event_types: impl IntoIterator<Item = WsEventType>) -> Vec<String> {
    event_types
        .into_iter()
        .map(|event_type| event_type.as_str().to_string())
        .collect()
}

fn parse_event_types(params: &[serde_json::Value]) -> Vec<WsEventType> {
    params
        .iter()
        .filter_map(|param| param.as_str()?.parse::<WsEventType>().ok())
        .collect()
}

fn request_wants_replay(req: &WsRequest) -> bool {
    req.jsonrpc == "2.0"
        && req.method == "subscribe"
        && req.params.as_deref().and_then(parse_from_block).is_some()
}

fn parse_from_block(params: &[serde_json::Value]) -> Option<u32> {
    params.iter().find_map(|param| {
        if let Some(n) = param.as_u64() {
            u32::try_from(n).ok()
        } else {
            param
                .get("from_block")
                .and_then(serde_json::Value::as_u64)
                .and_then(|n| u32::try_from(n).ok())
        }
    })
}

fn parse_subscription_id(param: &serde_json::Value) -> Option<u64> {
    param
        .as_u64()
        .or_else(|| param.as_str()?.parse::<u64>().ok())
}

fn handle_subscribe(
    req: &WsRequest,
    subscription_mgr: &SubscriptionManager,
    current_subscription: &mut Option<ConnectionSubscription>,
) -> (WsResponse, Option<u32>) {
    let event_types = req.params.as_deref().map_or_default(parse_event_types);
    let from_block = req.params.as_deref().and_then(parse_from_block);

    if event_types.is_empty() {
        return (
            WsResponse::error(
                req.id.clone(),
                -32602,
                "Invalid params: no valid event types provided. Valid types: block_added, transaction_added, transaction_removed, notification",
            ),
            None,
        );
    }

    // If already subscribed, add to existing subscription
    if let Some(subscription) = current_subscription.as_mut() {
        subscription.add_events(event_types);
        let subscribed = event_type_names(subscription.subscribed_events());
        return (
            WsResponse::success(
                req.id.clone(),
                serde_json::json!({
                    "subscription_id": subscription.id(),
                    "subscribed": subscribed,
                }),
            ),
            from_block,
        );
    }

    // Create new subscription
    let subscribed = event_type_names(event_types.iter().copied());
    let subscription = subscription_mgr.subscribe(event_types);
    let id = subscription.id();
    *current_subscription = Some(subscription);

    (
        WsResponse::success(
            req.id.clone(),
            serde_json::json!({
                "subscription_id": id,
                "subscribed": subscribed,
            }),
        ),
        from_block,
    )
}

fn handle_unsubscribe(
    req: &WsRequest,
    current_subscription: &mut Option<ConnectionSubscription>,
) -> WsResponse {
    let Some(subscription) = current_subscription.as_mut() else {
        return WsResponse::error(req.id.clone(), -32602, "No active subscription");
    };

    // Check if specific event types to unsubscribe from
    if let Some(params) = req.params.as_deref()
        && !params.is_empty()
    {
        if params.len() == 1
            && let Some(id) = parse_subscription_id(&params[0])
        {
            if id == subscription.id() {
                *current_subscription = None;
                return WsResponse::success(
                    req.id.clone(),
                    serde_json::json!({ "unsubscribed": true }),
                );
            }

            return WsResponse::error(
                req.id.clone(),
                -32602,
                "Invalid params: subscription id does not match active subscription",
            );
        }

        let event_types = parse_event_types(params);

        if !event_types.is_empty() {
            subscription.remove_events(&event_types);

            // Check if any events remain
            if subscription.is_empty() {
                *current_subscription = None;
                return WsResponse::success(
                    req.id.clone(),
                    serde_json::json!({ "unsubscribed": true }),
                );
            }

            let remaining_names = event_type_names(subscription.subscribed_events());
            return WsResponse::success(
                req.id.clone(),
                serde_json::json!({
                    "unsubscribed": event_type_names(event_types),
                    "remaining": remaining_names,
                }),
            );
        }

        return WsResponse::error(
            req.id.clone(),
            -32602,
            "Invalid params: no valid event types or subscription id provided",
        );
    }

    // Unsubscribe from everything
    *current_subscription = None;

    WsResponse::success(req.id.clone(), serde_json::json!({ "unsubscribed": true }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_handle_subscribe() {
        let mgr = SubscriptionManager::new();
        let mut sub_id = None;

        let req = WsRequest {
            jsonrpc: "2.0".to_string(),
            id: Some(serde_json::json!(1)),
            method: "subscribe".to_string(),
            params: Some(vec![serde_json::json!("block_added")]),
        };

        let (response, replay) = handle_request(&req, &mgr, &mut sub_id);
        assert!(response.result.is_some());
        assert_eq!(replay, None);
        assert!(sub_id.is_some());
    }

    #[test]
    fn subscribe_parses_from_block_for_replay() {
        let mgr = SubscriptionManager::new();
        let mut sub_id = None;

        let req_obj = WsRequest {
            jsonrpc: "2.0".to_string(),
            id: Some(serde_json::json!(1)),
            method: "subscribe".to_string(),
            params: Some(vec![
                serde_json::json!("block_added"),
                serde_json::json!({ "from_block": 42 }),
            ]),
        };
        let (resp, replay) = handle_request(&req_obj, &mgr, &mut sub_id);
        assert!(resp.result.is_some());
        assert_eq!(replay, Some(42));

        let req_num = WsRequest {
            jsonrpc: "2.0".to_string(),
            id: Some(serde_json::json!(2)),
            method: "subscribe".to_string(),
            params: Some(vec![
                serde_json::json!("notification"),
                serde_json::json!(99),
            ]),
        };
        let (_, replay2) = handle_request(&req_num, &mgr, &mut sub_id);
        assert_eq!(replay2, Some(99));
    }

    #[test]
    fn request_wants_replay_prechecks_before_mutating_subscription() {
        let with_replay = WsRequest {
            jsonrpc: "2.0".to_string(),
            id: Some(serde_json::json!(1)),
            method: "subscribe".to_string(),
            params: Some(vec![
                serde_json::json!("block_added"),
                serde_json::json!({ "from_block": 10 }),
            ]),
        };
        let without_replay = WsRequest {
            jsonrpc: "2.0".to_string(),
            id: Some(serde_json::json!(2)),
            method: "subscribe".to_string(),
            params: Some(vec![serde_json::json!("block_added")]),
        };
        assert!(request_wants_replay(&with_replay));
        assert!(!request_wants_replay(&without_replay));
    }

    #[test]
    fn test_handle_invalid_method() {
        let mgr = SubscriptionManager::new();
        let mut sub_id = None;

        let req = WsRequest {
            jsonrpc: "2.0".to_string(),
            id: Some(serde_json::json!(1)),
            method: "invalid".to_string(),
            params: None,
        };

        let (response, _) = handle_request(&req, &mgr, &mut sub_id);
        assert!(response.error.is_some());
    }

    #[test]
    fn repeated_subscribe_keeps_id_and_merges_events() {
        let mgr = SubscriptionManager::new();
        let mut subscription = None;

        let block_req = WsRequest {
            jsonrpc: "2.0".to_string(),
            id: Some(serde_json::json!(1)),
            method: "subscribe".to_string(),
            params: Some(vec![serde_json::json!("block_added")]),
        };
        let (block_response, _) = handle_request(&block_req, &mgr, &mut subscription);
        let block_result = block_response.result.expect("subscribe result");
        let subscription_id = block_result["subscription_id"]
            .as_u64()
            .expect("subscription id");
        assert_eq!(subscription_id, 1);
        assert_eq!(
            block_result["subscribed"],
            serde_json::json!(["block_added"])
        );

        let tx_req = WsRequest {
            jsonrpc: "2.0".to_string(),
            id: Some(serde_json::json!(2)),
            method: "subscribe".to_string(),
            params: Some(vec![serde_json::json!("transaction_added")]),
        };
        let (tx_response, _) = handle_request(&tx_req, &mgr, &mut subscription);
        let tx_result = tx_response.result.expect("merged subscribe result");

        assert_eq!(tx_result["subscription_id"].as_u64(), Some(subscription_id));
        let subscribed = tx_result["subscribed"].as_array().expect("subscribed list");
        assert!(subscribed.contains(&serde_json::json!("block_added")));
        assert!(subscribed.contains(&serde_json::json!("transaction_added")));

        let subscription = subscription.as_ref().expect("active subscription");
        assert!(subscription.is_subscribed(WsEventType::BlockAdded));
        assert!(subscription.is_subscribed(WsEventType::TransactionAdded));
    }

    #[test]
    fn partial_unsubscribe_keeps_remaining_events() {
        let mgr = SubscriptionManager::new();
        let mut subscription = None;

        let subscribe_req = WsRequest {
            jsonrpc: "2.0".to_string(),
            id: Some(serde_json::json!(1)),
            method: "subscribe".to_string(),
            params: Some(vec![
                serde_json::json!("block_added"),
                serde_json::json!("transaction_added"),
            ]),
        };
        let _ = handle_request(&subscribe_req, &mgr, &mut subscription);

        let remove_block_req = WsRequest {
            jsonrpc: "2.0".to_string(),
            id: Some(serde_json::json!(2)),
            method: "unsubscribe".to_string(),
            params: Some(vec![serde_json::json!("block_added")]),
        };
        let (remove_block_response, _) = handle_request(&remove_block_req, &mgr, &mut subscription);
        let remove_block_result = remove_block_response.result.expect("partial unsubscribe");

        assert_eq!(
            remove_block_result["unsubscribed"],
            serde_json::json!(["block_added"])
        );
        assert_eq!(
            remove_block_result["remaining"],
            serde_json::json!(["transaction_added"])
        );
        let remaining = subscription.as_ref().expect("remaining subscription");
        assert!(!remaining.is_subscribed(WsEventType::BlockAdded));
        assert!(remaining.is_subscribed(WsEventType::TransactionAdded));

        let remove_tx_req = WsRequest {
            jsonrpc: "2.0".to_string(),
            id: Some(serde_json::json!(3)),
            method: "unsubscribe".to_string(),
            params: Some(vec![serde_json::json!("transaction_added")]),
        };
        let (remove_tx_response, _) = handle_request(&remove_tx_req, &mgr, &mut subscription);
        assert_eq!(
            remove_tx_response.result,
            Some(serde_json::json!({ "unsubscribed": true }))
        );
        assert!(subscription.is_none());
    }

    #[test]
    fn unsubscribe_accepts_subscription_id() {
        let mgr = SubscriptionManager::new();
        let mut subscription = None;

        let subscribe_req = WsRequest {
            jsonrpc: "2.0".to_string(),
            id: Some(serde_json::json!(1)),
            method: "subscribe".to_string(),
            params: Some(vec![serde_json::json!("block_added")]),
        };
        let (subscribe_response, _) = handle_request(&subscribe_req, &mgr, &mut subscription);
        let subscription_id =
            subscribe_response.result.expect("subscribe result")["subscription_id"]
                .as_u64()
                .expect("subscription id");

        let unsubscribe_req = WsRequest {
            jsonrpc: "2.0".to_string(),
            id: Some(serde_json::json!(2)),
            method: "unsubscribe".to_string(),
            params: Some(vec![serde_json::json!(subscription_id)]),
        };
        let (unsubscribe_response, _) = handle_request(&unsubscribe_req, &mgr, &mut subscription);

        assert_eq!(
            unsubscribe_response.result,
            Some(serde_json::json!({ "unsubscribed": true }))
        );
        assert!(subscription.is_none());
    }

    #[test]
    fn invalid_unsubscribe_params_do_not_clear_subscription() {
        let mgr = SubscriptionManager::new();
        let mut subscription = None;

        let subscribe_req = WsRequest {
            jsonrpc: "2.0".to_string(),
            id: Some(serde_json::json!(1)),
            method: "subscribe".to_string(),
            params: Some(vec![serde_json::json!("block_added")]),
        };
        let _ = handle_request(&subscribe_req, &mgr, &mut subscription);

        let unsubscribe_req = WsRequest {
            jsonrpc: "2.0".to_string(),
            id: Some(serde_json::json!(2)),
            method: "unsubscribe".to_string(),
            params: Some(vec![serde_json::json!("block_aded")]),
        };
        let (unsubscribe_response, _) = handle_request(&unsubscribe_req, &mgr, &mut subscription);

        assert!(unsubscribe_response.error.is_some());
        assert!(
            subscription
                .as_ref()
                .expect("subscription remains active")
                .is_subscribed(WsEventType::BlockAdded)
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn slow_consumer_disconnects_on_ws_write_timeout() {
        use axum::Router;
        use axum::extract::WebSocketUpgrade;
        use axum::routing::get;
        use neo_primitives::UInt160;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::Duration;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::{TcpListener, TcpStream};

        let (tx, _) = broadcast::channel::<WsEvent>(512);
        let mgr = Arc::new(SubscriptionManager::new());
        let done = Arc::new(AtomicBool::new(false));
        let done_notify = Arc::new(tokio::sync::Notify::new());

        let tx_route = tx.clone();
        let mgr_route = Arc::clone(&mgr);
        let done_route = Arc::clone(&done);
        let notify_route = Arc::clone(&done_notify);
        let app = Router::new().route(
            "/ws",
            get(move |ws: WebSocketUpgrade| {
                let rx = tx_route.subscribe();
                let mgr = Arc::clone(&mgr_route);
                let done = Arc::clone(&done_route);
                let notify = Arc::clone(&notify_route);
                async move {
                    ws.on_upgrade(move |socket| async move {
                        ws_handler_with_replay_timeout(
                            socket,
                            rx,
                            mgr,
                            None,
                            Duration::from_millis(80),
                        )
                        .await;
                        done.store(true, Ordering::Release);
                        notify.notify_waiters();
                    })
                }
            }),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local addr");
        let server = tokio::spawn(async move {
            if let Ok((stream, _)) = listener.accept().await {
                let svc = hyper_util::service::TowerToHyperService::new(app);
                let io = hyper_util::rt::TokioIo::new(stream);
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(io, svc)
                    .with_upgrades()
                    .await;
            }
        });

        let mut client = TcpStream::connect(addr).await.expect("connect");
        let _ = socket2::SockRef::from(&client).set_recv_buffer_size(4096);
        client
            .write_all(
                b"GET /ws HTTP/1.1\r\nHost: localhost\r\nConnection: Upgrade\r\n\
                  Upgrade: websocket\r\nSec-WebSocket-Version: 13\r\n\
                  Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n",
            )
            .await
            .expect("upgrade");
        let mut head = [0u8; 256];
        let n = client.read(&mut head).await.expect("read 101");
        assert!(String::from_utf8_lossy(&head[..n]).starts_with("HTTP/1.1 101 "));

        // Send a masked subscribe text frame for notifications, then STOP reading.
        let body = br#"{"jsonrpc":"2.0","id":1,"method":"subscribe","params":["notification"]}"#;
        let mask = [0x11u8, 0x22, 0x33, 0x44];
        let mut frame = Vec::with_capacity(6 + body.len());
        frame.push(0x81);
        frame.push(0x80 | body.len() as u8);
        frame.extend_from_slice(&mask);
        for (i, b) in body.iter().enumerate() {
            frame.push(b ^ mask[i % 4]);
        }
        client.write_all(&frame).await.expect("send subscribe");
        tokio::time::sleep(Duration::from_millis(50)).await;

        let big_payload = serde_json::Value::String("x".repeat(32 * 1024));
        let contract = UInt160::zero();
        for _ in 0..512 {
            if done.load(Ordering::Acquire) {
                break;
            }
            let _ = tx.send(WsEvent::notification(
                &contract,
                "Spam",
                big_payload.clone(),
            ));
            tokio::task::yield_now().await;
        }

        tokio::time::timeout(Duration::from_secs(5), done_notify.notified())
            .await
            .expect("slow WS consumer must be disconnected on write timeout");
        assert!(done.load(Ordering::Acquire));

        drop(client);
        server.abort();
    }
}
