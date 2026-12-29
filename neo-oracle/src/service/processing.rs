//! Request and timer loops, URL dispatch and per-request processing.
//!
//! Mirrors the reference implementation's `service/processing/*`.

use super::{
    MAX_URL_LENGTH, OracleService, OracleServiceError, OracleSigner, OracleSnapshot, OracleWallet,
    REFRESH_INTERVAL, ResponseTxBuilder, SignatureVerifier, SnapshotFactory, TxRelay,
};
use crate::filter::filter_json;
use crate::request::OracleRequest;

use neo_primitives::{OracleResponseCode, UInt160};
use neo_protocol::get_sign_data_vec;
use neo_protocol::payloads::Transaction;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, SystemTime};
use tokio::task::JoinSet;

async fn finish_broadcasts(mut broadcasts: JoinSet<()>) {
    while let Some(result) = broadcasts.join_next().await {
        if let Err(error) = result {
            tracing::warn!(target: "neo::oracle", %error, "Oracle submission task stopped");
        }
    }
}

struct InFlightCleanupGuard<'a> {
    dedup: &'a parking_lot::Mutex<crate::dedup::OracleDedupState>,
    generation: &'a std::sync::atomic::AtomicU64,
    expected: u64,
    request: Option<u64>,
}

impl Drop for InFlightCleanupGuard<'_> {
    fn drop(&mut self) {
        if let Some(request_id) = self.request {
            let mut dedup = self.dedup.lock();
            if self.generation.load(Ordering::SeqCst) == self.expected {
                dedup.cleanup_in_flight(request_id);
            }
        }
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
    /// A peer's signature alone can create a task before we fetch the URL.
    /// Only a locally built transaction or a finished response skips that work.
    fn needs_response(&self, request_id: u64) -> bool {
        if self.is_request_finished(request_id) {
            return false;
        }
        self.pending_queue
            .lock()
            .get(&request_id)
            .is_none_or(|task| task.tx.is_none())
    }

    /// Main request processing loop.
    pub(crate) async fn process_requests_loop(self: Arc<Self>, generation: u64) {
        use futures::stream::{self, StreamExt};

        const MAX_CONCURRENT_ORACLE_REQUESTS: usize = 8;
        const SCAN_INTERVAL: Duration = Duration::from_millis(500);
        const MAX_SCAN_RETRY: Duration = Duration::from_secs(8);

        let mut retry_delay = SCAN_INTERVAL;
        while self.live(generation) {
            // Drop the snapshot before sleeping. Only a successful scan can
            // establish that an entry should leave the queue and journal.
            let scan = {
                let snapshot = self.snapshots.snapshot();
                self.check_assignment(generation, &snapshot, None)
                    .and_then(|()| snapshot.get_requests())
            };
            let requests = match scan {
                Ok(requests) => {
                    retry_delay = SCAN_INTERVAL;
                    requests
                }
                Err(OracleServiceError::Disabled) => {
                    tokio::time::sleep(SCAN_INTERVAL).await;
                    continue;
                }
                Err(error) => {
                    tracing::warn!(
                        target: "neo::oracle",
                        %error,
                        retry_ms = retry_delay.as_millis(),
                        "failed to scan oracle requests, retaining pending responses"
                    );
                    tokio::time::sleep(retry_delay).await;
                    retry_delay = (retry_delay * 2).min(MAX_SCAN_RETRY);
                    continue;
                }
            };
            {
                let _lifecycle = self.lifecycle_lock.lock();
                if !self.live(generation) {
                    break;
                }
                self.sync_pending_queue_with_requests(&requests);
            }
            self.retry_local_failures();

            let mut seen_urls = HashSet::new();
            let mut dispatch = Vec::new();
            for (request_id, request) in requests {
                if !self.live(generation) {
                    break;
                }

                // Multiple pending requests sharing the same URL are resolved
                // together inside `process_request` via `get_requests_by_url`.
                // Check queue and co-URL deduplication BEFORE inserting into
                // `dedup.in_flight` so skipped co-URL requests never leak in
                // `in_flight` without an `InFlightCleanupGuard`.
                if !self.needs_response(request_id) || seen_urls.contains(&request.url) {
                    continue;
                }

                let _lifecycle = self.lifecycle_lock.lock();
                if !self.live(generation) {
                    break;
                }
                if self.settings.enable_deduplication && self.is_duplicate_request(request_id) {
                    tracing::debug!(
                        target: "neo::oracle",
                        request_id,
                        url = %request.url,
                        "Skipping duplicate request"
                    );
                    continue;
                }

                seen_urls.insert(request.url.clone());
                dispatch.push((request_id, request));
            }

            if !dispatch.is_empty() {
                let this = Arc::clone(&self);
                stream::iter(dispatch)
                    .for_each_concurrent(MAX_CONCURRENT_ORACLE_REQUESTS, |(request_id, request)| {
                        let this = Arc::clone(&this);
                        async move {
                            let mut in_flight_guard =
                                this.settings
                                    .enable_deduplication
                                    .then(|| InFlightCleanupGuard {
                                        dedup: &this.dedup,
                                        generation: &this.generation,
                                        expected: generation,
                                        request: Some(request_id),
                                    });
                            match this.process_request(generation, request_id, request).await {
                                Ok(processed_ids) => {
                                    let _lifecycle = this.lifecycle_lock.lock();
                                    if !this.live(generation) {
                                        return;
                                    }
                                    // A URL batch may succeed for siblings only, or the
                                    // second snapshot may no longer list this request.
                                    // complete() releases only the IDs it receives.
                                    if let Some(guard) = in_flight_guard.as_mut()
                                        && processed_ids.contains(&request_id)
                                    {
                                        guard.request = None;
                                    }
                                    for id in processed_ids {
                                        this.mark_request_completed(id);
                                    }
                                }
                                Err(OracleServiceError::Disabled) => {}
                                Err(err) => {
                                    if this.live(generation) {
                                        this.handle_error(&err);
                                    }
                                    drop(in_flight_guard);
                                }
                            }
                        }
                    })
                    .await;
            }

            if !self.live(generation) {
                break;
            }
            tokio::time::sleep(SCAN_INTERVAL).await;
        }

        // Cancellation may represent a suspension or wallet replacement.
        // Only the lifecycle owner can publish the next state.
    }

    /// Timer loop for cache cleanup and signature resending.
    pub(crate) async fn timer_loop(self: Arc<Self>, generation: u64) {
        let mut interval = tokio::time::interval(REFRESH_INTERVAL);
        loop {
            interval.tick().await;
            if !self.live(generation) {
                break;
            }

            let now = SystemTime::now();
            let mut expired_requests = Vec::new();
            let mut resend = Vec::new();
            let mut broadcasts = JoinSet::new();

            {
                let queue = self.pending_queue.lock();
                let wallet = self.wallet.read().clone();
                if let Some(wallet) = wallet {
                    for (request_id, task) in queue.iter() {
                        if let Ok(span) = now.duration_since(task.timestamp) {
                            if span > self.settings.max_task_timeout {
                                expired_requests.push((*request_id, task.timestamp));
                                continue;
                            }
                            if span > REFRESH_INTERVAL {
                                let oracles: Vec<_> = task.backup_signs.keys().cloned().collect();
                                for (account, pubkey) in wallet.oracle_accounts(&oracles) {
                                    if let Some(sign) = task.backup_signs.get(&pubkey) {
                                        resend.push((*request_id, sign.clone(), account, pubkey));
                                    }
                                }
                            }
                        }
                    }
                }
            }

            for (request_id, sign, account, pubkey) in resend {
                match self
                    .sign_submission(generation, request_id, &sign, account, &pubkey)
                    .await
                {
                    Ok(proof) => {
                        self.broadcast_signature(&mut broadcasts, request_id, sign, pubkey, proof);
                    }
                    Err(OracleServiceError::Disabled) => break,
                    Err(error) => tracing::warn!(
                        target: "neo::oracle",
                        request_id,
                        %error,
                        "failed to authorize refreshed oracle response signature"
                    ),
                }
            }
            finish_broadcasts(broadcasts).await;
            if !self.live(generation) {
                break;
            }

            if !expired_requests.is_empty() {
                // Blocking work can outlive its caller. Never erase a later
                // generation's rebuilt task or its journal entry.
                let service = self.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    let _lifecycle = service.lifecycle_lock.lock();
                    if !service.live(generation) {
                        return;
                    }
                    let journal = service.pending_journal.read().clone();
                    for (request_id, timestamp) in expired_requests {
                        {
                            let mut queue = service.pending_queue.lock();
                            if queue
                                .get(&request_id)
                                .is_none_or(|task| task.timestamp != timestamp)
                            {
                                continue;
                            }
                            queue.remove(&request_id);
                        }
                        if let Some(journal) = &journal
                            && let Err(err) = journal.remove(request_id)
                        {
                            tracing::warn!(
                                target: "neo::oracle",
                                request_id,
                                error = %err,
                                "failed to remove expired oracle request from journal"
                            );
                        }
                    }
                })
                .await;
            }

            self.cleanup_finished_cache(now);
            self.prune_dedup_expired(now);

            // Periodically clean up stale in-flight requests (safety measure)
            if self.settings.enable_deduplication {
                self.cleanup_stale_in_flight();
            }
        }
    }

    /// Logs the current in-flight and dedup-cache occupancy.
    fn cleanup_stale_in_flight(&self) {
        let in_flight_count = self.in_flight_count();
        let dedup_cache_size = self.dedup_cache_size();

        if in_flight_count > 0 || dedup_cache_size > 0 {
            tracing::debug!(
                target: "neo::oracle",
                in_flight = in_flight_count,
                dedup_cache = dedup_cache_size,
                "Deduplication cache status"
            );
        }
    }

    /// Drops pending-queue entries whose request is no longer on-chain and
    /// removes them from the durable recovery journal so stale entries cannot
    /// resurrect on restart.
    pub(crate) fn sync_pending_queue_with_requests(&self, requests: &[(u64, OracleRequest)]) {
        let offchain = requests.iter().map(|(id, _)| *id).collect::<HashSet<_>>();

        let removed_ids: Vec<u64> = {
            let mut queue = self.pending_queue.lock();
            let removed: Vec<u64> = queue
                .keys()
                .copied()
                .filter(|id| !offchain.contains(id))
                .collect();
            for id in &removed {
                queue.remove(id);
            }
            removed
        };
        if !removed_ids.is_empty()
            && let Some(journal) = self.pending_journal.read().as_ref()
        {
            for request_id in removed_ids {
                if let Err(err) = journal.remove(request_id) {
                    tracing::warn!(
                        target: "neo::oracle",
                        request_id,
                        error = %err,
                        "failed to remove fulfilled oracle request from journal"
                    );
                }
            }
        }
    }

    /// Checks if a request has already been responded to.
    pub fn is_request_finished(&self, request_id: u64) -> bool {
        self.finished_cache.lock().contains(&request_id)
    }

    /// Prunes expired entries from the finished-request cache.
    pub fn cleanup_finished_cache(&self, now: SystemTime) {
        self.finished_cache
            .lock()
            .prune_expired(now, crate::dedup::ExpiryBoundary::Inclusive);
    }

    /// Fetches `url` and returns the oracle response code and body.
    ///
    /// Faithful port of the reference `process_url`: length and emptiness are
    /// checked first, `neofs:` requests use the REST/gRPC protocol stack with
    /// explicit wallet-key requirements, only `https` is dispatched to the
    /// HTTP client under a hard 60-second ceiling, and every other scheme
    /// yields [`OracleResponseCode::ProtocolNotSupported`].
    pub async fn process_url(&self, url: &str) -> (OracleResponseCode, String) {
        // Validate URL length
        if url.len() > MAX_URL_LENGTH {
            tracing::warn!(
                target: "neo::oracle",
                url_length = url.len(),
                max_length = MAX_URL_LENGTH,
                "URL too long"
            );
            return (
                OracleResponseCode::Error,
                format!("URL too long: {} > {MAX_URL_LENGTH}", url.len()),
            );
        }

        // Validate URL is not empty
        if url.is_empty() {
            return (OracleResponseCode::Error, "Empty URL".to_string());
        }

        // Handle NeoFS protocol. Public REST objects and complete pre-provisioned
        // credentials need no private key. Automatic bearer signing and every
        // gRPC request require the real key of an unlocked designated account.
        if url
            .as_bytes()
            .get(..6)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"neofs:"))
        {
            if !self.settings.is_url_allowed(url) {
                tracing::warn!(target: "neo::oracle", url = %url, "NeoFS URL blocked by policy");
                return (OracleResponseCode::Forbidden, String::new());
            }
            let token = self
                .settings
                .neofs_bearer_token
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty());
            let signature = self
                .settings
                .neofs_bearer_signature
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty());
            let signature_key = self
                .settings
                .neofs_bearer_signature_key
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty());
            let invalid_auth = signature.is_some() != signature_key.is_some()
                || (signature.is_some() && token.is_none())
                || (self.settings.neofs_auto_sign_bearer && token.is_none());
            if invalid_auth {
                tracing::warn!(target: "neo::oracle", "NeoFS authentication configuration is incomplete");
                return (OracleResponseCode::Error, String::new());
            }

            let needs_key = self.settings.neofs_use_grpc
                || (self.settings.neofs_auto_sign_bearer && signature.is_none());
            let oracle_key = if needs_key {
                (|| {
                    let wallet = self.wallet.read().clone()?;
                    let snapshot = self.snapshots.snapshot();
                    self.check_assignment(self.generation(), &snapshot, None)
                        .ok()?;
                    let height = snapshot.ledger_height().ok()?;
                    let oracles = snapshot.designated_oracles(height).ok()?;
                    let (account, _) = wallet.oracle_accounts(&oracles).into_iter().next()?;
                    wallet.oracle_key(&account)
                })()
            } else {
                None
            };
            if needs_key && oracle_key.is_none() {
                tracing::warn!(
                    target: "neo::oracle",
                    "NeoFS signing requires an unlocked designated Oracle wallet key"
                );
                return (OracleResponseCode::Error, String::new());
            }
            let timeout = std::cmp::min(self.settings.max_oracle_timeout, Duration::from_secs(60));
            let fut = self.neofs.process(&self.settings, url, oracle_key.as_ref());
            return match tokio::time::timeout(timeout, fut).await {
                Ok(result) => result,
                Err(_) => {
                    tracing::warn!(
                        target: "neo::oracle",
                        url = %url,
                        timeout_secs = timeout.as_secs(),
                        "NeoFS Oracle request timed out"
                    );
                    (OracleResponseCode::Error, String::new())
                }
            };
        }

        // Parse and validate URL
        let parsed = match url::Url::parse(url) {
            Ok(uri) => uri,
            Err(e) => {
                tracing::warn!(
                    target: "neo::oracle",
                    url = %url,
                    error = %e,
                    "Failed to parse URL"
                );
                return (OracleResponseCode::Error, format!("Invalid url:<{url}>"));
            }
        };

        // Validate scheme
        let scheme = parsed.scheme();
        if scheme.eq_ignore_ascii_case("https") {
            // Apply timeout with a maximum ceiling
            let timeout = std::cmp::min(self.settings.max_oracle_timeout, Duration::from_secs(60));
            let fut = self.https.process(&self.settings, parsed);
            return match tokio::time::timeout(timeout, fut).await {
                Ok(result) => result,
                Err(_) => {
                    tracing::warn!(
                        target: "neo::oracle",
                        url = %url,
                        timeout_secs = timeout.as_secs(),
                        "Oracle request timed out"
                    );
                    (OracleResponseCode::Timeout, String::new())
                }
            };
        }

        (
            OracleResponseCode::ProtocolNotSupported,
            format!("Invalid Protocol:<{url}>"),
        )
    }

    /// Signs one oracle response transaction (main or backup) for `account`.
    ///
    /// The operation id embeds the transaction hash, the metadata repeats it
    /// as `transaction_hash`, and the backup transaction flags itself with
    /// `backup: "true"` — the reference metadata shape.
    async fn sign_response_transaction(
        &self,
        pending_id: u64,
        account: UInt160,
        tx: &Transaction,
        data: Vec<u8>,
        backup: bool,
    ) -> Result<Vec<u8>, OracleServiceError> {
        let hash = tx.hash();
        let backup_flag = if backup { "true" } else { "false" };
        self.sign_neo_payload(
            format!(
                "oracle-tx:{}:{pending_id}:{account}:{hash}",
                self.settings.network,
            ),
            account,
            data,
            "neo-n3-oracle-response-transaction",
            std::collections::BTreeMap::from([
                ("request_id".to_string(), pending_id.to_string()),
                ("transaction_hash".to_string(), hash.to_string()),
                ("backup".to_string(), backup_flag.to_string()),
            ]),
        )
        .await
    }

    /// Processes a single oracle URL batch and returns all matching processed request IDs.
    ///
    /// Acquires short-lived snapshots strictly around synchronous ledger reads and
    /// transaction construction so MDBX MVCC read transactions are never pinned across
    /// network or signing `.await` points.
    pub(crate) async fn process_request(
        &self,
        generation: u64,
        request_id: u64,
        request: OracleRequest,
    ) -> Result<Vec<u64>, OracleServiceError> {
        tracing::debug!(
            target: "neo::oracle",
            request_id,
            url = %request.url,
            "processing oracle request"
        );

        let initial_oracles = {
            let snapshot = self.snapshots.snapshot();
            self.check_assignment(generation, &snapshot, None)?;
            let height = snapshot.ledger_height()?;
            snapshot
                .designated_oracles(height)
                .map_err(|err| OracleServiceError::Processing(err.to_string()))?
        };
        if initial_oracles.is_empty() {
            return Err(OracleServiceError::Processing(
                "oracle nodes not designated".to_string(),
            ));
        }

        let (code, data) = self.process_url(&request.url).await;
        let (oracle_nodes, response_pairs) = {
            let snapshot = self.snapshots.snapshot();
            self.check_assignment(generation, &snapshot, None)?;
            let height = snapshot.ledger_height()?;
            let oracle_nodes = snapshot
                .designated_oracles(height)
                .map_err(|err| OracleServiceError::Processing(err.to_string()))?;
            if oracle_nodes.is_empty() {
                return Err(OracleServiceError::Processing(
                    "oracle nodes not designated".to_string(),
                ));
            }
            let pairs = snapshot
                .get_requests_by_url(&request.url)
                .map_err(|err| OracleServiceError::Processing(err.to_string()))?;
            (oracle_nodes, pairs)
        };

        let mut broadcasts = JoinSet::new();
        let mut processed_ids = Vec::with_capacity(response_pairs.len());
        for (pending_id, pending_request) in response_pairs {
            // A retry can see successful siblings until their responses are
            // persisted. Do not rebuild or relay those transactions again.
            if pending_id != request_id && !self.needs_response(pending_id) {
                continue;
            }
            let outcome: Result<(), OracleServiceError> = async {
                let (response_code, response_result) =
                    apply_oracle_filter(code, &data, pending_request.filter.as_deref(), request_id);

                // The builder reports the effective code, which may have been
                // downgraded to `ResponseTooLarge` or `InsufficientFunds`.
                let (response_tx, response_code, backup_tx) = {
                    let snapshot = self.snapshots.snapshot();
                    let (response_tx, response_code) = self.tx_builder.build_response_tx(
                        &snapshot,
                        &pending_request,
                        pending_id,
                        response_code,
                        response_result,
                        &oracle_nodes,
                        self.settings.network,
                        false,
                    )?;
                    let (backup_tx, _) = self.tx_builder.build_response_tx(
                        &snapshot,
                        &pending_request,
                        pending_id,
                        OracleResponseCode::ConsensusUnreachable,
                        Vec::new(),
                        &oracle_nodes,
                        self.settings.network,
                        true,
                    )?;
                    (response_tx, response_code, backup_tx)
                };

                tracing::debug!(
                    target: "neo::oracle",
                    request_id,
                    pending_id,
                    response_hash = %response_tx.hash(),
                    backup_hash = %backup_tx.hash(),
                    code = ?response_code,
                    "oracle response transactions built"
                );

                let wallet = self.wallet.read().clone().ok_or_else(|| {
                    OracleServiceError::Processing("wallet not available".to_string())
                })?;
                let accounts = wallet.oracle_accounts(&oracle_nodes);
                if accounts.is_empty() {
                    return Err(OracleServiceError::Processing(
                        "wallet has no unlocked designated oracle account".to_string(),
                    ));
                }
                let tx_data = get_sign_data_vec(&response_tx, self.settings.network)
                    .map_err(|error| OracleServiceError::Processing(error.to_string()))?;
                let backup_data = get_sign_data_vec(&backup_tx, self.settings.network)
                    .map_err(|error| OracleServiceError::Processing(error.to_string()))?;

                for (account, oracle_pub) in accounts {
                    self.check_assignment(generation, &self.snapshots.snapshot(), Some(&account))?;
                    let tx_sign = self
                        .sign_response_transaction(
                            pending_id,
                            account,
                            &response_tx,
                            tx_data.clone(),
                            false,
                        )
                        .await?;
                    self.check_assignment(generation, &self.snapshots.snapshot(), Some(&account))?;
                    let backup_sign = self
                        .sign_response_transaction(
                            pending_id,
                            account,
                            &backup_tx,
                            backup_data.clone(),
                            true,
                        )
                        .await?;

                    // If the tip changes during the last signer wait, leave
                    // no local template behind to suppress the next scan.
                    let proof = self
                        .sign_submission(generation, pending_id, &tx_sign, account, &oracle_pub)
                        .await?;
                    let _lifecycle = self.lifecycle_lock.lock();
                    let snapshot = self.snapshots.snapshot();
                    self.check_assignment(generation, &snapshot, Some(&account))?;
                    self.add_response_tx_sign(
                        &snapshot,
                        pending_id,
                        oracle_pub.clone(),
                        tx_sign.clone(),
                        Some(response_tx.clone()),
                        Some(backup_tx.clone()),
                        Some(backup_sign),
                    )?;
                    self.broadcast_signature(
                        &mut broadcasts,
                        pending_id,
                        tx_sign,
                        oracle_pub,
                        proof,
                    );
                }
                Ok(())
            }
            .await;

            match outcome {
                Ok(()) => processed_ids.push(pending_id),
                Err(OracleServiceError::Disabled) => break,
                Err(error) => {
                    tracing::warn!(
                        target: "neo::oracle",
                        request_id,
                        pending_id,
                        %error,
                        "oracle response processing failed for request; skipping"
                    );
                }
            }
        }

        finish_broadcasts(broadcasts).await;

        tracing::debug!(target: "neo::oracle", request_id, "oracle request processed");
        Ok(processed_ids)
    }
}

pub(super) fn apply_oracle_filter(
    code: OracleResponseCode,
    data: &str,
    filter: Option<&str>,
    request_id: u64,
) -> (OracleResponseCode, Vec<u8>) {
    if code != OracleResponseCode::Success {
        return (code, Vec::new());
    }
    match filter_json(data, filter) {
        Ok(result) => (OracleResponseCode::Success, result),
        Err(OracleServiceError::ResponseTooLarge(err)) => {
            tracing::warn!(
                target: "neo::oracle",
                request_id,
                filter = ?filter,
                error = %err,
                "oracle filter result exceeded maximum size"
            );
            (OracleResponseCode::ResponseTooLarge, Vec::new())
        }
        Err(err) => {
            tracing::warn!(
                target: "neo::oracle",
                request_id,
                filter = ?filter,
                error = %err,
                "oracle filter failed"
            );
            (OracleResponseCode::Error, Vec::new())
        }
    }
}
