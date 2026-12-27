//! Oracle service runtime (parity with `Neo.Plugins.OracleService`).
//!
//! This module is the authoritative Oracle service implementation. Its
//! submodule layout mirrors the reference implementation:
//!
//! - `handlers`: blockchain-committing and wallet-changed hooks
//! - `lifecycle`: construction, start/stop and the unhandled-exception policy
//! - `processing`: request/timer loops, URL dispatch and per-request handling
//! - `transactions`: pending-queue signature aggregation, threshold relay and
//!   inbound `submitoracleresponse` handling
//! - `utils`: signature verification helper
//!
//! Every ledger-, wallet- and signer-facing dependency is expressed through the
//! port traits in [`crate::ports`], so this crate stays free of host-node
//! coupling while preserving the reference behaviour exactly.

mod admission;
mod assignment;
mod handlers;
mod lifecycle;
mod peers;
mod pending_journal;
mod processing;
mod transactions;
mod utils;

#[cfg(test)]
mod tests;

pub(crate) use crate::dedup::{ExpiringSet, FINISHED_CACHE_TTL};
pub(crate) use crate::error::OracleServiceError;
pub(crate) use crate::ports::{
    OracleSigner, OracleSnapshot, OracleWallet, ResponseTxBuilder, SignatureVerifier,
    SnapshotFactory, TxRelay,
};
pub(crate) use crate::settings::OracleServiceSettings;
pub(crate) use admission::Admissions;
pub use peers::OracleProgress;

use crate::dedup::OracleDedupState;
use crate::https::OracleHttpsProtocol;
use crate::neofs::OracleNeoFsProtocol;
use neo_cryptography::ECPoint;
use neo_protocol::payloads::Transaction;
use parking_lot::{Mutex, RwLock};
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64};
use std::sync::{Arc, Weak};
use std::time::{Duration, SystemTime};
use tokio::task::JoinHandle;

/// Refresh interval for the timer loop (3 minutes).
pub(crate) const REFRESH_INTERVAL: Duration = Duration::from_secs(3 * 60);

/// Timeout for sending signatures to other oracle nodes.
pub(crate) const SIGNATURE_SEND_TIMEOUT: Duration = Duration::from_secs(5);

/// Maximum URL length allowed.
pub(crate) const MAX_URL_LENGTH: usize = 2048;

/// Maximum number of pending requests in the queue.
pub const MAX_PENDING_QUEUE_SIZE: usize = 10000;

/// Maximum time a task can be pending before being considered expired (12 hours).
pub const MAX_TASK_PENDING_TIME: Duration = Duration::from_secs(12 * 60 * 60);

/// Lifecycle state of the oracle service.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OracleStatus {
    /// Waiting for an eligible wallet or the next on-chain designation.
    Unstarted,
    /// Currently processing oracle requests.
    Running,
    /// Explicitly stopped after running.
    Stopped,
}

impl OracleStatus {
    pub(crate) fn as_u8(self) -> u8 {
        self as u8
    }

    pub(crate) fn from_u8(value: u8) -> Self {
        match value {
            1 => OracleStatus::Running,
            2 => OracleStatus::Stopped,
            _ => OracleStatus::Unstarted,
        }
    }
}

/// Internal task state for pending oracle responses.
///
/// `signs` and `backup_signs` are keyed by [`ECPoint`] so that their iteration
/// order matches the ordering used by the multi-sig redemption script built in
/// `transactions::check_tx_sign`; `ECPoint`'s `Ord` compares by curve
/// coordinates (as in C#), not by encoded bytes.
pub(crate) struct OracleTask {
    pub(crate) tx: Option<Transaction>,
    pub(crate) backup_tx: Option<Transaction>,
    pub(crate) signs: BTreeMap<ECPoint, Vec<u8>>,
    pub(crate) backup_signs: BTreeMap<ECPoint, Vec<u8>>,
    pub(crate) timestamp: SystemTime,
}

