//! Fail-closed RPC reverse proxies and a separate capability-scoped admin API.

use crate::audit::AuditLog;
use crate::config::TokenDigest;
use crate::executor::BlockExecutor;
use crate::state::{GateRegistry, ProxyPermit};
use crate::upstream::{HttpNode, NodeRpc};
use anyhow::{Context, Result};
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use neo_primitives::UInt256;
use serde::de::{self, MapAccess, Visitor};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::convert::Infallible;
use std::fmt;
use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::sync::Semaphore;
use tracing::warn;

/// Reply body of both listeners: a complete JSON document.
type Reply = Full<Bytes>;

/// Deadline for a request head; a connection that sends nothing is dropped.
const HEADER_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Deadline for reading a request body after its headers arrive.
const BODY_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Connections one listener serves at once; one over the cap is closed
/// without being read, as in the admin console.
const MAX_CONCURRENT_CONNECTIONS: usize = 64;

/// Pause after a failed accept, so a persistent error cannot spin the loop.
const ACCEPT_RETRY: std::time::Duration = std::time::Duration::from_millis(50);

/// Maximum wait for active HTTP/1 connections to finish during graceful shutdown.
const DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Admission limits of one listener, overridable in tests.
#[derive(Clone, Copy)]
pub(crate) struct ListenerLimits {
    pub max_connections: usize,
    pub header_read_timeout: std::time::Duration,
}

impl Default for ListenerLimits {
    fn default() -> Self {
        Self {
            max_connections: MAX_CONCURRENT_CONNECTIONS,
            header_read_timeout: HEADER_READ_TIMEOUT,
        }
    }
}

/// Serves `handle` on the connections `listener` accepts, over HTTP/1 only.
///
/// HTTP/2 is not compiled in, so an HTTP/2 preface is answered with a `400`
/// by the HTTP/1 parser and the h2 code path does not exist here. At most
/// [`MAX_CONCURRENT_CONNECTIONS`] connections are live at a time: a slot is
/// taken after the accept and released when the connection ends, and one over
/// the cap is closed without being read. A failed accept pauses before it is
/// retried.
#[cfg_attr(not(test), allow(dead_code))]
async fn serve_http1<F, Fut>(
    listener: tokio::net::TcpListener,
    limits: ListenerLimits,
    handle: F,
) -> Result<()>
where
    F: Fn(Request<Incoming>) -> Fut + Clone + Send + 'static,
    Fut: Future<Output = Response<Reply>> + Send + 'static,
{
    let (_shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    serve_http1_with_shutdown(listener, limits, shutdown_rx, handle).await
}

async fn serve_http1_with_shutdown<F, Fut>(
    listener: tokio::net::TcpListener,
    limits: ListenerLimits,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
    handle: F,
) -> Result<()>
where
    F: Fn(Request<Incoming>) -> Fut + Clone + Send + 'static,
    Fut: Future<Output = Response<Reply>> + Send + 'static,
{
    let slots = Arc::new(Semaphore::new(limits.max_connections));
    let mut conns = tokio::task::JoinSet::new();
    loop {
        while conns.try_join_next().is_some() {}
        let (stream, peer) = tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
                continue;
            }
            accepted = listener.accept() => match accepted {
                Ok(accepted) => accepted,
                Err(error) => {
                    warn!(%error, "gateway accept failed");
                    tokio::select! {
                        changed = shutdown.changed() => {
                            if changed.is_err() || *shutdown.borrow() {
                                break;
                            }
                        }
                        () = tokio::time::sleep(ACCEPT_RETRY) => {}
                    }
                    continue;
                }
            },
        };
        let Ok(slot) = Arc::clone(&slots).try_acquire_owned() else {
            warn!(
                %peer,
                "gateway is serving {} connections; closing a new one",
                limits.max_connections
            );
            continue;
        };
        let handle = handle.clone();
        let mut conn_shutdown = shutdown.clone();
        conns.spawn(async move {
            // The slot lives as long as the connection.
            let _slot = slot;
            let service = service_fn(move |request| {
                let handle = handle.clone();
                async move { Ok::<_, Infallible>(handle(request).await) }
            });
            let mut http = hyper::server::conn::http1::Builder::new();
            // hyper checks the deadline with this timer, and refuses to serve
            // a connection at all when the deadline has none.
            http.timer(hyper_util::rt::TokioTimer::new());
            http.header_read_timeout(limits.header_read_timeout);
            let conn = http.serve_connection(TokioIo::new(stream), service);
            tokio::pin!(conn);
            let mut graceful = false;
            loop {
                tokio::select! {
                    res = &mut conn => {
                        if let Err(error) = res {
                            warn!(%peer, %error, "gateway connection closed with an error");
                        }
                        break;
                    }
                    changed = conn_shutdown.changed(), if !graceful => {
                        if changed.is_err() || *conn_shutdown.borrow() {
                            conn.as_mut().graceful_shutdown();
                            graceful = true;
                        }
                    }
                }
            }
        });
    }
    if tokio::time::timeout(DRAIN_TIMEOUT, async {
        while conns.join_next().await.is_some() {}
    })
    .await
    .is_err()
    {
        warn!(
            remaining = conns.len(),
            "gateway shutdown drain timed out; aborting remaining connections"
        );
        conns.abort_all();
    }
    Ok(())
}

