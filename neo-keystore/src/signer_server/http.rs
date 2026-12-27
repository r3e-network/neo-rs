//! mTLS HTTPS transport for the reference signer service.
//!
//! The listener is TLS-only (plaintext connections fail the handshake) and
//! requires a client certificate issued by the configured CA, mirroring the
//! node client's requirement of credential-free HTTPS endpoints with dedicated
//! mTLS material.
//!
//! The transport is also bounded, because an unauthenticated peer can still
//! open sockets:
//!
//! * at most [`DEFAULT_MAX_CONCURRENT_CONNECTIONS`] connections are admitted at
//!   a time (a [`tokio::sync::Semaphore`] gates admission before the handshake),
//! * a TLS handshake must complete within [`DEFAULT_TLS_HANDSHAKE_TIMEOUT`],
//! * a request head must arrive within [`DEFAULT_REQUEST_READ_TIMEOUT`]
//!   (hyper's HTTP/1 header read timeout), and the body within the same
//!   deadline,
//! * a body larger than [`DEFAULT_MAX_REQUEST_BODY_BYTES`] is refused with
//!   `413` - by `Content-Length` before the first byte is read, and again by
//!   the streaming cap for chunked bodies.
//!
//! After the handshake the peer's certificate common name is extracted and
//! passed with every request; endpoints reject identities that are not scoped
//! to the requested key and purpose with `403`.

use crate::signer_server::config::{ClientAuthorizationPolicy, SignerServerConfig, TlsPaths};
use crate::signer_server::identity::ClientIdentity;
use crate::signer_server::protocol::{SignOutcome, SignerService};
use anyhow::{Context, Result, bail};
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::header::{CONTENT_LENGTH, CONTENT_TYPE};
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tokio_rustls::TlsAcceptor;
use tracing::{debug, warn};

/// Maximum number of connections the listener serves concurrently.
pub const DEFAULT_MAX_CONCURRENT_CONNECTIONS: usize = 64;

/// Deadline for the TLS handshake of one connection.
pub const DEFAULT_TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(3);

/// Deadline for receiving a request (head and body).
pub const DEFAULT_REQUEST_READ_TIMEOUT: Duration = Duration::from_secs(30);

/// Maximum accepted request body size (1 MiB).
pub const DEFAULT_MAX_REQUEST_BODY_BYTES: usize = 1024 * 1024;

/// Reply body: a complete JSON document.
pub(crate) type Reply = Full<Bytes>;

/// Handle to a running signer server.
#[derive(Debug)]
pub struct SignerServerHandle {
    local_addr: SocketAddr,
    service: Arc<SignerService>,
    shutdown_tx: tokio::sync::watch::Sender<bool>,
    handle: tokio::task::JoinHandle<()>,
}

impl SignerServerHandle {
    /// The address the HTTPS listener is bound to.
    #[must_use]
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// The service instance backing this server (used by tests to inspect
    /// signing counters).
    #[must_use]
    pub fn service(&self) -> Arc<SignerService> {
        self.service.clone()
    }

    /// Stops the listener and drains its client connections. Explicitly retained
    /// service handles and unfinished blocking work still own their leases.
    pub async fn shutdown(self) {
        let _ = self.shutdown_tx.send(true);
        let _ = self.handle.await;
    }
}

/// Starts the signer server on an ephemeral or configured address, using the
/// client-authorization policy discovered from the environment or the
/// sealed-data directory.
///
/// Returns as soon as the listener is bound; per-connection work runs on
/// spawned tasks.
pub async fn spawn_signer_server(config: SignerServerConfig) -> Result<SignerServerHandle> {
    let authorization = ClientAuthorizationPolicy::load(&config)
        .context("failed to load the client-authorization policy")?;
    spawn_signer_server_with(config, authorization).await
}