type OracleServiceRef<S, W, Sig, TB, R, V> = Weak<OracleService<S, W, Sig, TB, R, V>>;

/// Oracle service runtime.
///
/// Generic over the infrastructure traits to allow integration with
/// different ledger/system implementations.
pub struct OracleService<S, W, Sig, TB, R, V>
where
    S: SnapshotFactory + Send + Sync + 'static,
    W: OracleWallet + Send + Sync + 'static,
    Sig: OracleSigner + Send + Sync + 'static,
    TB: ResponseTxBuilder + Send + Sync + 'static,
    R: TxRelay + Send + Sync + 'static,
    V: SignatureVerifier + Send + Sync + 'static,
{
    settings: OracleServiceSettings,
    status: AtomicU8,
    self_ref: RwLock<OracleServiceRef<S, W, Sig, TB, R, V>>,
    wallet: RwLock<Option<Arc<W>>>,
    signer: RwLock<Option<Arc<Sig>>>,
    snapshots: Arc<S>,
    tx_builder: Arc<TB>,
    relay: Arc<R>,
    verifier: Arc<V>,
    pending_queue: Mutex<HashMap<u64, OracleTask>>,
    pending_journal: RwLock<Option<Arc<pending_journal::PendingOracleJournal>>>,
    finished_cache: Mutex<ExpiringSet<u64>>,
    dedup: Mutex<OracleDedupState>,
    cancel: AtomicBool,
    generation: AtomicU64,
    assignment: RwLock<Vec<ECPoint>>,
    signing_tip: Option<Box<dyn Fn(u32) -> bool + Send + Sync>>,
    activation_task: Mutex<Option<JoinHandle<()>>>,
    lifecycle_lock: Mutex<()>,
    // Commit observers may run on a persistence worker outside a Tokio task.
    runtime: Option<tokio::runtime::Handle>,
    request_task: Mutex<Option<JoinHandle<()>>>,
    timer_task: Mutex<Option<JoinHandle<()>>>,
    counter: AtomicU64,
    coordination: Arc<peers::Coordination>,
    admissions: Option<Mutex<Admissions>>,
    https: OracleHttpsProtocol,
    neofs: OracleNeoFsProtocol,
}

impl<S, W, Sig, TB, R, V> std::fmt::Debug for OracleService<S, W, Sig, TB, R, V>
where
    S: SnapshotFactory + Send + Sync + 'static,
    S::Snapshot: OracleSnapshot,
    W: OracleWallet + Send + Sync + 'static,
    Sig: OracleSigner + Send + Sync + 'static,
    TB: ResponseTxBuilder + Send + Sync + 'static,
    R: TxRelay + Send + Sync + 'static,
    V: SignatureVerifier + Send + Sync + 'static,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OracleService")
            .field("settings", &self.settings)
            .field(
                "status",
                &self.status.load(std::sync::atomic::Ordering::Relaxed),
            )
            .field(
                "cancel",
                &self.cancel.load(std::sync::atomic::Ordering::Relaxed),
            )
            .finish_non_exhaustive()
    }
}

