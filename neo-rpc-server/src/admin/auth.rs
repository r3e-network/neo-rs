//! Bearer-token authentication and brute-force throttling for `/api/*` routes.
//!
//! The presented token is compared against a stored SHA-256 digest in
//! constant time (the same pattern neo-validator uses for its admin
//! listener), so the comparison leaks neither content nor length.
//!
//! On top of the comparison, failed attempts are throttled so online token
//! guessing is impractical: a source that keeps presenting wrong tokens gets
//! an exponentially growing backoff window, and failures spread over many
//! distinct sources trip a global circuit breaker that throttles unauthenticated
//! / invalid-token probes for a fixed period without locking out an operator
//! presenting the valid token.
//!
//! The breaker needs many sources on purpose. One address alone can only
//! throttle itself, so a lone attacker cannot lock the operator out. The
//! lock keeps its schedule too: attempts refused during a lock are not
//! counted, and a caller reaching the console over loopback is never held by
//! it (whatever can reach loopback can already read the token from the node
//! log). The per-source backoff still applies to everyone.
//!
//! Behind a TLS terminating proxy every client shares the proxy's address and
//! therefore one backoff window. `trusted_proxy` makes the console take the
//! client address from the `X-Forwarded-For` hop the proxy appended and refuse
//! every other connection. The policy is otherwise fixed (no knobs),
//! fail-closed, and shared by every route.

use parking_lot::Mutex;
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

/// Failures from one source before the per-source backoff engages.
const FAILURE_GRACE: u32 = 3;
/// First backoff window once the grace is exhausted; doubles per failure.
const BACKOFF_BASE_MS: u64 = 200;
/// Per-source backoff ceiling.
const BACKOFF_MAX_MS: u64 = 8_000;
/// Distinct sources that must fail inside [`GLOBAL_SOURCE_WINDOW_MS`] before
/// the global circuit breaker trips.
const GLOBAL_SOURCE_LIMIT: usize = 32;
/// Window in which those sources must have failed.
const GLOBAL_SOURCE_WINDOW_MS: u64 = 60_000;
/// How long authentication stays locked after the breaker trips.
const GLOBAL_LOCK_MS: u64 = 60_000;
/// Per-source table bound: an address flood resets the table, which only
/// costs the flooding sources their accumulated backoff windows.
const MAX_TRACKED_SOURCES: usize = 256;

/// Outcome of one authentication attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AuthDecision {
    /// Token accepted.
    Authorized,
    /// Token rejected: answer 401.
    Rejected,
    /// Throttled: answer 429 with a `Retry-After` of this many
    /// milliseconds.
    Throttled(u64),
}

/// Digest-backed token verifier with brute-force throttling.
#[derive(Debug)]
pub(crate) struct AdminAuth {
    token_digest: [u8; 32],
    /// Per-source failure state (`None` = source address unknown).
    sources: Mutex<HashMap<Option<IpAddr>, SourceState>>,
    /// Unix millisecond until which every non-loopback attempt is throttled.
    global_lock_until_ms: AtomicU64,
    /// Address of the reverse proxy every request must come through.
    trusted_proxy: Option<IpAddr>,
}

/// Backoff state for one request source.
#[derive(Debug, Default, Clone, Copy)]
struct SourceState {
    consecutive_failures: u32,
    retry_not_before_ms: u64,
    last_failure_ms: u64,
}

/// Normalizes IPv6 client addresses to their `/64` prefix so an attacker on a
/// single routed subnet cannot rotate interface IDs to bypass throttling or trip
/// the global circuit breaker.
fn canonical_source_key(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) if !v6.is_loopback() => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                IpAddr::V4(v4)
            } else {
                let s = v6.segments();
                IpAddr::V6(std::net::Ipv6Addr::new(s[0], s[1], s[2], s[3], 0, 0, 0, 0))
            }
        }
        other => other,
    }
}

impl AdminAuth {
    /// Builds the verifier from the static or ephemeral token.
    pub(crate) fn new(token: &str) -> Self {
        Self {
            token_digest: Sha256::digest(token.as_bytes()).into(),
            sources: Mutex::new(HashMap::new()),
            global_lock_until_ms: AtomicU64::new(0),
            trusted_proxy: None,
        }
    }

    /// Accepts connections coming from `proxy` only and takes the client
    /// address from the `X-Forwarded-For` header it appended.
    pub(crate) fn with_trusted_proxy(mut self, proxy: IpAddr) -> Self {
        self.trusted_proxy = Some(proxy);
        self
    }

