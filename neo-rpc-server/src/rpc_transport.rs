use parking_lot::Mutex;
use socket2::{SockRef, TcpKeepalive};
use std::cell::Cell;
use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinHandle;
use tracing::{debug, error, warn};

/// Default cap on concurrent upgraded WebSocket sessions (separate from HTTP RPC).
pub(crate) const DEFAULT_MAX_WS_CONNECTIONS: usize = 128;

/// Default cap on concurrent upgraded WebSocket sessions from a single client IP.
pub(crate) const DEFAULT_MAX_WS_CONNECTIONS_PER_IP: usize = 8;

/// Default cap on concurrent CPU/I/O-heavy RPC invocations (`invoke*`, `getproof`,
/// `findstates`, `debugtrace*`, `experimental_agentsimulatetransaction`).
pub(crate) const DEFAULT_MAX_CONCURRENT_HEAVY_RPCS: usize = 8;

/// How long a heavy RPC waits for a concurrency slot before returning `-32000 Server busy`.
pub(crate) const HEAVY_RPC_WAIT_TIMEOUT: Duration = Duration::from_secs(2);

/// Async concurrency limiter for CPU/I/O-heavy RPC methods shared across
/// HTTP (`POST`/`GET`) and `/mcp` before entering Tokio's blocking thread pool.
pub(crate) struct HeavyCallLimiter {
    semaphore: Arc<Semaphore>,
}

thread_local! {
    static HEAVY_PERMIT_HELD: Cell<bool> = const { Cell::new(false) };
}

/// RAII marker recording that the current blocking RPC task already acquired a
/// heavy-RPC semaphore permit asynchronously before entering `spawn_blocking`.
pub(crate) struct HeavyPermitScope {
    prev: bool,
}

impl Drop for HeavyPermitScope {
    fn drop(&mut self) {
        HEAVY_PERMIT_HELD.with(|flag| flag.set(self.prev));
    }
}

pub(crate) fn enter_heavy_permit_held() -> HeavyPermitScope {
    let prev = HEAVY_PERMIT_HELD.with(|flag| {
        let old = flag.get();
        flag.set(true);
        old
    });
    HeavyPermitScope { prev }
}

pub(crate) fn heavy_permit_held() -> bool {
    HEAVY_PERMIT_HELD.with(Cell::get)
}

impl HeavyCallLimiter {
    pub(crate) fn new(max_concurrent: usize) -> Self {
        Self {
            semaphore: Arc::new(Semaphore::new(max_concurrent.max(1))),
        }
    }

    /// Acquires a permit asynchronously with zero OS blocking thread occupancy.
    pub(crate) async fn acquire_timeout(&self, timeout: Duration) -> Option<OwnedSemaphorePermit> {
        tokio::time::timeout(timeout, Arc::clone(&self.semaphore).acquire_owned())
            .await
            .ok()
            .and_then(Result::ok)
    }

    /// Non-blocking fallback permit check for synchronous callers that did not
    /// pre-acquire asynchronously (never sleeps inside `spawn_blocking`).
    pub(crate) fn try_acquire(&self) -> Option<OwnedSemaphorePermit> {
        Arc::clone(&self.semaphore).try_acquire_owned().ok()
    }
}

/// Cloneable handle to an accepted HTTP connection's admission permit so a
/// WebSocket upgrade can release the short-request HTTP slot once it acquires
/// a dedicated WebSocket slot.
#[derive(Clone)]
pub(crate) struct ConnectionPermit(Arc<Mutex<Option<OwnedSemaphorePermit>>>);

impl ConnectionPermit {
    fn new(permit: OwnedSemaphorePermit) -> Self {
        Self(Arc::new(Mutex::new(Some(permit))))
    }

    pub(crate) fn release(&self) {
        drop(self.0.lock().take());
    }
}

/// Dedicated concurrency limiter for upgraded WebSocket connections, enforcing
/// both a global cap and a per-IP cap independent of the HTTP RPC semaphore.
#[derive(Clone)]
pub(crate) struct WsConnectionLimiter {
    global: Arc<Semaphore>,
    per_ip: Arc<Mutex<HashMap<IpAddr, usize>>>,
    max_per_ip: usize,
}