async fn bind(listen: SocketAddr) -> Result<tokio::net::TcpListener> {
    tokio::net::TcpListener::bind(listen)
        .await
        .with_context(|| format!("failed to bind {listen}"))
}

/// Fail-closed JSON-RPC reverse proxy that forwards allowed read methods only when healthy.
#[derive(Debug, Clone)]
pub struct ProxyGateway {
    node: Arc<HttpNode>,
    gates: GateRegistry,
    allowed_methods: Arc<BTreeSet<String>>,
    proxy_token: Option<TokenDigest>,
    max_request_bytes: usize,
}

impl ProxyGateway {
    /// Creates a new [`ProxyGateway`] for `node` gated by `gates` and `allowed_methods`.
    pub fn new(
        node: Arc<HttpNode>,
        gates: GateRegistry,
        allowed_methods: Arc<BTreeSet<String>>,
        proxy_token: Option<TokenDigest>,
        max_request_bytes: usize,
    ) -> Self {
        Self {
            node,
            gates,
            allowed_methods,
            proxy_token,
            max_request_bytes,
        }
    }

    /// Binds `listen` and serves HTTP/1 JSON-RPC proxy requests until failure.
    pub async fn serve(self, listen: SocketAddr) -> Result<()> {
        let (_shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        self.serve_until(listen, shutdown_rx).await
    }

    /// Binds `listen` and serves HTTP/1 JSON-RPC proxy requests until `shutdown` fires.
    pub async fn serve_until(
        self,
        listen: SocketAddr,
        shutdown: tokio::sync::watch::Receiver<bool>,
    ) -> Result<()> {
        serve_http1_with_shutdown(
            bind(listen).await?,
            ListenerLimits::default(),
            shutdown,
            move |request| {
                let gateway = self.clone();
                async move { gateway.handle(request).await }
            },
        )
        .await
        .context("proxy server stopped")
    }

    async fn handle<B>(&self, request: Request<B>) -> Response<Reply>
    where
        B: http_body::Body<Data = Bytes> + Unpin,
        B::Error: std::error::Error + Send + Sync + 'static,
    {
        if request.method() != hyper::Method::POST {
            return error_response(
                StatusCode::METHOD_NOT_ALLOWED,
                Value::Null,
                -32600,
                "POST required",
            );
        }
        if !bearer_authorized(request.headers(), self.proxy_token.as_ref()) {
            return error_response(
                StatusCode::UNAUTHORIZED,
                Value::Null,
                -32040,
                "unauthorized",
            );
        }
        let bytes = match read_bounded(request.into_body(), self.max_request_bytes).await {
            Ok(bytes) => bytes,
            Err(error) => {
                return error_response(
                    error.status_code(),
                    Value::Null,
                    -32600,
                    &error.to_string(),
                );
            }
        };
        #[derive(Debug, Clone, Serialize)]
        struct CanonicalRpcRequest {
            jsonrpc: String,
            id: Value,
            method: String,
            #[serde(skip_serializing_if = "Option::is_none")]
            params: Option<Value>,
        }

        impl<'de> Deserialize<'de> for CanonicalRpcRequest {
            fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
            where
                D: serde::Deserializer<'de>,
            {
                struct RpcObjectVisitor;

                impl<'de> Visitor<'de> for RpcObjectVisitor {
                    type Value = CanonicalRpcRequest;

                    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                        formatter.write_str(
                            "a JSON-RPC 2.0 request object without duplicate or unknown keys",
                        )
                    }

                    fn visit_map<M>(self, mut map: M) -> std::result::Result<Self::Value, M::Error>
                    where
                        M: MapAccess<'de>,
                    {
                        let mut jsonrpc: Option<String> = None;
                        let mut id: Option<Value> = None;
                        let mut method: Option<String> = None;
                        let mut params: Option<Value> = None;

                        while let Some(key) = map.next_key::<String>()? {
                            match key.as_str() {
                                "jsonrpc" => {
                                    if jsonrpc.is_some() {
                                        return Err(de::Error::duplicate_field("jsonrpc"));
                                    }
                                    jsonrpc = Some(map.next_value()?);
                                }
                                "id" => {
                                    if id.is_some() {
                                        return Err(de::Error::duplicate_field("id"));
                                    }
                                    id = Some(map.next_value()?);
                                }
                                "method" => {
                                    if method.is_some() {
                                        return Err(de::Error::duplicate_field("method"));
                                    }
                                    method = Some(map.next_value()?);
                                }
                                "params" => {
                                    if params.is_some() {
                                        return Err(de::Error::duplicate_field("params"));
                                    }
                                    params = Some(map.next_value()?);
                                }
                                unknown => {
                                    return Err(de::Error::unknown_field(
                                        unknown,
                                        &["jsonrpc", "id", "method", "params"],
                                    ));
                                }
                            }
                        }

                        let jsonrpc = jsonrpc.ok_or_else(|| de::Error::missing_field("jsonrpc"))?;
                        let id = id.ok_or_else(|| de::Error::missing_field("id"))?;
                        let method = method.ok_or_else(|| de::Error::missing_field("method"))?;
                        Ok(CanonicalRpcRequest {
                            jsonrpc,
                            id,
                            method,
                            params,
                        })
                    }
                }

                deserializer.deserialize_map(RpcObjectVisitor)
            }
        }

        // Parse strictly via Visitor to reject duplicate, unknown, or case-variant keys,
        // then re-serialize canonically before forwarding upstream.
        let request: CanonicalRpcRequest = match serde_json::from_slice(&bytes) {
            Ok(value) => value,
            Err(err) => {
                // Distinguish syntactically invalid JSON vs invalid JSON-RPC request shape.
                if serde_json::from_slice::<Value>(&bytes).is_err() {
                    return error_response(
                        StatusCode::BAD_REQUEST,
                        Value::Null,
                        -32700,
                        "invalid JSON",
                    );
                }
                return error_response(
                    StatusCode::BAD_REQUEST,
                    Value::Null,
                    -32600,
                    &format!("invalid JSON-RPC request: {err}"),
                );
            }
        };
        let id = request.id.clone();
        if request.jsonrpc != "2.0"
            || !matches!(
                request.params,
                None | Some(Value::Array(_) | Value::Object(_))
            )
        {
            return error_response(
                StatusCode::BAD_REQUEST,
                id,
                -32600,
                "invalid JSON-RPC request",
            );
        }
        if !self.allowed_methods.contains(&request.method) {
            return error_response(
                StatusCode::FORBIDDEN,
                id,
                -32601,
                "method is not allowed by validator policy",
            );
        }
        let Ok(canonical_bytes) = serde_json::to_vec(&request) else {
            return error_response(
                StatusCode::BAD_REQUEST,
                id,
                -32600,
                "failed to serialize canonical JSON-RPC request",
            );
        };
        let permit = match self.gates.proxy_permit(self.node.kind()) {
            Ok(permit) => permit,
            Err(error) => return unavailable(id, &error.to_string()),
        };
        let response_bytes = match tokio::time::timeout(BODY_READ_TIMEOUT, async {
            self.pin_upstream(permit).await?;
            if !self.gates.permit_is_current(self.node.kind(), permit) {
                anyhow::bail!("validation state changed before forwarding");
            }
            let bytes = self.node.send_raw(&canonical_bytes).await?;
            self.pin_upstream(permit).await?;
            Ok::<Vec<u8>, anyhow::Error>(bytes)
        })
        .await
        {
            Ok(Ok(bytes)) => bytes,
            Ok(Err(error)) => return unavailable(id, &error.to_string()),
            Err(_) => return unavailable(id, "upstream proxy request timed out"),
        };
        if !self.gates.permit_is_current(self.node.kind(), permit) {
            return unavailable(
                id,
                "validation state changed while the request was in flight",
            );
        }
        match serde_json::from_slice::<Value>(&response_bytes) {
            Ok(response)
                if response.get("jsonrpc").and_then(Value::as_str) == Some("2.0")
                    && response.get("id") == Some(&id) => {}
            _ => return unavailable(id, "upstream returned an invalid JSON-RPC response"),
        }
        Response::builder()
            .status(StatusCode::OK)
            .header(hyper::header::CONTENT_TYPE, "application/json")
            .body(Full::new(Bytes::from(response_bytes)))
            .unwrap_or_else(|_| unavailable(id, "failed to construct proxy response"))
    }