    /// Resolves the address throttling is keyed on.
    ///
    /// Without a trusted proxy the TCP peer is the client and forwarding
    /// headers are ignored (anyone can write one). With one, only the proxy
    /// itself may connect and the client is the rightmost `X-Forwarded-For`
    /// entry — the hop the proxy observed, not what the client claims.
    pub(crate) fn client_source(
        &self,
        remote: Option<SocketAddr>,
        forwarded_for: Option<&str>,
    ) -> Result<Option<IpAddr>, ForbiddenSource> {
        let Some(proxy) = self.trusted_proxy else {
            return Ok(remote.map(|addr| addr.ip()));
        };
        let normalized_proxy = match proxy {
            IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(proxy, IpAddr::V4),
            IpAddr::V4(_) => proxy,
        };
        match remote {
            Some(addr) => {
                let remote_ip = match addr.ip() {
                    IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(addr.ip(), IpAddr::V4),
                    IpAddr::V4(_) => addr.ip(),
                };
                if remote_ip != normalized_proxy {
                    return Err(ForbiddenSource);
                }
            }
            None => return Err(ForbiddenSource),
        }
        // Fail closed: a proxy that forgets the header would otherwise fold
        // every client into one shared window.
        forwarded_for
            .and_then(|value| value.rsplit(',').next())
            .map(str::trim)
            .and_then(|hop| hop.parse::<IpAddr>().ok())
            .map(Some)
            .ok_or(ForbiddenSource)
    }

    /// Constant-time token check without throttling accounting.
    pub(crate) fn check(&self, presented: &str) -> bool {
        let presented_digest: [u8; 32] = Sha256::digest(presented.as_bytes()).into();
        (self.token_digest.ct_eq(&presented_digest)).into()
    }

    /// Verifies one attempt and advances the throttling state machine.
    ///
    /// While the global breaker is locked, or while the source sits in its
    /// backoff window, the attempt is refused before the token is even
    /// examined, so a throttled caller cannot distinguish a locked-out client
    /// from an attacker.
    ///
    /// Backoff-window refusals still count as failures (they prove the caller
    /// keeps guessing, and they keep the window of a hammering source open);
    /// global-lock refusals do not, because counting them would let a flood
    /// re-arm the breaker the moment each lock expires.
    pub(crate) fn authorize(&self, presented: &str, source: Option<IpAddr>) -> AuthDecision {
        let now = unix_ms();
        let source_key = source.map(canonical_source_key);

        // Per-source backoff window applies unconditionally so brute-force
        // guessing from a single IP or IPv6 /64 is strictly rate-limited.
        let throttled_until = {
            let sources = self.sources.lock();
            sources
                .get(&source_key)
                .filter(|state| now < state.retry_not_before_ms)
                .map(|state| state.retry_not_before_ms)
        };
        if let Some(until) = throttled_until {
            let retry_after = self.register_failure(now, source_key);
            return AuthDecision::Throttled(retry_after.max(until.saturating_sub(now)));
        }

        // Verify the constant-time token BEFORE applying the global circuit
        // breaker so distributed unauthenticated probes can never lock out an
        // operator presenting the valid bearer token.
        if self.check(presented) {
            let mut sources = self.sources.lock();
            sources.remove(&source_key);
            return AuthDecision::Authorized;
        }

        // Global circuit breaker: throttle invalid-token attempts from non-loopback
        // sources AND still advance per-source backoff so an attacker cannot use an
        // active global lock to brute-force unlimited tokens per second without
        // entering `self.sources` (without re-arming `global_lock_until_ms`).
        let lock_until = self.global_lock_until_ms.load(Ordering::Acquire);
        if now < lock_until && !source.is_some_and(|ip| ip.is_loopback()) {
            let per_source_retry = self.record_per_source_failure(now, source_key);
            let global_retry = lock_until.saturating_sub(now).max(1);
            return AuthDecision::Throttled(global_retry.max(per_source_retry));
        }

        match self.register_failure(now, source_key) {
            0 => AuthDecision::Rejected,
            retry_after_ms => AuthDecision::Throttled(retry_after_ms),
        }
    }

