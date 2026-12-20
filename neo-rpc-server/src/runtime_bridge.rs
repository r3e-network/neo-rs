//! Resolving an async future from synchronous code.
//!
//! Synchronous entry points (RPC handlers, console actions, CLI subcommands)
//! routinely need the result of a future. Blocking the calling thread is only
//! safe on some threads: [`Handle::block_on`] panics inside a current-thread
//! runtime and needs a runtime to exist at all, while `block_in_place` is
//! limited to multi-thread runtimes. This module is the workspace's single
//! owner of that decision so no crate reimplements it.

use std::future::Future;
use tokio::runtime::{Handle, RuntimeFlavor};
use tokio::task::block_in_place;

/// Why a bridged future could not be resolved.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum BlockOnError {
    /// No runtime could be started for the future.
    #[error("cannot start a runtime for the future: {0}")]
    Runtime(String),
    /// The worker thread panicked before the future resolved.
    #[error("future worker thread panicked")]
    Panicked,
}

/// Resolves `fut` from synchronous code and returns its output.
///
/// Inside a multi-thread runtime the current worker is parked with
/// `block_in_place` so the future can use that runtime. Everywhere else — no
/// runtime, or a current-thread runtime — the future runs on a scoped worker
/// thread with a fresh single-thread runtime. A panic inside the future is
/// reported as [`BlockOnError::Panicked`] instead of unwinding into the caller.
pub fn block_on_send<T>(fut: impl Future<Output = T> + Send) -> Result<T, BlockOnError>
where
    T: Send,
{
    if let Ok(handle) = Handle::try_current()
        && handle.runtime_flavor() == RuntimeFlavor::MultiThread
    {
        return std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            block_in_place(|| handle.block_on(fut))
        }))
        .map_err(|_| BlockOnError::Panicked);
    }
    std::thread::scope(|scope| {
        scope
            .spawn(|| {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|err| BlockOnError::Runtime(err.to_string()))
                    .map(|runtime| runtime.block_on(fut))
            })
            .join()
            .unwrap_or(Err(BlockOnError::Panicked))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "multi_thread")]
    async fn block_on_send_catches_panic_on_multi_thread_runtime() {
        let result = block_on_send(async {
            panic!("boom inside block_on_send");
        });
        assert_eq!(result, Err(BlockOnError::Panicked));
    }

    #[test]
    fn block_on_send_runs_without_existing_runtime() {
        assert_eq!(block_on_send(async { 42 }), Ok(42));
    }
}