    async fn pin_upstream(&self, permit: ProxyPermit) -> Result<()> {
        let count = self.node.block_count().await?;
        if count == 0 || count - 1 != permit.verified_height {
            anyhow::bail!(
                "upstream height {} is outside verified watermark {}",
                count.saturating_sub(1),
                permit.verified_height
            );
        }
        Ok(())
    }
}

/// Capability-scoped HTTP/1 administrative API for validator status and incident recovery.
#[derive(Clone)]
pub struct AdminApi {
    gates: GateRegistry,
    executor: Arc<dyn BlockExecutor>,
    audit: AuditLog,
    read_token: TokenDigest,
    admin_token: TokenDigest,
    max_request_bytes: usize,
}

impl std::fmt::Debug for AdminApi {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AdminApi")
            .field("gates", &self.gates)
            .field("audit", &self.audit)
            .field("read_token", &self.read_token)
            .field("admin_token", &self.admin_token)
            .field("max_request_bytes", &self.max_request_bytes)
            .finish_non_exhaustive()
    }
}

impl AdminApi {
    /// Creates a new [`AdminApi`] bound to the validator gates, executor, audit log, and token digests.
    pub fn new(
        gates: GateRegistry,
        executor: Arc<dyn BlockExecutor>,
        audit: AuditLog,
        read_token: TokenDigest,
        admin_token: TokenDigest,
        max_request_bytes: usize,
    ) -> Self {
        Self {
            gates,
            executor,
            audit,
            read_token,
            admin_token,
            max_request_bytes,
        }
    }