impl WsConnectionLimiter {
    pub(crate) fn new(max_total: usize, max_per_ip: usize) -> Self {
        Self {
            global: Arc::new(Semaphore::new(max_total.max(1))),
            per_ip: Arc::new(Mutex::new(HashMap::new())),
            max_per_ip,
        }
    }

    pub(crate) fn try_acquire(&self, ip: IpAddr) -> Option<WsConnectionGuard> {
        let permit = self.global.clone().try_acquire_owned().ok()?;
        let mut counts = self.per_ip.lock();
        let entry = counts.entry(ip).or_insert(0);
        if self.max_per_ip > 0 && *entry >= self.max_per_ip {
            if *entry == 0 {
                counts.remove(&ip);
            }
            drop(counts);
            drop(permit);
            return None;
        }
        *entry += 1;
        drop(counts);
        Some(WsConnectionGuard {
            ip,
            per_ip: Arc::clone(&self.per_ip),
            _permit: permit,
        })
    }
}

/// RAII guard holding one global and one per-IP WebSocket slot.
pub(crate) struct WsConnectionGuard {
    ip: IpAddr,
    per_ip: Arc<Mutex<HashMap<IpAddr, usize>>>,
    _permit: OwnedSemaphorePermit,
}

impl Drop for WsConnectionGuard {
    fn drop(&mut self) {
        let mut counts = self.per_ip.lock();
        if let Some(count) = counts.get_mut(&self.ip) {
            if *count > 1 {
                *count -= 1;
            } else {
                counts.remove(&self.ip);
            }
        }
    }
}

/// How long the accept loop waits after an accept error before retrying.
const ACCEPT_RETRY_DELAY: Duration = Duration::from_millis(250);

/// An accepted RPC connection handed to hyper: a byte stream that knows its
/// peer address and holds its admission permit for its whole lifetime.
pub(crate) trait RpcConnection: AsyncRead + AsyncWrite + Unpin + Send + 'static {
    /// Peer address the request gate binds a request to.
    fn remote_addr(&self) -> SocketAddr;

    /// Returns a handle allowing protocol upgrades (e.g. `/ws`) to release the
    /// HTTP admission slot once transitioned to a dedicated limiter.
    fn permit_handle(&self) -> ConnectionPermit;
}

/// [`RpcConnection`] over a stream of type `S`.
pub(crate) struct Connection<S> {
    stream: S,
    remote_addr: SocketAddr,
    permit: ConnectionPermit,
}

impl<S> Connection<S> {
    pub(crate) fn new(stream: S, remote_addr: SocketAddr, permit: OwnedSemaphorePermit) -> Self {
        Self {
            stream,
            remote_addr,
            permit: ConnectionPermit::new(permit),
        }
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send + 'static> RpcConnection for Connection<S> {
    fn remote_addr(&self) -> SocketAddr {
        self.remote_addr
    }

    fn permit_handle(&self) -> ConnectionPermit {
        self.permit.clone()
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn ws_limiter_enforces_global_and_per_ip_caps_and_permit_releases_http_slot() {
        let http_sem = Arc::new(Semaphore::new(1));
        let permit = http_sem.clone().try_acquire_owned().expect("http permit");
        let handle = ConnectionPermit::new(permit);
        assert!(http_sem.clone().try_acquire_owned().is_err());
        handle.release();
        assert!(http_sem.clone().try_acquire_owned().is_ok());

        let limiter = WsConnectionLimiter::new(3, 2);
        let ip_a = IpAddr::V4(Ipv4Addr::new(198, 51, 100, 1));
        let ip_b = IpAddr::V4(Ipv4Addr::new(198, 51, 100, 2));
        let ip_c = IpAddr::V4(Ipv4Addr::new(198, 51, 100, 3));

        let g1 = limiter.try_acquire(ip_a).expect("slot 1 for ip_a");
        let _g2 = limiter.try_acquire(ip_a).expect("slot 2 for ip_a");
        assert!(limiter.try_acquire(ip_a).is_none(), "per-IP cap reached");
        let _g3 = limiter.try_acquire(ip_b).expect("slot 3 for ip_b");
        assert!(limiter.try_acquire(ip_c).is_none(), "global cap reached");

        drop(g1);
        let _g4 = limiter
            .try_acquire(ip_a)
            .expect("slot freed after drop");
    }
}
