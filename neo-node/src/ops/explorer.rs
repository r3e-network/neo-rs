//! Independent read-only block explorer. No RPC forwarding, cookie handling,
//! admin router, wallet access or transaction submission on this listener.

mod ledger;

use crate::ops::devnet::LocalReader;
use anyhow::Result;
use axum::{
    Json, Router,
    extract::{Path, Request, State},
    http::{HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::get,
};
use neo_primitives::UInt256;
use neo_system::NeoSystem;
use parking_lot::Mutex;
use serde_json::json;
use std::{
    net::Ipv4Addr,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

pub(crate) const DEFAULT_PORT: u16 = 49341;

#[derive(Clone)]
pub(crate) enum Source {
    Node(Arc<NeoSystem>),
    Devnet(LocalReader),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Query {
    Blocks(Option<u32>),
    Height(u32),
    Hash(UInt256),
}

fn height(input: &str) -> Option<u32> {
    (input.len() <= 10 && input.as_bytes().iter().all(u8::is_ascii_digit))
        .then(|| input.parse::<u32>().ok())
        .flatten()
}

fn lookup(input: &str) -> Option<Query> {
    if let Some(index) = height(input) {
        return Some(Query::Height(index));
    }
    let digits = input
        .strip_prefix("0x")
        .or_else(|| input.strip_prefix("0X"))
        .unwrap_or(input);
    if digits.len() != 64 || !digits.as_bytes().iter().all(u8::is_ascii_hexdigit) {
        return None;
    }
    UInt256::parse(digits).ok().map(Query::Hash)
}

struct Explorer {
    source: Source,
    available: Arc<Semaphore>,
    budget: Mutex<(Instant, u32)>,
}

impl Explorer {
    async fn read(&self, query: Option<Query>) -> Response {
        let Some(query) = query else {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error":"invalid height or hash"})),
            )
                .into_response();
        };
        let busy = || {
            (
                StatusCode::TOO_MANY_REQUESTS,
                [(header::RETRY_AFTER, "1")],
                Json(json!({"error":"busy"})),
            )
                .into_response()
        };
        let Ok(slot) = self.available.clone().try_acquire_owned() else {
            return busy();
        };
        {
            let mut window = self.budget.lock();
            if window.0.elapsed() >= Duration::from_secs(1) {
                *window = (Instant::now(), 0);
            }
            if window.1 >= 16 {
                return busy();
            }
            window.1 += 1;
        }
        match tokio::time::timeout(Duration::from_secs(9), self.source.query(query, slot)).await {
            Ok(Ok(view)) => Json(view).into_response(),
            _ => (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"error":"ledger unavailable"})),
            )
                .into_response(),
        }
    }
}

async fn boundary(req: Request, next: Next) -> Response {
    let local = req
        .headers()
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .and_then(|s| s.parse::<axum::http::uri::Authority>().ok())
        .is_some_and(|h| {
            matches!(h.host(), "127.0.0.1" | "localhost" | "[::1]") && !h.as_str().contains('@')
        });
    let mut response = if local {
        next.run(req).await
    } else {
        StatusCode::FORBIDDEN.into_response()
    };
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_SECURITY_POLICY,HeaderValue::from_static(
        "default-src 'none'; style-src 'self'; script-src 'self'; img-src 'self' data:; connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'"));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(
        "cross-origin-resource-policy",
        HeaderValue::from_static("same-origin"),
    );
    response
}

pub(super) fn routes(source: Source) -> Router {
    let state = Arc::new(Explorer {
        source,
        available: Arc::new(Semaphore::new(4)),
        budget: Mutex::new((Instant::now(), 0)),
    });
    Router::new()
        .route(
            "/",
            get(|| async { Html(include_str!("explorer/index.html")) }),
        )
        .route(
            "/explorer.css",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
                    include_str!("explorer/explorer.css"),
                )
            }),
        )
        .route(
            "/explorer.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("explorer/explorer.js"),
                )
            }),
        )
        .route(
            "/chain/blocks/{first}",
            get(
                |State(app): State<Arc<Explorer>>, Path(first): Path<String>| async move {
                    app.read(if first == "latest" {
                        Some(Query::Blocks(None))
                    } else {
                        height(&first).map(|h| Query::Blocks(Some(h)))
                    })
                    .await
                },
            ),
        )
        .route(
            "/chain/lookup/{id}",
            get(
                |State(app): State<Arc<Explorer>>, Path(id): Path<String>| async move {
                    app.read(lookup(&id)).await
                },
            ),
        )
        .layer(middleware::from_fn(boundary))
        .with_state(state)
}

pub(crate) async fn bind(
    port: u16,
    source: Source,
    stop: CancellationToken,
) -> Result<impl Future<Output = ()> + Send + 'static> {
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await?;
    let address = listener.local_addr()?;
    Ok(async move {
        eprintln!("Block explorer http://{address}/");
        super::health::serve_local_http(listener, routes(source), stop.cancelled_owned()).await;
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn identifiers_are_exact() {
        assert_eq!(lookup("0"), Some(Query::Height(0)));
        assert_eq!(lookup("4294967295"), Some(Query::Height(u32::MAX)));
        for invalid in ["-1", "+2", "4294967296", "0xA1", "1.0", " 1", ""] {
            assert_eq!(lookup(invalid), None);
        }
        let id = "Ab".repeat(32);
        assert!(matches!(lookup(&id), Some(Query::Hash(_))));
        assert_eq!(lookup(&id), lookup(&format!("0x{id}")));
        assert_eq!(lookup(&id), lookup(&format!("0X{id}")));
        assert_eq!(lookup(&id[..63]), None);
        assert_eq!(lookup(&format!("{id}0")), None);
    }
}