/// Starts the signer server with an explicit client-identity policy.
pub async fn spawn_signer_server_with(
    config: SignerServerConfig,
    authorization: ClientAuthorizationPolicy,
) -> Result<SignerServerHandle> {
    let bind_addr = config.bind_addr;
    let tls = build_tls_server_config(&config.tls)?;
    let service = Arc::new(
        SignerService::with_client_authorization(config, authorization)
            .context("failed to build signer service")?,
    );
    let service_handle = Arc::clone(&service);

    let listener = TcpListener::bind(bind_addr)
        .await
        .with_context(|| format!("failed to bind the signer listener on {bind_addr}"))?;
    let local_addr = listener.local_addr()?;

    let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);
    let tls_acceptor = TlsAcceptor::from(Arc::new(tls));
    // Admission control: permits are acquired before accepting, so the accept
    // loop - and therefore the number of live connections and tasks - is
    // capped no matter how many peers connect.
    let connections = Arc::new(Semaphore::new(DEFAULT_MAX_CONCURRENT_CONNECTIONS));

    let handle = tokio::spawn(async move {
        let mut clients = tokio::task::JoinSet::new();
        loop {
            while clients.try_join_next().is_some() {}
            let permit = tokio::select! {
                _ = shutdown_rx.changed() => break,
                permit = Arc::clone(&connections).acquire_owned() => match permit {
                    Ok(permit) => permit,
                    Err(_) => break,
                },
            };
            let accepted = tokio::select! {
                _ = shutdown_rx.changed() => break,
                accepted = listener.accept() => accepted,
            };
            let (socket, peer) = match accepted {
                Ok(pair) => pair,
                Err(error) => {
                    warn!("signer accept failed: {error}");
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                }
            };
            let acceptor = tls_acceptor.clone();
            let service = service.clone();
            let mut stopping = shutdown_rx.clone();
            clients.spawn(async move {
                // The permit lives as long as the connection.
                let _permit = permit;
                let handshake = tokio::select! {
                    biased;
                    _ = stopping.changed() => return,
                    result = tokio::time::timeout(DEFAULT_TLS_HANDSHAKE_TIMEOUT, acceptor.accept(socket)) => result,
                };
                let tls_stream = match handshake {
                    Ok(Ok(stream)) => stream,
                    Ok(Err(error)) => {
                        // Non-TLS or certificate-less clients die here: the
                        // server refuses to speak anything but authenticated
                        // TLS.
                        warn!("rejected TLS handshake from {peer}: {error}");
                        return;
                    }
                    Err(_) => {
                        warn!(
                            "TLS handshake from {peer} exceeded {DEFAULT_TLS_HANDSHAKE_TIMEOUT:?}"
                        );
                        return;
                    }
                };
                let identity = peer_identity(&tls_stream);
                match &identity {
                    Some(identity) => {
                        debug!(
                            "accepted mTLS client '{}' from {peer}",
                            identity.common_name()
                        );
                    }
                    None => warn!(
                        "accepted mTLS peer {peer} without a subject common name; \
                         every request from it will be refused with 403"
                    ),
                }
                // HTTP/1 only: the signer client speaks HTTP/1, so the
                // HTTP/2 code path is not compiled in. Slow-loris bound: the
                // whole request head must arrive inside the read window.
                let mut http = hyper::server::conn::http1::Builder::new();
                // hyper checks the deadline with this timer, and refuses to
                // serve a connection at all when the deadline has none.
                http.timer(hyper_util::rt::TokioTimer::new());
                http.header_read_timeout(DEFAULT_REQUEST_READ_TIMEOUT);
                let handler = service_fn(move |request| {
                    handle_request(service.clone(), identity.clone(), request)
                });
                let connection = http.serve_connection(TokioIo::new(tls_stream), handler);
                tokio::pin!(connection);
                let completed = tokio::select! {
                    biased;
                    _ = stopping.changed() => {
                        connection.as_mut().graceful_shutdown();
                        connection.await
                    }
                    completed = &mut connection => completed,
                };
                if let Err(error) = completed {
                    warn!("signer connection failed from {peer}: {error}");
                }
            });
        }
        drop(listener);
        // Do not leave idle keep-alive sockets retaining the old watermark.
        // A blocked client cannot indefinitely extend server shutdown.
        if tokio::time::timeout(DEFAULT_REQUEST_READ_TIMEOUT, async {
            while clients.join_next().await.is_some() {}
        })
        .await
        .is_err()
        {
            clients.shutdown().await;
        }
    });

    Ok(SignerServerHandle {
        local_addr,
        service: service_handle,
        shutdown_tx,
        handle,
    })
}

