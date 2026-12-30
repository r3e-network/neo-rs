//! Checks applied at the HTTP boundary, ahead of the routes.
//!
//! The dispatcher in `handlers` authenticates each JSON-RPC call, but only
//! after the body has been aggregated and parsed. The gate runs first, on the
//! request head alone, so a client that cannot authenticate never makes the
//! server read or parse anything:
//!
//! 1. per-peer-IP admission limit,
//! 2. HTTP Basic authentication, when credentials are configured,
//! 3. the request body, received under a total and an idle deadline,
//! 4. the routes (parse, method-tier limit, handler).
//!
//! The dispatcher keeps its own authentication check as defence in depth.

use super::cors::{BasicAuth, CorsConfig, apply_cors, verify_basic_auth};
use super::{build_http_response, error_response, max_post_body_len};
use crate::client_identity;
use crate::middleware::{GovernorRateLimiter, RateLimitConfig};
use crate::rpc_error::RpcError;
use crate::rpc_server::{
    RPC_AUTH_FAILED_TOTAL, RPC_CIDR_DENIED_TOTAL, RPC_ERR_TOTAL, RPC_REQ_TOTAL,
};
use crate::rpc_server_settings::{IpCidr, RpcServerConfig, ip_matches_allowlist};
use axum::response::Response as HttpResponse;
use bytes::{Bytes, BytesMut};
use http_body_util::{BodyExt, Full};
use hyper::header::{AUTHORIZATION, CONTENT_LENGTH, HeaderValue, ORIGIN};
use hyper::{Method, Request, StatusCode};
use std::convert::Infallible;
use std::fmt;
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;
use tokio::time::{Instant, timeout_at};
use tower_service::Service;
use tracing::debug;

/// A request body the gate has received in full, as the routes get it.
pub(crate) type BufferedBody = Full<Bytes>;

/// Why a request was abandoned while its body was being received.
///
/// The gate returns it as the service error. Hyper then drops the connection
/// without writing a response, which is what releases the connection's slot:
/// a client that will not send its body is not owed a reply, and nothing is
/// left that depends on it reading one.
#[derive(Debug)]
pub(crate) enum BodyReadError {
    /// The whole body did not arrive within `request_body_timeout`.
    Deadline,
    /// No data arrived for `request_body_idle_timeout`.
    Idle,
    /// More data arrived than `max_request_body_size` allows.
    TooLarge,
    /// The connection failed, or was closed, before the body was complete.
    Transport(Box<dyn std::error::Error + Send + Sync>),
}

impl fmt::Display for BodyReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Deadline => f.write_str("request body not received before the deadline"),
            Self::Idle => f.write_str("request body stalled"),
            Self::TooLarge => f.write_str("request body larger than allowed"),
            Self::Transport(error) => write!(f, "request body not received: {error}"),
        }
    }
}

impl std::error::Error for BodyReadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Transport(error) => Some(error.as_ref()),
            Self::Deadline | Self::Idle | Self::TooLarge => None,
        }
    }
}

/// Limits on receiving a request body.
struct BodyLimits {
    max_len: u64,
    /// For the whole body. Progress does not extend it, which is what stops
    /// a client that dribbles a byte at a time.
    total: Option<Duration>,
    /// Between two pieces of data.
    idle: Option<Duration>,
}

impl BodyLimits {
    /// Whether the routes would read this request's body.
    ///
    /// Only the POST route reads one, and only once the declared length has
    /// passed its limit check. A POST with no `Content-Length` (which
    /// includes a plain chunked body) or with one over the limit is rejected
    /// there from the head alone, so it is passed on untouched to be answered
    /// as before. Anything else is assumed to be read.
    fn applies_to<B>(&self, request: &Request<B>) -> bool {
        if request.method() != Method::POST {
            return false;
        }
        let Some(declared) = request.headers().get(CONTENT_LENGTH) else {
            return false;
        };
        let declared = declared
            .to_str()
            .ok()
            .and_then(|value| value.trim().parse::<u64>().ok());
        declared.is_none_or(|len| len <= self.max_len)
    }