    /// Records per-source exponential backoff without mutating the global circuit
    /// breaker window (used when an invalid attempt arrives during an active global lock).
    fn record_per_source_failure(&self, now: u64, source: Option<IpAddr>) -> u64 {
        let mut sources = self.sources.lock();
        if sources.len() >= MAX_TRACKED_SOURCES {
            sources.retain(|_, state| {
                now.saturating_sub(state.last_failure_ms) < GLOBAL_SOURCE_WINDOW_MS
                    || now < state.retry_not_before_ms
            });
            while sources.len() >= MAX_TRACKED_SOURCES {
                let Some(oldest_key) = sources
                    .iter()
                    .min_by_key(|(_, state)| state.last_failure_ms)
                    .map(|(&key, _)| key)
                else {
                    break;
                };
                sources.remove(&oldest_key);
            }
        }
        let state = sources.entry(source).or_default();
        if now.saturating_sub(state.last_failure_ms) >= GLOBAL_SOURCE_WINDOW_MS {
            state.consecutive_failures = 0;
        }
        state.consecutive_failures = state.consecutive_failures.saturating_add(1);
        state.last_failure_ms = now;
        let shift = state.consecutive_failures.saturating_sub(1).min(16);
        let backoff_ms = BACKOFF_BASE_MS
            .saturating_mul(1u64 << shift)
            .min(BACKOFF_MAX_MS);
        state.retry_not_before_ms = now.saturating_add(backoff_ms);
        backoff_ms
    }

    /// Records a failure: logs it, advances the per-source backoff, and trips
    /// the global breaker once enough distinct sources failed recently.
    /// Returns the retry-after milliseconds when the caller must answer
    /// throttled (0 otherwise).
    fn register_failure(&self, now: u64, source: Option<IpAddr>) -> u64 {
        let source_label = source.map_or_else(|| "unknown".to_string(), |ip| ip.to_string());
        tracing::warn!(
            target: "neo::admin",
            source = %source_label,
            "admin console: rejected admin token"
        );

        let (per_source, recent_sources) = {
            let mut sources = self.sources.lock();
            if sources.len() >= MAX_TRACKED_SOURCES {
                sources.retain(|_, state| {
                    now.saturating_sub(state.last_failure_ms) < GLOBAL_SOURCE_WINDOW_MS
                        || now < state.retry_not_before_ms
                });
                while sources.len() >= MAX_TRACKED_SOURCES {
                    let Some(oldest_key) = sources
                        .iter()
                        .min_by_key(|(_, state)| state.last_failure_ms)
                        .map(|(&key, _)| key)
                    else {
                        break;
                    };
                    sources.remove(&oldest_key);
                }
            }
            let state = sources.entry(source).or_default();
            state.consecutive_failures = state.consecutive_failures.saturating_add(1);
            state.last_failure_ms = now;
            let per_source = if state.consecutive_failures > FAILURE_GRACE {
                let exponent = (state.consecutive_failures - FAILURE_GRACE - 1).min(16);
                let delay = BACKOFF_BASE_MS
                    .saturating_mul(1_u64 << exponent)
                    .min(BACKOFF_MAX_MS);
                state.retry_not_before_ms = now + delay;
                delay
            } else {
                0
            };
            let recent_sources = sources
                .values()
                .filter(|state| now.saturating_sub(state.last_failure_ms) < GLOBAL_SOURCE_WINDOW_MS)
                .count();
            (per_source, recent_sources)
        };

        // Only in-window refusals of an already throttled source land here
        // without being evaluated; they add no new source, so the breaker
        // still measures how many addresses are actually guessing.
        if recent_sources >= GLOBAL_SOURCE_LIMIT {
            let until = now + GLOBAL_LOCK_MS;
            self.global_lock_until_ms.store(until, Ordering::Release);
            tracing::error!(
                target: "neo::admin",
                sources = recent_sources,
                lock_secs = GLOBAL_LOCK_MS / 1000,
                "admin console: token failures from many sources; API auth locked"
            );
            return GLOBAL_LOCK_MS;
        }
        per_source
    }
}

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// Error raised when a trusted proxy is configured and the request
/// did not arrive through it (or carried no usable `X-Forwarded-For`).
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ForbiddenSource;

