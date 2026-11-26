//! Retry with exponential backoff, ported from neo-go's
//! `pkg/services/helpers/neofs` (`BasicService.Retry` and its constants).

use std::time::Duration;

/// Maximum number of retries for a single operation (neo-go `MaxRetries`).
pub const MAX_RETRIES: u32 = 5;

/// Initial backoff duration (neo-go `InitialBackoff`).
pub const INITIAL_BACKOFF: Duration = Duration::from_millis(500);

/// Factor by which the backoff duration is multiplied (neo-go
/// `BackoffFactor`).
pub const BACKOFF_FACTOR: u32 = 2;

/// Maximum backoff duration (neo-go `MaxBackoff`).
pub const MAX_BACKOFF: Duration = Duration::from_secs(20);

/// Number of waits the retry loop performs at most (`MaxRetries - 1`).
pub const MAX_RETRY_WAITS: u32 = MAX_RETRIES - 1;

/// Returns the backoff delay before retry wait number `wait_index`
/// (0-based), exactly as neo-go's retry loop accumulates it: start at
/// [`INITIAL_BACKOFF`], multiply by [`BACKOFF_FACTOR`] after every
/// completed wait, capped at [`MAX_BACKOFF`].
#[must_use]
pub fn backoff_delay(wait_index: u32) -> Duration {
    let mut backoff = INITIAL_BACKOFF;
    for _ in 0..wait_index {
        backoff = backoff.saturating_mul(BACKOFF_FACTOR);
        if backoff > MAX_BACKOFF {
            backoff = MAX_BACKOFF;
        }
    }
    backoff
}

/// Reports whether an error text represents a context cancellation,
/// mirroring neo-go's `IsContextCanceledErr` (checks for the exact
/// `context canceled` error or the substring, ref.
/// nspcc-dev/neofs-sdk-go#624).
#[must_use]
pub fn is_context_canceled_err(err_text: &str) -> bool {
    err_text == "context canceled" || err_text.contains("context canceled")
}

/// Runs `action` with neo-go's retry policy: at most [`MAX_RETRIES`]
/// attempts, sleeping [`backoff_delay`] between them (doubling each time),
/// stopping early when `should_stop` reports cancellation.
///
/// The action receives the attempt index (0-based). Cancellation is checked
/// only between attempts, exactly like the Go implementation.
pub async fn retry<F, Fut, T, E, S>(mut action: F, mut should_stop: S) -> Result<T, E>
where
    F: FnMut(u32) -> Fut,
    Fut: std::future::Future<Output = Result<T, E>>,
    S: FnMut() -> bool,
{
    for attempt in 0..MAX_RETRIES {
        match action(attempt).await {
            Ok(value) => return Ok(value),
            Err(err) => {
                // The last attempt surfaces the error directly; earlier
                // attempts stop early when cancellation is reported.
                if attempt == MAX_RETRIES - 1 || should_stop() {
                    return Err(err);
                }
                tokio::time::sleep(backoff_delay(attempt)).await;
            }
        }
    }
    // Unreachable: the loop always returns on the last attempt.
    unreachable!("retry loop exhausted without returning")
}