    /// Receives the whole body, or fails once a limit is passed.
    async fn read<B>(&self, body: &mut B) -> Result<Bytes, BodyReadError>
    where
        B: http_body::Body<Data = Bytes> + Unpin,
        B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    {
        let started = Instant::now();
        let total = self.total.map(|limit| started + limit);
        let mut idle = self.idle.map(|limit| started + limit);
        let mut first: Option<Bytes> = None;
        let mut received: Option<BytesMut> = None;

        loop {
            let next = until(total, until(idle, body.frame()))
                .await
                .ok_or(BodyReadError::Deadline)?
                .ok_or(BodyReadError::Idle)?;
            let frame = match next {
                None => {
                    return Ok(received.map(BytesMut::freeze).or(first).unwrap_or_default());
                }
                Some(Err(error)) => return Err(BodyReadError::Transport(error.into())),
                Some(Ok(frame)) => frame,
            };
            // Trailers carry no request bytes. Only data counts as progress.
            let Ok(chunk) = frame.into_data() else {
                continue;
            };
            if chunk.is_empty() {
                continue;
            }
            // The declared length was within the limit, but it does not bound
            // a body sent with chunked transfer encoding as well.
            if let Some(buf) = received.as_mut() {
                if buf.len() as u64 + chunk.len() as u64 > self.max_len {
                    return Err(BodyReadError::TooLarge);
                }
                buf.extend_from_slice(&chunk);
            } else if let Some(prev) = first.take() {
                let total_len = prev.len() as u64 + chunk.len() as u64;
                if total_len > self.max_len {
                    return Err(BodyReadError::TooLarge);
                }
                let mut buf = BytesMut::with_capacity(prev.len() + chunk.len());
                buf.extend_from_slice(&prev);
                buf.extend_from_slice(&chunk);
                received = Some(buf);
            } else {
                if chunk.len() as u64 > self.max_len {
                    return Err(BodyReadError::TooLarge);
                }
                first = Some(chunk);
            }
            idle = self.idle.map(|limit| Instant::now() + limit);
        }
    }
}

/// Awaits `future`, giving up at `deadline` if there is one.
async fn until<F: Future>(deadline: Option<Instant>, future: F) -> Option<F::Output> {
    match deadline {
        Some(deadline) => timeout_at(deadline, future).await.ok(),
        None => Some(future.await),
    }
}

pub(crate) struct HttpGate {
    auth: Arc<Option<BasicAuth>>,
    /// Budget of its own, never the per-method limiter: an admitted call is
    /// still charged exactly once, at its method tier.
    admission: Option<GovernorRateLimiter>,
    /// Shared per-method/dynamic rate limiter for pre-body IP throttling and
    /// flood strike telemetry.
    rate_limiter: Option<Arc<GovernorRateLimiter>>,
    cors: Option<CorsConfig>,
    /// `None` when no allowlist is configured (all peers permitted);
    /// `Some(cidrs)` when enforced fail-closed (an empty `Vec` denies every peer,
    /// including when a non-empty allowlist failed to parse).
    allowed_ips: Option<Vec<IpCidr>>,
    body: BodyLimits,
}

impl HttpGate {
    pub(crate) fn new(auth: Arc<Option<BasicAuth>>, settings: &RpcServerConfig) -> Self {
        let admission = settings
            .admission_rate_limit()
            .map(|(max_rps, burst)| GovernorRateLimiter::new(RateLimitConfig { max_rps, burst }));
        let allowed_ips = if settings.allowed_ips.is_empty() {
            None
        } else {
            match settings.parsed_allowed_ips() {
                Ok(cidrs) => Some(cidrs),
                Err(err) => {
                    tracing::error!(
                        target: "neo::rpc::security",
                        %err,
                        "invalid rpc allowed_ips; failing closed (denying all RPC peers)"
                    );
                    Some(Vec::new())
                }
            }
        };
        Self {
            auth,
            admission,
            rate_limiter: None,
            cors: CorsConfig::from_settings_quiet(settings),
            allowed_ips,
            body: BodyLimits {
                max_len: max_post_body_len(settings),
                total: settings.request_body_timeout_duration(),
                idle: settings.request_body_idle_timeout_duration(),
            },
        }
    }