/// Error raised when throttling refuses an attempt: carries the
/// `Retry-After` window in milliseconds.
#[derive(Debug)]
pub(crate) struct AuthThrottled(pub(crate) u64);

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "correct-horse-battery";

    #[test]
    fn matching_token_is_accepted() {
        let auth = AdminAuth::new(TOKEN);
        assert!(auth.check(TOKEN));
    }

    #[test]
    fn wrong_token_is_rejected() {
        let auth = AdminAuth::new(TOKEN);
        assert!(!auth.check("wrong-token"));
        assert!(!auth.check(""));
    }

    #[test]
    fn digest_comparison_is_length_insensitive() {
        // Tokens of different lengths hash to the same digest length; the
        // comparison must not short-circuit on length.
        let auth = AdminAuth::new("a");
        assert!(!auth.check("a longer token starting with a"));
    }

    #[test]
    fn failures_within_grace_stay_401_then_backoff_engages() {
        let auth = AdminAuth::new(TOKEN);
        let source = Some("127.0.0.1".parse::<IpAddr>().unwrap());
        for _ in 0..FAILURE_GRACE {
            assert_eq!(auth.authorize("wrong", source), AuthDecision::Rejected);
        }
        // The attempt that first exceeds the grace returns its backoff
        // window (the base delay) instead of a plain 401.
        assert_eq!(
            auth.authorize("wrong", source),
            AuthDecision::Throttled(BACKOFF_BASE_MS)
        );
    }

    #[test]
    fn successful_auth_clears_failure_state() {
        let auth = AdminAuth::new(TOKEN);
        let source = Some("127.0.0.1".parse::<IpAddr>().unwrap());
        // Two typos stay inside the grace, then the correct token is
        // accepted immediately (no residual window).
        assert_eq!(auth.authorize("wrong", source), AuthDecision::Rejected);
        assert_eq!(auth.authorize("wrong", source), AuthDecision::Rejected);
        assert_eq!(auth.authorize(TOKEN, source), AuthDecision::Authorized);
    }

    fn addr(octet: u8) -> Option<IpAddr> {
        Some(IpAddr::V4(std::net::Ipv4Addr::new(10, 0, octet, 1)))
    }

    #[test]
    fn single_source_flood_cannot_lock_the_operator_out() {
        let auth = AdminAuth::new(TOKEN);
        let operator = Some("127.0.0.1".parse::<IpAddr>().unwrap());
        // Every attempt the attacker makes is counted, including the ones
        // its own backoff window refuses; a lone address still never trips
        // the breaker.
        for _ in 0..GLOBAL_SOURCE_LIMIT * 4 {
            assert!(matches!(
                auth.authorize("wrong", addr(9)),
                AuthDecision::Rejected | AuthDecision::Throttled(_)
            ));
        }
        assert_eq!(auth.global_lock_until_ms.load(Ordering::Acquire), 0);
        assert_eq!(auth.authorize(TOKEN, operator), AuthDecision::Authorized);
    }

    #[test]
    fn failures_from_many_distinct_sources_trip_the_global_lock() {
        let auth = AdminAuth::new(TOKEN);
        for octet in 1..GLOBAL_SOURCE_LIMIT as u8 {
            auth.authorize("wrong", addr(octet));
        }
        assert_eq!(
            auth.global_lock_until_ms.load(Ordering::Acquire),
            0,
            "one source short of the limit must not trip"
        );

        // The limit-th distinct source trips it; invalid probes from new sources
        // are throttled, while an operator holding the valid token is still admitted.
        assert_eq!(
            auth.authorize("wrong", addr(200)),
            AuthDecision::Throttled(GLOBAL_LOCK_MS)
        );
        assert!(matches!(
            auth.authorize("wrong", addr(250)),
            AuthDecision::Throttled(_)
        ));
        assert_eq!(auth.authorize(TOKEN, addr(251)), AuthDecision::Authorized);
    }

    #[test]
    fn stale_failures_do_not_count_toward_the_breaker() {
        let auth = AdminAuth::new(TOKEN);
        for octet in 1..GLOBAL_SOURCE_LIMIT as u8 {
            auth.authorize("wrong", addr(octet));
        }
        // Those sources failed long ago: they are not a distributed attack.
        let now = unix_ms();
        for state in auth.sources.lock().values_mut() {
            state.last_failure_ms = now - GLOBAL_SOURCE_WINDOW_MS - 1;
        }
        assert_eq!(auth.authorize("wrong", addr(200)), AuthDecision::Rejected);
        assert_eq!(auth.global_lock_until_ms.load(Ordering::Acquire), 0);
    }

    #[test]
    fn flood_during_global_lock_cannot_extend_the_lockout() {
        let auth = AdminAuth::new(TOKEN);
        let operator = addr(250);
        for octet in 1..=GLOBAL_SOURCE_LIMIT as u8 {
            auth.authorize("wrong", addr(octet));
        }
        let tripped_at = auth.global_lock_until_ms.load(Ordering::Acquire);
        assert!(tripped_at > 0, "the breaker should have tripped");

        // Fresh addresses knocking throughout (and past) the lock window
        // must not re-arm or extend it.
        for octet in 100..200 {
            assert!(matches!(
                auth.authorize("wrong", addr(octet)),
                AuthDecision::Throttled(_)
            ));
        }
        assert_eq!(
            auth.global_lock_until_ms.load(Ordering::Acquire),
            tripped_at,
            "refusals during the lock must not move the expiry"
        );

        // Once the window has elapsed the operator gets in again.
        auth.global_lock_until_ms.store(0, Ordering::Release);
        assert_eq!(auth.authorize(TOKEN, operator), AuthDecision::Authorized);
    }

    #[test]
    fn loopback_caller_is_not_held_by_the_global_lock() {
        let auth = AdminAuth::new(TOKEN);
        for octet in 1..=GLOBAL_SOURCE_LIMIT as u8 {
            auth.authorize("wrong", addr(octet));
        }
        assert!(auth.global_lock_until_ms.load(Ordering::Acquire) > 0);

        let local = Some("127.0.0.1".parse::<IpAddr>().unwrap());
        assert_eq!(auth.authorize(TOKEN, local), AuthDecision::Authorized);
        // ...but the per-source backoff still applies to it.
        for _ in 0..=FAILURE_GRACE {
            auth.authorize("wrong", local);
        }
        assert!(matches!(
            auth.authorize(TOKEN, local),
            AuthDecision::Throttled(_)
        ));
    }

    #[test]
    fn forwarding_headers_are_ignored_without_a_trusted_proxy() {
        let auth = AdminAuth::new(TOKEN);
        let peer: SocketAddr = "203.0.113.5:5000".parse().unwrap();
        assert_eq!(
            auth.client_source(Some(peer), Some("127.0.0.1")),
            Ok(Some("203.0.113.5".parse().unwrap()))
        );
        assert_eq!(auth.client_source(None, Some("127.0.0.1")), Ok(None));
    }

    #[test]
    fn only_the_trusted_proxy_may_call_and_it_names_the_client() {
        let auth = AdminAuth::new(TOKEN).with_trusted_proxy("127.0.0.1".parse().unwrap());
        let proxy: SocketAddr = "127.0.0.1:5000".parse().unwrap();

        // Direct connections from anywhere else are refused, even with a
        // forwarding header that names the proxy.
        let outsider: SocketAddr = "203.0.113.5:5000".parse().unwrap();
        assert!(
            auth.client_source(Some(outsider), Some("127.0.0.1"))
                .is_err()
        );
        assert!(auth.client_source(None, Some("127.0.0.1")).is_err());

        // The client is the hop the proxy appended, not the leftmost one
        // the client may have forged.
        let client = Some("198.51.100.7".parse().unwrap());
        assert_eq!(
            auth.client_source(Some(proxy), Some("10.0.0.9, 198.51.100.7")),
            Ok(client)
        );

        // No usable header fails closed instead of sharing one window.
        assert!(auth.client_source(Some(proxy), None).is_err());
        assert!(auth.client_source(Some(proxy), Some("")).is_err());
        assert!(auth.client_source(Some(proxy), Some("unknown")).is_err());
    }

    #[test]
    fn valid_token_is_not_locked_out_by_global_circuit_breaker_and_ipv6_buckets_by_slash64() {
        let auth = AdminAuth::new(TOKEN);
        // Simulate 32 distinct wrong-token probes tripping the global breaker.
        for i in 0..GLOBAL_SOURCE_LIMIT {
            let ip = IpAddr::V4(std::net::Ipv4Addr::new(198, 51, 100, (i + 1) as u8));
            assert_ne!(
                auth.authorize("wrong-token", Some(ip)),
                AuthDecision::Authorized
            );
        }
        // A valid operator token from an unthrottled remote IP MUST still succeed.
        let operator: IpAddr = "203.0.113.42".parse().unwrap();
        assert_eq!(
            auth.authorize(TOKEN, Some(operator)),
            AuthDecision::Authorized
        );

        // Two IPv6 addresses in the same /64 share one per-source backoff bucket.
        let v6_a: IpAddr = "2001:db8:1:2::1".parse().unwrap();
        let v6_b: IpAddr = "2001:db8:1:2::9999".parse().unwrap();
        assert_eq!(canonical_source_key(v6_a), canonical_source_key(v6_b));
    }
}