impl<S, W, Sig, TB, R, V> OracleService<S, W, Sig, TB, R, V>
where
    S: SnapshotFactory + Send + Sync + 'static,
    S::Snapshot: OracleSnapshot,
    W: OracleWallet + Send + Sync + 'static,
    Sig: OracleSigner + Send + Sync + 'static,
    TB: ResponseTxBuilder + Send + Sync + 'static,
    R: TxRelay + Send + Sync + 'static,
    V: SignatureVerifier + Send + Sync + 'static,
{
    /// Checks if a request ID is a duplicate and should be skipped.
    /// Returns true if the request ID is already in-flight or recently completed.
    pub fn is_duplicate_request(&self, request_id: u64) -> bool {
        if !self.settings.enable_deduplication {
            return false;
        }

        let now = SystemTime::now();
        let mut dedup = self.dedup.lock();

        // Check if request_id is currently being processed
        if dedup.in_flight.contains(&request_id) {
            tracing::debug!(
                target: "neo::oracle",
                request_id,
                "Request already in-flight"
            );
            return true;
        }

        // Check if we've seen this request_id recently (O(1) single-entry expiry eviction)
        if dedup.check_recent_completed_or_evict(request_id, now) {
            tracing::debug!(
                target: "neo::oracle",
                request_id,
                "Duplicate request detected (recent)"
            );
            return true;
        }

        // Mark request_id as in-flight
        dedup.start(request_id);

        false
    }

    /// Cleans up expired dedup entries outside the hot request check path.
    pub(crate) fn prune_dedup_expired(&self, now: SystemTime) {
        self.dedup.lock().prune_expired_completed(now);
    }

    /// Marks a request ID as completed and removes it from in-flight.
    pub fn mark_request_completed(&self, request_id: u64) {
        self.dedup.lock().complete(request_id, SystemTime::now());

        tracing::debug!(
            target: "neo::oracle",
            request_id,
            "Request marked as completed"
        );
    }

    /// Cleans up an in-flight request ID (call on error/timeout).
    pub fn cleanup_in_flight(&self, request_id: u64) {
        self.dedup.lock().cleanup_in_flight(request_id);
    }

    /// Validates a URL against security policies.
    pub fn validate_url(&self, url: &str) -> Result<(), OracleServiceError> {
        // Check whitelist/blacklist
        if !self.settings.is_url_allowed(url) {
            return Err(OracleServiceError::UrlBlocked);
        }

        // Additional SSRF validation (sync version for pre-check). Always runs;
        // AllowPrivate only relaxes loopback/RFC1918/ULA, not metadata/link-local.
        let policy =
            crate::security::SsrfHostPolicy::from_allow_private(self.settings.allow_private_host);
        if let Err(reason) = crate::security::validate_url_for_ssrf_with_policy(url, policy) {
            tracing::warn!(
                target: "neo::oracle",
                url = %url,
                reason = %reason,
                "URL failed SSRF validation"
            );
            return Err(OracleServiceError::UrlBlocked);
        }

        Ok(())
    }

    /// Gets the current deduplication cache size (for monitoring).
    pub fn dedup_cache_size(&self) -> usize {
        self.dedup.lock().completed.len()
    }

    /// Gets the current in-flight request count (for monitoring).
    pub fn in_flight_count(&self) -> usize {
        self.dedup.lock().in_flight.len()
    }

    /// Report exchange counters and queue depths without disclosing request data.
    #[must_use]
    pub fn progress(&self) -> OracleProgress {
        let in_flight = self.in_flight_count();
        let pending = self.pending_queue_size();
        // Read the enqueue count and its replies under the same lock.
        let mut admissions = self.admissions.as_ref().map(|state| state.lock());
        let report = self
            .coordination
            .progress(self.settings.nodes.len(), in_flight, pending);
        match admissions.as_mut() {
            Some(admissions) => admissions.snapshot(report),
            None => report,
        }
    }

    /// Signs `payload` through the injected signer port.
    ///
    /// Fails closed when no signer is installed, and never falls back to
    /// another key — matching the reference `sign_neo_payload` behaviour where
    /// the frozen sign intent is resolved against the trusted signer service.
    ///
    /// Public so host-node shells (e.g. neo-core's `OracleService`) can
    /// delegate their signing tests and diagnostics to the engine.
    pub async fn sign_neo_payload(
        &self,
        operation_id: String,
        account: neo_primitives::UInt160,
        payload: Vec<u8>,
        protocol: &str,
        fields: BTreeMap<String, String>,
    ) -> Result<Vec<u8>, OracleServiceError> {
        let signer = self.signer.read().clone().ok_or_else(|| {
            OracleServiceError::Processing(
                "oracle signing is disabled until a trusted signer service is installed"
                    .to_string(),
            )
        })?;
        signer
            .sign_payload(operation_id, account, payload, protocol, fields)
            .await
    }
}