/// Extracts the authenticated client identity from a completed TLS handshake.
pub(crate) fn peer_identity(
    tls_stream: &tokio_rustls::server::TlsStream<tokio::net::TcpStream>,
) -> Option<ClientIdentity> {
    let (_socket, connection) = tls_stream.get_ref();
    let certificate = connection.peer_certificates()?.first()?;
    ClientIdentity::from_certificate_der(certificate.as_ref())
}

async fn handle_request(
    service: Arc<SignerService>,
    identity: Option<ClientIdentity>,
    request: Request<Incoming>,
) -> Result<Response<Reply>, !> {
    Ok(route(service, identity, request).await)
}

async fn route(
    service: Arc<SignerService>,
    identity: Option<ClientIdentity>,
    request: Request<Incoming>,
) -> Response<Reply> {
    let method = request.method().clone();
    let path = request.uri().path().to_string();
    if method != Method::POST {
        return error_response(StatusCode::METHOD_NOT_ALLOWED, "only POST is supported");
    }
    let body_bytes = match read_body(request).await {
        Ok(bytes) => bytes,
        Err(rejection) => return rejection.into_response(),
    };
    match path.as_str() {
        "/v1/signer/key-info" => {
            match serde_json::from_slice::<crate::signing::KeyRef>(&body_bytes) {
                Ok(key_ref) => {
                    if let Err(error) = service.authorize(identity.as_ref(), &key_ref, None) {
                        return forbidden(error);
                    }
                    match service.key_info(
                        identity
                            .as_ref()
                            .expect("authorized requests carry an identity"),
                        &key_ref,
                    ) {
                        Ok(response) => json_response(StatusCode::OK, &response),
                        Err(error) => error_response(StatusCode::NOT_FOUND, error.to_string()),
                    }
                }
                Err(error) => error_response(
                    StatusCode::BAD_REQUEST,
                    format!("invalid key-info request: {error}"),
                ),
            }
        }
        "/v1/signer/attest" => {
            match serde_json::from_slice::<crate::signing::AttestationChallenge>(&body_bytes) {
                Ok(challenge) => {
                    if let Err(error) =
                        service.authorize(identity.as_ref(), &challenge.key_ref, None)
                    {
                        return forbidden(error);
                    }
                    match service
                        .attest(
                            identity
                                .as_ref()
                                .expect("authorized requests carry an identity"),
                            &challenge,
                        )
                        .await
                    {
                        Ok(evidence) => json_response(StatusCode::OK, &evidence),
                        Err(error) => error_response(StatusCode::BAD_REQUEST, error.to_string()),
                    }
                }
                Err(error) => error_response(
                    StatusCode::BAD_REQUEST,
                    format!("invalid attest request: {error}"),
                ),
            }
        }
        "/v1/signer/sign" => {
            let Ok(sign_request) =
                serde_json::from_slice::<crate::signing::RemoteSignRequest>(&body_bytes)
            else {
                return error_response(StatusCode::BAD_REQUEST, "invalid sign request");
            };
            if let Err(error) = service.authorize(
                identity.as_ref(),
                &sign_request.key_ref,
                Some(&sign_request.purpose),
            ) {
                return forbidden(error);
            }
            let blocking_service = Arc::clone(&service);
            let blocking_identity = identity.expect("authorized requests carry an identity");
            let outcome = match tokio::task::spawn_blocking(move || {
                blocking_service.sign(&blocking_identity, &sign_request)
            })
            .await
            {
                Ok(outcome) => outcome,
                Err(error) => {
                    SignOutcome::Ambiguous(format!("signing worker task failed: {error}"))
                }
            };
            match outcome {
                SignOutcome::Succeeded(response) => json_response(StatusCode::OK, &response),
                SignOutcome::Rejected(rejection) => {
                    json_response(StatusCode::FORBIDDEN, &rejection)
                }
                SignOutcome::Unauthorized(reason) => error_response(StatusCode::FORBIDDEN, reason),
                // Ambiguous dispatch: the node classifies 5xx after dispatch
                // as ResultUnknown and recovers through the query endpoint.
                SignOutcome::Ambiguous(reason) => {
                    error_response(StatusCode::SERVICE_UNAVAILABLE, reason)
                }
            }
        }
        "/v1/signer/query" => {
            let Ok(query) =
                serde_json::from_slice::<crate::signing::RemoteOperationQuery>(&body_bytes)
            else {
                return error_response(StatusCode::BAD_REQUEST, "invalid query request");
            };
            if let Err(error) = service.authorize(identity.as_ref(), &query.key_ref, None) {
                return forbidden(error);
            }
            let blocking_service = Arc::clone(&service);
            let blocking_identity = identity.expect("authorized requests carry an identity");
            let outcome = match tokio::task::spawn_blocking(move || {
                blocking_service.query(&blocking_identity, &query)
            })
            .await
            {
                Ok(result) => result,
                Err(error) => {
                    return error_response(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!("query worker task failed: {error}"),
                    );
                }
            };
            match outcome {
                Ok(status) => json_response(StatusCode::OK, &status),
                Err(error) => error_response(StatusCode::BAD_REQUEST, error.to_string()),
            }
        }
        _ => error_response(StatusCode::NOT_FOUND, "unknown signer route"),
    }
}

