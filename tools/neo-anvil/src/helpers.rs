//! Minimal self-contained identifier parsing and hardened HTTP/1 listener helpers.

use axum::Router;
use hyper::server::conn::http1;
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::service::TowerToHyperService;
use neo_cryptography::{Base64, Hex};
use neo_primitives::{UInt160, UInt256};
use neo_wallets::helper::Helper as WalletHelper;
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Semaphore, watch};
use tokio::task::JoinSet;

const HEADER_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_CONNECTIONS: usize = 64;
const SHUTDOWN_GRACE: Duration = Duration::from_secs(10);
const ACCEPT_RETRY: Duration = Duration::from_millis(250);

/// Canonical parsed Neo identifier.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ParsedIdentifier {
    Hash160(UInt160),
    Hash256(UInt256),
}

/// Parses a Neo N3 identifier from `N...` address, `0x` hex, bare hex, or Base64.
pub(crate) fn parse_identifier(raw: &str, address_version: u8) -> Result<ParsedIdentifier, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(
            "error: identifier is empty\n  help: pass a Neo N3 address (N...), 0x-prefixed hex (UInt160/UInt256), or little-endian Base64".to_string(),
        );
    }

    if trimmed.starts_with('N')
        && let Ok(hash) = WalletHelper::to_script_hash(trimmed, address_version)
    {
        return Ok(ParsedIdentifier::Hash160(hash));
    }

    let hex_body = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"));
    if let Some(hex_str) = hex_body {
        if hex_str.len() == 40
            && let Ok(bytes) = Hex::decode(hex_str)
            && let Ok(h) = UInt160::from_bytes(&bytes.into_iter().rev().collect::<Vec<_>>())
        {
            return Ok(ParsedIdentifier::Hash160(h));
        }
        if hex_str.len() == 64
            && let Ok(bytes) = Hex::decode(hex_str)
            && let Ok(h) = UInt256::from_bytes(&bytes.into_iter().rev().collect::<Vec<_>>())
        {
            return Ok(ParsedIdentifier::Hash256(h));
        }
    } else if trimmed.len() == 40
        && trimmed.chars().all(|c| c.is_ascii_hexdigit())
        && let Ok(bytes) = Hex::decode(trimmed)
        && let Ok(h) = UInt160::from_bytes(&bytes.into_iter().rev().collect::<Vec<_>>())
    {
        return Ok(ParsedIdentifier::Hash160(h));
    } else if trimmed.len() == 64
        && trimmed.chars().all(|c| c.is_ascii_hexdigit())
        && let Ok(bytes) = Hex::decode(trimmed)
        && let Ok(h) = UInt256::from_bytes(&bytes.into_iter().rev().collect::<Vec<_>>())
    {
        return Ok(ParsedIdentifier::Hash256(h));
    }

    if let Ok(decoded) = Base64::decode(trimmed) {
        if decoded.len() == 20
            && let Ok(h) = UInt160::from_bytes(&decoded)
        {
            return Ok(ParsedIdentifier::Hash160(h));
        }
        if decoded.len() == 32
            && let Ok(h) = UInt256::from_bytes(&decoded)
        {
            return Ok(ParsedIdentifier::Hash256(h));
        }
    }

    Err(format!(
        "error: unrecognized Neo identifier '{trimmed}'\n  help: accepted formats are N... Base58 address (version {address_version}), 40/64-char hex (with or without 0x), or 20/32-byte Base64"
    ))
}

/// Resolves the configured listener IP address and port.
pub(crate) fn resolve_bind(address: &str, port: u16) -> Result<SocketAddr, String> {
    address
        .parse::<IpAddr>()
        .map(|ip| SocketAddr::new(ip, port))
        .map_err(|_| format!("invalid bind address '{address}'"))
}

/// Serves `router` over HTTP/1 only with bounded concurrency and header timeout.
pub(crate) async fn serve_http1_default<F>(
    listener: tokio::net::TcpListener,
    router: Router,
    shutdown: F,
) where
    F: Future<Output = ()> + Send + 'static,
{
    let slots = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    let (closing, closed) = watch::channel(false);
    let mut open = JoinSet::new();
    let mut shutdown = Box::pin(shutdown);

    loop {
        let (stream, _) = tokio::select! {
            _ = &mut shutdown => break,
            Some(_) = open.join_next(), if !open.is_empty() => continue,
            accepted = listener.accept() => match accepted {
                Ok(accepted) => accepted,
                Err(error) => {
                    tracing::warn!(target: "neo::anvil", %error, "sandbox accept failed");
                    tokio::time::sleep(ACCEPT_RETRY).await;
                    continue;
                }
            },
        };
        while open.try_join_next().is_some() {}
        let Ok(slot) = slots.clone().try_acquire_owned() else {
            tracing::warn!(
                target: "neo::anvil",
                "sandbox is serving {MAX_CONNECTIONS} connections; closing a new one"
            );
            continue;
        };
        let service = TowerToHyperService::new(router.clone());
        let mut closed = closed.clone();
        open.spawn(async move {
            let _slot = slot;
            let mut http = http1::Builder::new();
            http.timer(TokioTimer::new());
            http.header_read_timeout(HEADER_TIMEOUT);
            let mut connection = http.serve_connection(TokioIo::new(stream), service);
            tokio::select! {
                result = &mut connection => {
                    if let Err(error) = result {
                        tracing::debug!(target: "neo::anvil", %error, "sandbox connection closed with an error");
                    }
                }
                _ = closed.changed() => {
                    Pin::new(&mut connection).graceful_shutdown();
                    let _ = connection.await;
                }
            }
        });
    }

    drop(listener);
    let _ = closing.send(true);
    let _ = tokio::time::timeout(SHUTDOWN_GRACE, async {
        while open.join_next().await.is_some() {}
    })
    .await;
}