    pub(crate) fn with_rate_limiter(
        mut self,
        rate_limiter: Option<Arc<GovernorRateLimiter>>,
    ) -> Self {
        self.rate_limiter = rate_limiter;
        self
    }

    /// Serves one request from `remote` with that peer bound as the client
    /// identity, so admission, method-tier limiting and session quotas are
    /// all attributed to the same address: the TCP peer, never a
    /// client-supplied forwarding header.
    pub(crate) async fn serve_scoped<S, B>(
        self: Arc<Self>,
        remote: SocketAddr,
        request: Request<B>,
        service: S,
    ) -> Result<HttpResponse, BodyReadError>
    where
        B: http_body::Body<Data = Bytes> + Unpin,
        B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
        S: Service<Request<BufferedBody>, Response = HttpResponse, Error = Infallible>,
    {
        client_identity::scope_client_key(
            remote.ip().to_string(),
            self.serve(remote, request, service),
        )
        .await
    }

    async fn serve<S, B>(
        &self,
        remote: SocketAddr,
        request: Request<B>,
        mut service: S,
    ) -> Result<HttpResponse, BodyReadError>
    where
        B: http_body::Body<Data = Bytes> + Unpin,
        B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
        S: Service<Request<BufferedBody>, Response = HttpResponse, Error = Infallible>,
    {
        let buffered = self.body.applies_to(&request);
        if let Some(refusal) = self.refuse(remote.ip(), &request) {
            // The body is dropped unread; hyper then closes the connection
            // rather than draining what the client still wants to send.
            return Ok(refusal);
        }

        let mut request = match self.receive_body(request, buffered).await {
            Ok(request) => request,
            Err(error) => {
                debug!(
                    target: "neo::rpc",
                    peer = %remote,
                    %error,
                    "closing RPC connection"
                );
                return Err(error);
            }
        };

        // The deadlines end with the body: nothing below is timed.
        request.extensions_mut().insert(remote);
        match service.call(request).await {
            Ok(response) => Ok(response),
            Err(never) => match never {},
        }
    }

    /// Hands the routes the request with its body replaced by the content the
    /// gate received under the body deadlines, or by an empty body when the
    /// routes would not read it (`buffered` is [`BodyLimits::applies_to`]).
    async fn receive_body<B>(
        &self,
        request: Request<B>,
        buffered: bool,
    ) -> Result<Request<BufferedBody>, BodyReadError>
    where
        B: http_body::Body<Data = Bytes> + Unpin,
        B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    {
        let (head, mut body) = request.into_parts();
        let received = if buffered {
            self.body.read(&mut body).await?
        } else {
            Bytes::new()
        };
        Ok(Request::from_parts(head, Full::new(received)))
    }