/// Why a request body was refused.
///
/// The response is built by the caller: carrying a whole `Response` in the
/// error would make every `read_body` result as large as a response.
pub(crate) struct BodyRejection {
    status: StatusCode,
    message: String,
}

impl BodyRejection {
    fn new(status: StatusCode, message: String) -> Self {
        Self { status, message }
    }

    pub(crate) fn into_response(self) -> Response<Reply> {
        error_response(self.status, self.message)
    }
}

/// Reads a request body with a hard size cap and a read deadline.
///
/// `Content-Length` is checked before the first byte of the body is consumed;
/// the streaming cap catches chunked bodies that declare no length.
pub(crate) async fn read_body(request: Request<Incoming>) -> Result<Vec<u8>, BodyRejection> {
    if let Some(length) = content_length(&request)
        && length > DEFAULT_MAX_REQUEST_BODY_BYTES as u64
    {
        return Err(BodyRejection::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            format!(
                "request body of {length} bytes exceeds the {DEFAULT_MAX_REQUEST_BODY_BYTES} byte limit"
            ),
        ));
    }

    let mut body = request.into_body();
    let read = async {
        let mut collected: Vec<u8> = Vec::new();
        while let Some(frame) = body.frame().await {
            let Ok(data) = frame
                .map_err(|error| {
                    BodyRejection::new(
                        StatusCode::BAD_REQUEST,
                        format!("failed to read request body: {error}"),
                    )
                })?
                .into_data()
            else {
                // Trailers carry no request bytes.
                continue;
            };
            if collected.len() + data.len() > DEFAULT_MAX_REQUEST_BODY_BYTES {
                return Err(BodyRejection::new(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    format!("request body exceeds the {DEFAULT_MAX_REQUEST_BODY_BYTES} byte limit"),
                ));
            }
            collected.extend_from_slice(&data);
        }
        Ok(collected)
    };

    match tokio::time::timeout(DEFAULT_REQUEST_READ_TIMEOUT, read).await {
        Ok(result) => result,
        Err(_) => Err(BodyRejection::new(
            StatusCode::REQUEST_TIMEOUT,
            format!("request body was not received within {DEFAULT_REQUEST_READ_TIMEOUT:?}"),
        )),
    }
}

