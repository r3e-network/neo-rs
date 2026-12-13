//! Request-scoped client identity for per-client RPC quotas.
//!
//! The transport layer binds the peer identity of the connection serving the
//! current request (see `rpc_server::start_rpc_server`) so handlers that never
//! see the HTTP request - such as the invoke handlers that create iterator
//! sessions - can still attribute resource consumption to a client.

use std::cell::RefCell;
use tokio::task_local;

/// Bucket used when no transport identity is bound (direct handler calls in
/// tests, internal callers). Unattributed callers share one quota so a single
/// hot caller cannot monopolise the global session pool.
pub(crate) const ANONYMOUS_CLIENT_KEY: &str = "anonymous";

task_local! {
    static CLIENT_KEY: String;
}

thread_local! {
    static BLOCKING_CLIENT_KEY: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// Restores the previous blocking-thread client identity when dropped.
pub(crate) struct BlockingClientKeyGuard {
    previous: Option<String>,
}

impl Drop for BlockingClientKeyGuard {
    fn drop(&mut self) {
        let previous = self.previous.take();
        BLOCKING_CLIENT_KEY.with(|cell| {
            *cell.borrow_mut() = previous;
        });
    }
}

/// Binds `client_key` on the current synchronous worker thread until the guard drops.
pub(crate) fn enter_blocking_client_key(client_key: Option<String>) -> BlockingClientKeyGuard {
    let previous = BLOCKING_CLIENT_KEY.with(|cell| cell.replace(client_key));
    BlockingClientKeyGuard { previous }
}

/// Runs `future` with `client_key` bound as the current RPC client identity.
pub(crate) async fn scope_client_key<F>(client_key: String, future: F) -> F::Output
where
    F: std::future::Future,
{
    CLIENT_KEY.scope(client_key, future).await
}

/// Returns the client identity bound by the transport, if any.
#[must_use]
pub(crate) fn current_client_key() -> Option<String> {
    CLIENT_KEY
        .try_with(Clone::clone)
        .ok()
        .or_else(|| BLOCKING_CLIENT_KEY.with(|cell| cell.borrow().clone()))
}