    /// Decides from the request head alone whether to refuse the request.
    fn refuse<B>(&self, peer: IpAddr, request: &Request<B>) -> Option<HttpResponse> {
        let origin = request.headers().get(ORIGIN);
        // Fail-closed IP / CIDR allowlist runs before CORS, rate limiting,
        // authentication, or body reads so unauthorized peers cannot probe or
        // consume resources.
        if let Some(allowlist) = &self.allowed_ips
            && (allowlist.is_empty() || !ip_matches_allowlist(peer, allowlist))
        {
            RPC_CIDR_DENIED_TOTAL.inc();
            tracing::warn!(
                target: "neo::rpc::security",
                peer = %peer,
                path = %request.uri().path(),
                "RPC request rejected by IP/CIDR allowlist"
            );
            return Some(self.refusal(RpcError::access_denied(), StatusCode::FORBIDDEN, origin));
        }

        // A CORS preflight carries neither credentials nor a body; its route
        // answers it without doing any work on behalf of the client.
        if request.method() == Method::OPTIONS {
            return None;
        }

        if let Some(shared) = &self.rate_limiter
            && shared.is_ip_throttled(&peer)
        {
            shared.record_blocked_hit(peer);
            return Some(self.refusal(
                RpcError::too_many_requests(),
                StatusCode::TOO_MANY_REQUESTS,
                origin,
            ));
        }

        if let Some(limiter) = &self.admission
            && limiter.check(peer).is_blocked()
        {
            if let Some(shared) = &self.rate_limiter {
                shared.record_blocked_hit(peer);
            }
            return Some(self.refusal(
                RpcError::too_many_requests(),
                StatusCode::TOO_MANY_REQUESTS,
                origin,
            ));
        }

        let auth = self.auth.as_ref().as_ref()?;
        let header = request
            .headers()
            .get(AUTHORIZATION)
            .and_then(|value| value.to_str().ok());
        if verify_basic_auth(header, auth) {
            return None;
        }
        RPC_AUTH_FAILED_TOTAL.inc();
        tracing::warn!(
            target: "neo::rpc::security",
            peer = %peer,
            path = %request.uri().path(),
            has_auth_header = header.is_some(),
            "RPC request rejected: invalid or missing BasicAuth credentials"
        );
        Some(self.refusal(RpcError::access_denied(), StatusCode::UNAUTHORIZED, origin))
    }

    /// A transport-level refusal. The JSON-RPC id is unknown because the body
    /// has not been read, so the error carries a null id.
    fn refusal(
        &self,
        error: RpcError,
        status: StatusCode,
        origin: Option<&HeaderValue>,
    ) -> HttpResponse {
        RPC_REQ_TOTAL.inc();
        RPC_ERR_TOTAL.inc();
        let unauthorized = status == StatusCode::UNAUTHORIZED;
        let mut response = build_http_response(
            Some(error_response(None, error)),
            unauthorized,
            unauthorized,
        );
        *response.status_mut() = status;
        apply_cors(&mut response, self.cors.as_ref(), origin);
        response
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use http_body::Frame;
    use std::pin::Pin;
    use std::task::{Context, Poll};

    struct ChunkBody(std::collections::VecDeque<Bytes>);

    impl http_body::Body for ChunkBody {
        type Data = Bytes;
        type Error = std::convert::Infallible;

        fn poll_frame(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
            Poll::Ready(self.0.pop_front().map(|chunk| Ok(Frame::data(chunk))))
        }
    }

    #[tokio::test]
    async fn body_read_zero_copy_single_and_multi_chunk() {
        let limits = BodyLimits {
            max_len: 10,
            idle: None,
            total: None,
        };
        let single = Bytes::from_static(b"hello");
        let ptr = single.as_ptr();
        let mut body = ChunkBody([single].into_iter().collect());
        let out = limits.read(&mut body).await.unwrap();
        assert_eq!(out.as_ref(), b"hello");
        assert_eq!(out.as_ptr(), ptr);

        let mut empty = ChunkBody(std::collections::VecDeque::new());
        assert!(limits.read(&mut empty).await.unwrap().is_empty());

        let mut multi = ChunkBody(
            [Bytes::from_static(b"abc"), Bytes::from_static(b"def")]
                .into_iter()
                .collect(),
        );
        assert_eq!(limits.read(&mut multi).await.unwrap().as_ref(), b"abcdef");

        let mut too_big_first =
            ChunkBody([Bytes::from_static(b"01234567890")].into_iter().collect());
        assert!(matches!(
            limits.read(&mut too_big_first).await,
            Err(BodyReadError::TooLarge)
        ));

        let mut too_big_second = ChunkBody(
            [Bytes::from_static(b"012345"), Bytes::from_static(b"67890")]
                .into_iter()
                .collect(),
        );
        assert!(matches!(
            limits.read(&mut too_big_second).await,
            Err(BodyReadError::TooLarge)
        ));
    }
}