    /// Binds `listen` and serves HTTP/1 administrative API requests until failure.
    pub async fn serve(self, listen: SocketAddr) -> Result<()> {
        let (_shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        self.serve_until(listen, shutdown_rx).await
    }

    /// Binds `listen` and serves HTTP/1 administrative API requests until `shutdown` fires.
    pub async fn serve_until(
        self,
        listen: SocketAddr,
        shutdown: tokio::sync::watch::Receiver<bool>,
    ) -> Result<()> {
        serve_http1_with_shutdown(
            bind(listen).await?,
            ListenerLimits::default(),
            shutdown,
            move |request| {
                let api = self.clone();
                async move { api.handle(request).await }
            },
        )
        .await
        .context("admin server stopped")
    }

    async fn handle<B>(&self, request: Request<B>) -> Response<Reply>
    where
        B: http_body::Body<Data = Bytes> + Unpin,
        B::Error: std::error::Error + Send + Sync + 'static,
    {
        let method = request.method().clone();
        let path = request.uri().path().to_owned();
        let is_admin = path == "/resume";
        let expected = if is_admin {
            &self.admin_token
        } else {
            &self.read_token
        };
        let read_authorized =
            path == "/status" && bearer_matches(request.headers(), &self.admin_token);
        if !bearer_authorized(request.headers(), Some(expected)) && !read_authorized {
            return error_response(
                StatusCode::UNAUTHORIZED,
                Value::Null,
                -32040,
                "unauthorized",
            );
        }
        match (method, path.as_str()) {
            (hyper::Method::GET, "/status") => {
                let executor = Arc::clone(&self.executor);
                match tokio::task::spawn_blocking(move || executor.height()).await {
                    Ok(Ok(local_height)) => json_response(
                        StatusCode::OK,
                        json!({
                            "validator": self.gates.status(),
                            "local_executor_height": local_height,
                        }),
                    ),
                    Ok(Err(error)) => unavailable(Value::Null, &error.to_string()),
                    Err(error) => unavailable(Value::Null, &error.to_string()),
                }
            }
            (hyper::Method::POST, "/resume") => {
                let bytes = match read_bounded(request.into_body(), self.max_request_bytes).await {
                    Ok(bytes) => bytes,
                    Err(error) => {
                        return error_response(
                            error.status_code(),
                            Value::Null,
                            -32600,
                            &error.to_string(),
                        );
                    }
                };
                let resume: ResumeRequest = match serde_json::from_slice(&bytes) {
                    Ok(request) => request,
                    Err(_) => {
                        return error_response(
                            StatusCode::BAD_REQUEST,
                            Value::Null,
                            -32600,
                            "invalid recovery request",
                        );
                    }
                };
                if resume.confirmation != "resume-at-verified-baseline" {
                    return error_response(
                        StatusCode::BAD_REQUEST,
                        Value::Null,
                        -32600,
                        "explicit recovery confirmation is required",
                    );
                }
                let Ok(hash) = UInt256::parse(&resume.block_hash) else {
                    return error_response(
                        StatusCode::BAD_REQUEST,
                        Value::Null,
                        -32600,
                        "invalid baseline block hash",
                    );
                };
                let executor = Arc::clone(&self.executor);
                let local_height =
                    match tokio::task::spawn_blocking(move || executor.height()).await {
                        Ok(Ok(height)) => height,
                        Ok(Err(error)) => return unavailable(Value::Null, &error.to_string()),
                        Err(error) => return unavailable(Value::Null, &error.to_string()),
                    };
                if let Err(error) = self.gates.validate_resume(
                    &resume.incident_id,
                    resume.height,
                    &hash,
                    local_height,
                ) {
                    return error_response(
                        StatusCode::CONFLICT,
                        Value::Null,
                        -32051,
                        &error.to_string(),
                    );
                }
                let record = json!({
                    "incident_id": resume.incident_id,
                    "height": resume.height,
                    "block_hash": resume.block_hash,
                });
                let audit = self.audit.clone();
                match tokio::task::spawn_blocking(move || audit.append("manual_recovery", &record))
                    .await
                {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => {
                        return unavailable(
                            Value::Null,
                            &format!("recovery audit failed: {error}"),
                        );
                    }
                    Err(error) => {
                        return unavailable(
                            Value::Null,
                            &format!("recovery audit failed: {error}"),
                        );
                    }
                }
                match self
                    .gates
                    .resume(&resume.incident_id, resume.height, &hash, local_height)
                {
                    Ok(()) => {
                        json_response(StatusCode::OK, json!({"resumed":true, "phase":"verifying"}))
                    }
                    Err(error) => error_response(
                        StatusCode::CONFLICT,
                        Value::Null,
                        -32051,
                        &error.to_string(),
                    ),
                }
            }
            _ => error_response(StatusCode::NOT_FOUND, Value::Null, -32601, "not found"),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ResumeRequest {
    incident_id: String,
    height: u32,
    block_hash: String,
    confirmation: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum BodyReadError {
    TooLarge,
    Timeout,
    ReadFailed(String),
}

impl BodyReadError {
    fn status_code(&self) -> StatusCode {
        match self {
            Self::TooLarge => StatusCode::PAYLOAD_TOO_LARGE,
            Self::Timeout => StatusCode::REQUEST_TIMEOUT,
            Self::ReadFailed(_) => StatusCode::BAD_REQUEST,
        }
    }
}

impl std::fmt::Display for BodyReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooLarge => f.write_str("request body exceeds configured limit"),
            Self::Timeout => f.write_str("timed out reading request body"),
            Self::ReadFailed(err) => write!(f, "failed to read request body: {err}"),
        }
    }
}

impl std::error::Error for BodyReadError {}

/// Receives the whole body within [`BODY_READ_TIMEOUT`], or fails once `limit`
/// bytes have been passed.
async fn read_bounded<B>(body: B, limit: usize) -> std::result::Result<Vec<u8>, BodyReadError>
where
    B: http_body::Body<Data = Bytes> + Unpin,
    B::Error: std::error::Error + Send + Sync + 'static,
{
    read_bounded_with_timeout(body, limit, BODY_READ_TIMEOUT).await
}

/// Receives the whole body within `timeout`, or fails once `limit` bytes have been passed.
///
/// `Content-Length` is checked before the first byte is read; the running
/// count stops a chunked body that declares no length.
async fn read_bounded_with_timeout<B>(
    mut body: B,
    limit: usize,
    timeout: std::time::Duration,
) -> std::result::Result<Vec<u8>, BodyReadError>
where
    B: http_body::Body<Data = Bytes> + Unpin,
    B::Error: std::error::Error + Send + Sync + 'static,
{
    if body
        .size_hint()
        .upper()
        .is_some_and(|size| size > limit as u64)
    {
        return Err(BodyReadError::TooLarge);
    }
    tokio::time::timeout(timeout, async move {
        let mut bytes = Vec::new();
        while let Some(frame) = body.frame().await {
            let frame = frame.map_err(|e| BodyReadError::ReadFailed(e.to_string()))?;
            let Ok(data) = frame.into_data() else {
                // Trailers carry no request bytes.
                continue;
            };
            if bytes.len().saturating_add(data.len()) > limit {
                return Err(BodyReadError::TooLarge);
            }
            bytes.extend_from_slice(&data);
        }
        Ok(bytes)
    })
    .await
    .map_err(|_| BodyReadError::Timeout)?
}

fn bearer_authorized(headers: &hyper::HeaderMap, expected: Option<&TokenDigest>) -> bool {
    match expected {
        Some(expected) => bearer_matches(headers, expected),
        None => true,
    }
}

fn bearer_matches(headers: &hyper::HeaderMap, expected: &TokenDigest) -> bool {
    headers
        .get(hyper::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .is_some_and(|token| expected.verify(token))
}

fn unavailable(id: Value, message: &str) -> Response<Reply> {
    error_response(StatusCode::SERVICE_UNAVAILABLE, id, -32050, message)
}

fn error_response(status: StatusCode, id: Value, code: i64, message: &str) -> Response<Reply> {
    json_response(
        status,
        json!({
            "jsonrpc":"2.0",
            "id":id,
            "error":{"code":code,"message":message},
        }),
    )
}

fn json_response(status: StatusCode, value: Value) -> Response<Reply> {
    Response::builder()
        .status(status)
        .header(hyper::header::CONTENT_TYPE, "application/json")
        .body(Full::new(Bytes::from(value.to_string())))
        .unwrap_or_else(|_| {
            Response::new(Full::new(Bytes::from_static(
                b"{\"error\":\"response construction failed\"}",
            )))
        })
}

#[cfg(test)]
mod tests;
