//! Pending-queue signature aggregation, threshold relay and inbound submissions.
//!
//! Mirrors the reference implementation's `service/transactions/{queue,signature}.rs`
//! and `service/processing/requests/submit.rs`.
//!
//! `transactions/response.rs` (fee/witness computation for the response
//! transaction) is intentionally *not* duplicated here: it is expressed by the
//! [`ResponseTxBuilder`](crate::ports::ResponseTxBuilder) port so the Oracle
//! service stays free of ApplicationEngine and native-contract coupling.

use super::{
    MAX_PENDING_QUEUE_SIZE, OracleService, OracleServiceError, OracleSigner, OracleSnapshot,
    OracleTask, OracleWallet, ResponseTxBuilder, SIGNATURE_SEND_TIMEOUT, SignatureVerifier,
    SnapshotFactory, TxRelay,
};

use neo_cryptography::Base64;
use neo_cryptography::{Crypto, ECPoint, Hex};
use neo_execution::contract::Contract;
use neo_primitives::UInt160;
use neo_primitives::consensus::required_signatures;
use neo_protocol::get_sign_data_vec;
use neo_protocol::payloads::Transaction;
use neo_vm::ScriptBuilder;
use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::time::SystemTime;
use tokio::task::JoinHandle;

/// Builds the `submitoracleresponse` message body: the submitting oracle's
/// public key, the request id in little-endian and the transaction signature.
/// The sender (`send_response_signature`) and the verifier
/// (`submit_oracle_response`) must agree on this layout byte-for-byte.
fn submission_message(public_key: &ECPoint, request_id: u64, tx_sign: &[u8]) -> Vec<u8> {
    let mut message = Vec::with_capacity(public_key.as_bytes().len() + 8 + tx_sign.len());
    message.extend_from_slice(public_key.as_bytes());
    message.extend_from_slice(&request_id.to_le_bytes());
    message.extend_from_slice(tx_sign);
    message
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
    /// Records a signature for `request_id`, validating and aggregating it
    /// into the pending queue, and relays the response transaction once the
    /// multi-sig threshold is reached.
    pub(crate) fn add_response_tx_sign(
        &self,
        snapshot: &S::Snapshot,
        request_id: u64,
        oracle_pub: ECPoint,
        sign: Vec<u8>,
        response_tx: Option<Transaction>,
        backup_tx: Option<Transaction>,
        backup_sign: Option<Vec<u8>>,
    ) -> Result<(), OracleServiceError> {
        // Neo v3.11.6 (`OracleService.AddResponseTxSign`, PR #1173): enforce exact 64-byte signature length.
        if sign.len() != 64 {
            return Err(OracleServiceError::InvalidSignature(format!(
                "Invalid oracle response transaction signature length ({} bytes, expected 64) from '{oracle_pub}'.",
                sign.len()
            )));
        }
        if let Some(ref bsign) = backup_sign
            && bsign.len() != 64
        {
            return Err(OracleServiceError::InvalidSignature(format!(
                "Invalid oracle backup transaction signature length ({} bytes, expected 64) from '{oracle_pub}'.",
                bsign.len()
            )));
        }
        let now = SystemTime::now();
        let needs_lookup = {
            let mut queue = self.pending_queue.lock();
            if queue.len() >= MAX_PENDING_QUEUE_SIZE && !queue.contains_key(&request_id) {
                let max_timeout = self.settings.max_task_timeout;
                queue.retain(|_, task| {
                    now.duration_since(task.timestamp)
                        .is_ok_and(|elapsed| elapsed <= max_timeout)
                });
                if queue.len() >= MAX_PENDING_QUEUE_SIZE
                    && let Some(oldest_stalled) = queue
                        .iter()
                        .filter(|(_, task)| {
                            now.duration_since(task.timestamp)
                                .is_ok_and(|elapsed| elapsed > super::MAX_TASK_PENDING_TIME)
                        })
                        .min_by_key(|(_, task)| task.timestamp)
                        .map(|(&id, _)| id)
                {
                    queue.remove(&oldest_stalled);
                }
                if queue.len() >= MAX_PENDING_QUEUE_SIZE {
                    return Err(OracleServiceError::Processing(
                        "Pending queue is full".to_string(),
                    ));
                }
            }
            !queue.contains_key(&request_id)
        };

        if needs_lookup {
            let request = snapshot
                .get_request(request_id)
                .map_err(|err| OracleServiceError::Processing(err.to_string()))?
                .ok_or(OracleServiceError::RequestNotFound)?;
            if snapshot
                .transaction_block_index(&request.original_tx_id)
                .map_err(|err| OracleServiceError::Processing(err.to_string()))?
                .is_none()
            {
                return Err(OracleServiceError::RequestTransactionNotFound);
            }
        }

        let (relay_candidates, pending_journal_record) = {
            let mut queue = self.pending_queue.lock();
            let mut pending_journal_record = None;
            let task = queue.entry(request_id).or_insert_with(|| OracleTask {
                tx: None,
                backup_tx: None,
                signs: BTreeMap::new(),
                backup_signs: BTreeMap::new(),
                timestamp: now,
            });

            if let Ok(elapsed) = now.duration_since(task.timestamp)
                && elapsed > self.settings.max_task_timeout
            {
                return Err(OracleServiceError::Processing(
                    "Task has been pending for too long".to_string(),
                ));
            }

            if let Some(tx) = response_tx {
                task.tx = Some(tx.clone());
                if self.pending_journal.read().is_some() {
                    pending_journal_record = Some(super::pending_journal::PendingOracleRecord {
                        request_id,
                        url: String::new(),
                        tx_bytes: tx.to_bytes(),
                    });
                }
                let data = get_sign_data_vec(&tx, self.settings.network)
                    .map_err(|err| OracleServiceError::Processing(err.to_string()))?;
                task.signs
                    .retain(|key, value| self.verify_oracle_signature(key, &data, value));
            }

            if let Some(tx) = backup_tx {
                task.backup_tx = Some(tx.clone());
                let data = get_sign_data_vec(&tx, self.settings.network)
                    .map_err(|err| OracleServiceError::Processing(err.to_string()))?;
                task.backup_signs
                    .retain(|key, value| self.verify_oracle_signature(key, &data, value));
                if let Some(backup_sign) = backup_sign {
                    task.backup_signs.insert(oracle_pub.clone(), backup_sign);
                }
            }

            if task.tx.is_none() {
                task.signs.insert(oracle_pub.clone(), sign.clone());
                task.backup_signs.insert(oracle_pub, sign);
                return Ok(());
            }

            let (Some(tx), Some(backup_tx)) = (task.tx.as_ref(), task.backup_tx.as_ref()) else {
                return Err(OracleServiceError::Processing(
                    "oracle task missing transaction templates".to_string(),
                ));
            };

            let tx_data = get_sign_data_vec(tx, self.settings.network)
                .map_err(|err| OracleServiceError::Processing(err.to_string()))?;
            let backup_data = get_sign_data_vec(backup_tx, self.settings.network)
                .map_err(|err| OracleServiceError::Processing(err.to_string()))?;

            if self.verify_oracle_signature(&oracle_pub, &tx_data, &sign) {
                task.signs.insert(oracle_pub.clone(), sign);
            } else if self.verify_oracle_signature(&oracle_pub, &backup_data, &sign) {
                task.backup_signs.insert(oracle_pub.clone(), sign);
            } else {
                return Err(OracleServiceError::InvalidSignature(format!(
                    "Invalid oracle response transaction signature from '{oracle_pub}'."
                )));
            }

            (
                (
                    tx.clone(),
                    task.signs.clone(),
                    backup_tx.clone(),
                    task.backup_signs.clone(),
                ),
                pending_journal_record,
            )
        };

        if let Some(rec) = pending_journal_record
            && let Some(journal) = self.pending_journal.read().as_ref()
            && let Err(err) = journal.record(rec)
        {
            tracing::warn!(target: "neo::oracle", request_id, error = %err, "failed to journal pending oracle request");
        }

        let (tx, signs, backup_tx, backup_signs) = relay_candidates;
        if self.check_tx_sign(snapshot, &tx, &signs)
            || self.check_tx_sign(snapshot, &backup_tx, &backup_signs)
        {
            // Match C# plugin behavior: finished cache records completion timestamp.
            self.finished_cache
                .lock()
                .insert_at(request_id, SystemTime::now());
            self.pending_queue.lock().remove(&request_id);
            if let Some(journal) = self.pending_journal.read().as_ref()
                && let Err(err) = journal.remove(request_id)
            {
                tracing::warn!(target: "neo::oracle", request_id, error = %err, "failed to remove completed oracle request from journal");
            }
        }

        Ok(())
    }

    /// Aggregates `signs` into a multi-sig invocation script and, once the
    /// `n - (n - 1) / 3` threshold is met and the transaction is still valid,
    /// relays it. Returns true when the transaction was accepted for relay.
    pub(crate) fn check_tx_sign(
        &self,
        snapshot: &S::Snapshot,
        tx: &Transaction,
        signs: &BTreeMap<ECPoint, Vec<u8>>,
    ) -> bool {
        let Ok(height) = snapshot.ledger_height() else {
            return false;
        };
        if tx.valid_until_block() <= height {
            return false;
        }

        let Ok(oracle_nodes) = snapshot.designated_oracles(height) else {
            return false;
        };

        if oracle_nodes.is_empty() {
            return false;
        }

        let needed_threshold = required_signatures(oracle_nodes.len());
        let valid_signs: Vec<&Vec<u8>> = signs
            .iter()
            .filter(|(pubkey, _)| oracle_nodes.contains(pubkey))
            .map(|(_, sign)| sign)
            .collect();
        if valid_signs.len() < needed_threshold {
            return false;
        }

        let contract = Contract::create_multi_sig_contract(needed_threshold, &oracle_nodes);
        let mut builder = ScriptBuilder::new();
        for sign in valid_signs.into_iter().take(needed_threshold) {
            builder.emit_push(sign.as_slice());
        }
        let invocation_script = builder.to_array();

        let hashes = tx.signer_accounts();
        let Some(idx) = hashes.iter().position(|h| h == &contract.script_hash()) else {
            return false;
        };

        let mut tx_mut = tx.clone();
        let mut witnesses = tx_mut.witnesses().to_vec();
        if let Some(witness) = witnesses.get_mut(idx) {
            witness.set_invocation_script(invocation_script);
        }
        tx_mut.set_witnesses(witnesses);

        if let Err(error) = self.relay.relay_transaction(tx_mut) {
            tracing::warn!(target: "neo::oracle", %error, "failed to relay oracle response tx");
            return false;
        }

        tracing::debug!(target: "neo::oracle", tx = %tx.hash(), "oracle response tx relayed");
        true
    }

    /// Signs the submission message for `request_id` and spawns the task that
    /// broadcasts `submitoracleresponse` to every configured oracle node.
    pub(crate) async fn send_response_signature(
        &self,
        request_id: u64,
        tx_sign: Vec<u8>,
        account: UInt160,
        public_key: ECPoint,
    ) -> Result<JoinHandle<()>, OracleServiceError> {
        let message = submission_message(&public_key, request_id, &tx_sign);
        let operation_id = format!(
            "oracle-submission:{}:{request_id}:{account}:{}",
            self.settings.network,
            Hex::encode(Crypto::sha256(&message)),
        );
        let sign = self
            .sign_neo_payload(
                operation_id,
                account,
                message,
                "neo-n3-oracle-response-submission",
                BTreeMap::from([
                    ("request_id".to_string(), request_id.to_string()),
                    (
                        "oracle_public_key".to_string(),
                        Hex::encode(public_key.as_bytes()),
                    ),
                ]),
            )
            .await?;

        let settings = self.settings.clone();
        let counter = self.counter.fetch_add(1, Ordering::SeqCst);
        let https = self.https.clone();
        Ok(tokio::spawn(async move {
            let payload = serde_json::json!({
                "id": counter,
                "jsonrpc": "2.0",
                "method": "submitoracleresponse",
                "params": [
                    Base64::encode(public_key.as_bytes()),
                    request_id,
                    Base64::encode(&tx_sign),
                    Base64::encode(&sign)
                ]
            });

            let peer_client = match https.peer_client() {
                Ok(client) => client,
                Err(err) => {
                    tracing::warn!(target: "neo::oracle", %err, "failed to initialize peer oracle HTTP client");
                    return;
                }
            };
            for node in &settings.nodes {
                let Ok(url) = url::Url::parse(node) else {
                    tracing::warn!(target: "neo::oracle", node = %node, "invalid oracle node endpoint");
                    continue;
                };
                let res = peer_client
                    .post(url)
                    .timeout(SIGNATURE_SEND_TIMEOUT)
                    .json(&payload)
                    .send()
                    .await;
                match res {
                    Ok(response) => {
                        if !response.status().is_success() {
                            tracing::warn!(
                                target: "neo::oracle",
                                node = %node,
                                status = %response.status(),
                                "oracle signature rejected"
                            );
                        }
                    }
                    Err(err) => {
                        tracing::warn!(target: "neo::oracle", node = %node, %err, "failed to send oracle signature");
                    }
                }
            }
        }))
    }

    /// Records a validator's response signatures for `request_id` and
    /// submits the response transaction once enough signatures accumulate.
    pub fn submit_oracle_response(
        &self,
        oracle_pub: ECPoint,
        request_id: u64,
        tx_sign: Vec<u8>,
        msg_sign: Vec<u8>,
    ) -> Result<(), OracleServiceError> {
        if !self.is_running() {
            return Err(OracleServiceError::Disabled);
        }

        if self.finished_cache.lock().contains(&request_id) {
            return Err(OracleServiceError::RequestFinished);
        }

        let snapshot = self.snapshots.snapshot();
        let height = snapshot.ledger_height()?;
        let oracles = snapshot
            .designated_oracles(height)
            .map_err(|err| OracleServiceError::Processing(err.to_string()))?;

        if !oracles.iter().any(|key| key == &oracle_pub) {
            return Err(OracleServiceError::NotDesignated(format!(
                "{oracle_pub} isn't an oracle node."
            )));
        }

        let request = snapshot
            .get_request(request_id)
            .map_err(|err| OracleServiceError::Processing(err.to_string()))?;
        if request.is_none() {
            return Err(OracleServiceError::RequestNotFound);
        }

        // Neo v3.11.6 (`OracleService.SubmitOracleResponse`, PR #1173): enforce exact 64-byte signatures.
        if tx_sign.len() != 64 || msg_sign.len() != 64 {
            return Err(OracleServiceError::InvalidSignature(format!(
                "Invalid oracle signature length (tx_sign={}, msg_sign={}, expected 64) from '{oracle_pub}'.",
                tx_sign.len(),
                msg_sign.len()
            )));
        }

        let message = submission_message(&oracle_pub, request_id, &tx_sign);

        if !self.verify_oracle_signature(&oracle_pub, &message, &msg_sign) {
            return Err(OracleServiceError::InvalidSignature(format!(
                "Invalid oracle response transaction signature from '{oracle_pub}'."
            )));
        }

        self.add_response_tx_sign(&snapshot, request_id, oracle_pub, tx_sign, None, None, None)
    }

    /// Gets the current pending queue size (for monitoring).
    pub fn pending_queue_size(&self) -> usize {
        self.pending_queue.lock().len()
    }

    /// Checks if the pending queue is at capacity.
    pub fn is_queue_full(&self) -> bool {
        self.pending_queue.lock().len() >= MAX_PENDING_QUEUE_SIZE
    }
}