/// Parsed `Content-Length`, when the client declared one.
fn content_length(request: &Request<Incoming>) -> Option<u64> {
    request
        .headers()
        .get(CONTENT_LENGTH)?
        .to_str()
        .ok()?
        .trim()
        .parse()
        .ok()
}

pub(crate) fn json_response<T: serde::Serialize>(status: StatusCode, value: &T) -> Response<Reply> {
    let bytes =
        serde_json::to_vec(value).unwrap_or_else(|_| b"{\"error\":\"encoding failed\"}".to_vec());
    Response::builder()
        .status(status)
        .header(CONTENT_TYPE, "application/json")
        .body(Full::new(Bytes::from(bytes)))
        .unwrap_or_else(|_| Response::new(Full::default()))
}

pub(crate) fn error_response(status: StatusCode, message: impl Into<String>) -> Response<Reply> {
    let body = serde_json::json!({ "error": message.into() });
    json_response(status, &body)
}

/// `403 Forbidden` for a client identity that is not scoped to the requested
/// key or purpose.
pub(crate) fn forbidden(message: impl std::fmt::Display) -> Response<Reply> {
    error_response(StatusCode::FORBIDDEN, message.to_string())
}

/// Builds the rustls server configuration requiring client-certificate
/// authentication against the configured CA. The TLS listener never speaks
/// plaintext, so non-TLS connections are refused at the handshake.
pub(crate) fn build_tls_server_config(paths: &TlsPaths) -> Result<rustls::ServerConfig> {
    let server_cert_pem = std::fs::read(&paths.server_certificate_path).with_context(|| {
        format!(
            "failed to read the server certificate {}",
            paths.server_certificate_path.display()
        )
    })?;
    let server_key_pem = zeroize::Zeroizing::new(
        std::fs::read(&paths.server_private_key_path).with_context(|| {
            format!(
                "failed to read the server private key {}",
                paths.server_private_key_path.display()
            )
        })?,
    );
    let ca_pem = std::fs::read(&paths.ca_certificate_path).with_context(|| {
        format!(
            "failed to read the client CA certificate {}",
            paths.ca_certificate_path.display()
        )
    })?;

    let server_certs = rustls_pemfile::certs(&mut server_cert_pem.as_slice())
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| anyhow::anyhow!("server certificate file is not valid PEM"))?;
    if server_certs.is_empty() {
        bail!("server certificate file contains no certificates");
    }

    // The reference server expects a PKCS#8 private key (the format emitted
    // by rcgen and standard TLS tooling).
    let server_key = rustls_pemfile::pkcs8_private_keys(&mut server_key_pem.as_slice())
        .next()
        .transpose()
        .map_err(|_| anyhow::anyhow!("server private key file is not valid PEM"))?
        .map(rustls::pki_types::PrivateKeyDer::from)
        .ok_or_else(|| anyhow::anyhow!("server private key file contains no private key"))?;

    let ca_certs = rustls_pemfile::certs(&mut ca_pem.as_slice())
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| anyhow::anyhow!("client CA certificate file is not valid PEM"))?;
    if ca_certs.is_empty() {
        bail!("client CA certificate file contains no certificates");
    }
    let mut roots = rustls::RootCertStore::empty();
    roots.add_parsable_certificates(ca_certs);

    let verifier = rustls::server::WebPkiClientVerifier::builder(Arc::new(roots))
        .build()
        .context("client certificate verifier rejected the CA certificates")?;
    rustls::ServerConfig::builder()
        .with_client_cert_verifier(verifier)
        .with_single_cert(server_certs, server_key)
        .context("invalid server TLS identity material")
}
