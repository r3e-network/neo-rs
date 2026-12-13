use socket2::{SockRef, TcpKeepalive};
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinHandle;
use tracing::{debug, error, warn};

/// How long the accept loop waits after an accept error before retrying.
const ACCEPT_RETRY_DELAY: Duration = Duration::from_millis(250);

/// An accepted RPC connection handed to hyper: a byte stream that knows its
/// peer address and holds its admission permit for its whole lifetime.
pub(crate) trait RpcConnection: AsyncRead + AsyncWrite + Unpin + Send + 'static {
    /// Peer address the request gate binds a request to.
    fn remote_addr(&self) -> SocketAddr;
}

/// [`RpcConnection`] over a stream of type `S`.
pub(crate) struct Connection<S> {
    stream: S,
    remote_addr: SocketAddr,
    _permit: OwnedSemaphorePermit,
}

impl<S> Connection<S> {
    pub(crate) fn new(stream: S, remote_addr: SocketAddr, permit: OwnedSemaphorePermit) -> Self {
        Self {
            stream,
            remote_addr,
            _permit: permit,
        }
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send + 'static> RpcConnection for Connection<S> {
    fn remote_addr(&self) -> SocketAddr {
        self.remote_addr
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Connection<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().stream).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Connection<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().stream).poll_write(cx, data)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().stream).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().stream).poll_shutdown(cx)
    }
}

/// Plain TCP connection.
pub(crate) type PlainConnection = Connection<TcpStream>;

/// Connection over a completed TLS handshake.
pub(crate) type TlsConnection = Connection<tokio_rustls::server::TlsStream<TcpStream>>;

/// Accepts connections on `listener` until the returned task is aborted.
///
/// Each accepted stream is admitted against `limiter` and handed, with its
/// permit, to `accept`; a connection over the limit is dropped. `label`
/// (`"RPC"` / `"RPC TLS"`) names the server in the logs. An accept error is
/// logged and retried shortly after.
pub(crate) fn spawn_accept_loop(
    listener: TcpListener,
    limiter: Arc<Semaphore>,
    keepalive: Option<Duration>,
    label: &'static str,
    accept: impl Fn(TcpStream, SocketAddr, OwnedSemaphorePermit) + Send + 'static,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            match listener.accept().await {
                Ok((stream, remote_addr)) => {
                    let Some(permit) = admit_connection(&stream, remote_addr, &limiter, keepalive)
                    else {
                        continue;
                    };
                    accept(stream, remote_addr, permit);
                }
                Err(err) => {
                    error!("{label} accept error: {err}");
                    tokio::time::sleep(ACCEPT_RETRY_DELAY).await;
                }
            }
        }
    })
}

pub(crate) fn apply_tcp_keepalive(stream: &TcpStream, keepalive: Option<Duration>) {
    let Some(keepalive) = keepalive else {
        return;
    };
    let sock_ref = SockRef::from(stream);
    let config = TcpKeepalive::new().with_time(keepalive);
    if let Err(err) = sock_ref.set_tcp_keepalive(&config) {
        warn!("error setting TCP keepalive: {err}");
    }
}

/// Binds the RPC listener on `address`; `label` (`"RPC"` / `"RPC TLS"`) names
/// the server in error logs and returned error messages.
pub(crate) fn bind_listener(
    address: SocketAddr,
    label: &str,
) -> Result<(TcpListener, SocketAddr), String> {
    let std_listener = std::net::TcpListener::bind(address).map_err(|err| {
        let msg = format!("error binding {label} server to {address}: {err}");
        error!("{msg}");
        msg
    })?;
    let bound_addr = std_listener.local_addr().map_err(|err| {
        let msg = format!("error getting {label} bound address: {err}");
        error!("{msg}");
        msg
    })?;
    std_listener.set_nonblocking(true).map_err(|err| {
        let msg = format!("error configuring {label} listener: {err}");
        error!("{msg}");
        msg
    })?;
    let listener = TcpListener::from_std(std_listener).map_err(|err| {
        let msg = format!("error initializing {label} listener: {err}");
        error!("{msg}");
        msg
    })?;
    Ok((listener, bound_addr))
}

/// Applies the keepalive setting and takes one connection slot. Returns `None`
/// (and logs it) when the concurrent-connection limit is reached.
pub(crate) fn admit_connection(
    stream: &TcpStream,
    remote_addr: SocketAddr,
    limiter: &Arc<Semaphore>,
    keepalive: Option<Duration>,
) -> Option<OwnedSemaphorePermit> {
    apply_tcp_keepalive(stream, keepalive);
    match limiter.clone().try_acquire_owned() {
        Ok(permit) => Some(permit),
        Err(_) => {
            debug!("RPC max concurrent connections reached; dropping {remote_addr}");
            None
        }
    }
}

pub(crate) fn log_join_error(error: tokio::task::JoinError) {
    if error.is_cancelled() {
        warn!(target: "neo", "rpc server task cancelled before completion");
    } else {
        match error.try_into_panic() {
            Ok(payload) => {
                if let Some(message) = payload.downcast_ref::<&str>() {
                    error!(target: "neo", message = %message, "rpc server panicked");
                } else if let Some(message) = payload.downcast_ref::<String>() {
                    error!(target: "neo", message = %message, "rpc server panicked");
                } else {
                    error!(target: "neo", "rpc server panicked");
                }
            }
            Err(join_err) => {
                error!(target: "neo", error = %join_err, "rpc server task failed");
            }
        }
    }
}
