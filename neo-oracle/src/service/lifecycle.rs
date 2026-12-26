//! Construction, lifecycle transitions and the unhandled-exception policy.
//!
//! Mirrors the reference implementation's `service/lifecycle/{state,run,error}.rs`.

use super::{
    ExpiringSet, FINISHED_CACHE_TTL, OracleDedupState, OracleService, OracleServiceError,
    OracleServiceSettings, OracleSigner, OracleSnapshot, OracleStatus, OracleWallet,
    ResponseTxBuilder, SignatureVerifier, SnapshotFactory, TxRelay,
};
use crate::https::OracleHttpsProtocol;
use crate::neofs::OracleNeoFsProtocol;
use parking_lot::{Mutex, RwLock};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Weak};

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
    /// Creates the oracle service, normalizing the supplied settings.
    pub fn new(
        settings: OracleServiceSettings,
        snapshots: Arc<S>,
        tx_builder: Arc<TB>,
        relay: Arc<R>,
        verifier: Arc<V>,
    ) -> Result<Self, OracleServiceError> {
        let mut settings = settings;
        // Refuse MainNet + AllowPrivateHost before normalize mutates the flag.
        settings
            .validate_security_policy()
            .map_err(OracleServiceError::InvalidSettings)?;
        // Defense in depth: normalize also force-disables if override is absent.
        settings.normalize();
        Ok(Self {
            settings,
            status: AtomicU8::new(OracleStatus::Unstarted.as_u8()),
            self_ref: RwLock::new(Weak::new()),
            wallet: RwLock::new(None),
            signer: RwLock::new(None),
            snapshots,
            tx_builder,
            relay,
            verifier,
            pending_queue: Mutex::new(HashMap::new()),
            pending_journal: RwLock::new(None),
            finished_cache: Mutex::new(ExpiringSet::new(FINISHED_CACHE_TTL)),
            dedup: Mutex::new(OracleDedupState::default()),
            cancel: AtomicBool::new(false),
            lifecycle_lock: Mutex::new(()),
            request_task: Mutex::new(None),
            timer_task: Mutex::new(None),
            counter: AtomicU64::new(1),
            https: OracleHttpsProtocol::new(),
            neofs: OracleNeoFsProtocol::new(),
        })
    }

    /// Wires the service's weak self-reference (call once after `Arc`-ing).
    pub fn set_self_ref(self: &Arc<Self>) {
        *self.self_ref.write() = Arc::downgrade(self);
    }

    /// Sets the wallet used for oracle account selection.
    pub fn set_wallet(&self, wallet: Option<Arc<W>>) {
        *self.wallet.write() = wallet;
    }

    /// Installs the signer used for oracle response signatures.
    ///
    /// Mirrors `set_signer_client`: the signer is startup-authenticated and
    /// immutable for the lifetime of the installation.
    pub fn set_signer(&self, signer: Option<Arc<Sig>>) {
        *self.signer.write() = signer;
    }

    /// Installs a durable append-only journal for persisting unresolved Oracle
    /// response transactions across node restarts, returning recovered entries.
    pub fn enable_pending_journal(&self, path: &std::path::Path) -> Result<usize, String> {
        let journal = super::pending_journal::PendingOracleJournal::open(path)?;
        let recovered = journal.pending_records();
        let mut recovered_count = 0usize;
        let mut corrupt_ids = Vec::new();
        if !recovered.is_empty() {
            let mut queue = self.pending_queue.lock();
            let now = std::time::SystemTime::now();
            for rec in recovered {
                let mut reader = neo_primitives::codec::MemoryReader::new(&rec.tx_bytes);
                let parsed =
                    <neo_protocol::payloads::Transaction as neo_primitives::codec::Serializable>::deserialize(
                        &mut reader,
                    );
                if let Ok(_tx) = parsed
                    && reader.position() == rec.tx_bytes.len()
                {
                    // Insert with `tx: None` so `process_requests_loop` reconstructs both
                    // main and backup transaction templates cleanly after restart instead
                    // of wedging with `tx: Some(_), backup_tx: None`.
                    queue
                        .entry(rec.request_id)
                        .or_insert_with(|| super::OracleTask {
                            tx: None,
                            backup_tx: None,
                            signs: std::collections::BTreeMap::new(),
                            backup_signs: std::collections::BTreeMap::new(),
                            timestamp: now,
                        });
                    recovered_count += 1;
                } else {
                    corrupt_ids.push(rec.request_id);
                }
            }
        }
        for request_id in corrupt_ids {
            if let Err(err) = journal.remove(request_id) {
                tracing::warn!(
                    target: "neo::oracle",
                    request_id,
                    error = %err,
                    "failed to prune corrupt oracle request from journal"
                );
            }
        }
        *self.pending_journal.write() = Some(Arc::new(journal));
        Ok(recovered_count)
    }

    /// Returns the number of unresolved records currently stored in the pending journal.
    #[must_use]
    pub fn pending_journal_count(&self) -> usize {
        self.pending_journal
            .read()
            .as_ref()
            .map_or(0, |j| j.pending_records().len())
    }

    /// Returns the normalized settings in effect.
    pub fn settings(&self) -> &OracleServiceSettings {
        &self.settings
    }

    /// Returns the NeoFS protocol client used for `neofs:` oracle requests.
    pub fn neofs(&self) -> &OracleNeoFsProtocol {
        &self.neofs
    }

    /// Returns the HTTPS protocol client used for `https:` oracle requests.
    pub fn https(&self) -> &OracleHttpsProtocol {
        &self.https
    }

    /// Returns the current lifecycle status.
    pub fn status(&self) -> OracleStatus {
        OracleStatus::from_u8(self.status.load(Ordering::SeqCst))
    }

    /// Returns true while the service is running.
    pub fn is_running(&self) -> bool {
        self.status() == OracleStatus::Running
    }

    /// Starts the service with the given oracle wallet: resolves the oracle
    /// designated set and spawns the request and timer tasks.
    pub fn start(self: &Arc<Self>, wallet: Arc<W>) {
        let _lifecycle = self.lifecycle_lock.lock();
        if self.is_running() {
            return;
        }

        let snapshot = self.snapshots.snapshot();
        let height = match snapshot.ledger_height() {
            Ok(height) => height,
            Err(err) => {
                tracing::warn!(target: "neo::oracle", %err, "failed to read ledger height");
                return;
            }
        };
        let oracles = match snapshot.designated_oracles(height) {
            Ok(oracles) => oracles,
            Err(err) => {
                tracing::warn!(target: "neo::oracle", %err, "failed to load designated oracle list");
                return;
            }
        };

        if oracles.is_empty() {
            tracing::warn!(target: "neo::oracle", "oracle service unavailable (no designated oracles)");
            return;
        }

        if !wallet.has_oracle_account(&oracles) {
            tracing::warn!(target: "neo::oracle", "oracle service unavailable (wallet has no oracle key)");
            return;
        }

        *self.wallet.write() = Some(wallet);
        self.cancel.store(false, Ordering::SeqCst);
        self.status
            .store(OracleStatus::Running.as_u8(), Ordering::SeqCst);

        let request_task = {
            let service = Arc::clone(self);
            tokio::spawn(async move {
                service.process_requests_loop().await;
            })
        };

        let timer_task = {
            let service = Arc::clone(self);
            tokio::spawn(async move {
                service.timer_loop().await;
            })
        };

        *self.request_task.lock() = Some(request_task);
        *self.timer_task.lock() = Some(timer_task);

        tracing::info!(target: "neo::oracle", "oracle service started");
    }

    /// Stops the service, cancelling pending requests and timers.
    pub fn stop(&self) {
        let _lifecycle = self.lifecycle_lock.lock();
        self.cancel.store(true, Ordering::SeqCst);
        *self.wallet.write() = None;
        self.status
            .store(OracleStatus::Stopped.as_u8(), Ordering::SeqCst);
        self.pending_queue.lock().clear();
        self.dedup.lock().in_flight.clear();
        if let Some(handle) = self.request_task.lock().take() {
            handle.abort();
        }
        if let Some(handle) = self.timer_task.lock().take() {
            handle.abort();
        }
        tracing::info!(target: "neo::oracle", "oracle service stopped");
    }

    /// Applies the configured unhandled-exception policy to `err`.
    pub fn handle_error(&self, err: &OracleServiceError) {
        tracing::error!(target: "neo::oracle", error = %err, "oracle service error");
        self.settings.exception_policy.apply(|| self.stop());
    }
}
