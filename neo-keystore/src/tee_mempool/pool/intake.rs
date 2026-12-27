use super::*;
use neo_cryptography::Hex;
impl TeeMempool {
    /// Create a new TEE mempool.
    ///
    /// With the default config (`encrypt_contents = false`) the mempool is
    /// byte-for-byte identical to the pre-Phase-A behavior (plaintext
    /// storage). If `config.encrypt_contents` is set to `true` through this
    /// constructor, the mempool enables content encryption with the default
    /// `EncryptionMode::TeeSealedKey` KEM (the enclave is already at hand);
    /// use [`TeeMempool::with_content_encryption`] to select the committee
    /// epoch-key KEM explicitly.
    pub fn new(enclave: Arc<TeeEnclave>, config: TeeMempoolConfig) -> TeeResult<Self> {
        let encryption = if config.encrypt_contents {
            Some(ContentEncryption {
                kem: Arc::new(KeyEncapsulation::TeeSealed(enclave.clone())),
            })
        } else {
            None
        };
        Self::with_encryption(enclave, config, encryption)
    }

    /// Create a new TEE mempool sharing an explicit [`KeyEncapsulation`] handle
    /// so client-facing intake envelopes and deferred `resolve_pending` share
    /// the exact same epoch key.
    pub fn with_kem(
        enclave: Arc<TeeEnclave>,
        mut config: TeeMempoolConfig,
        kem: Arc<KeyEncapsulation>,
    ) -> TeeResult<Self> {
        config.encrypt_contents = true;
        Self::with_encryption(enclave, config, Some(ContentEncryption { kem }))
    }

    /// Create a new TEE mempool with encrypted contents (Privacy Mode Phase A).
    ///
    /// Strictly opt-in: this forces `encrypt_contents = true` and installs
    /// the requested KEM mode:
    ///
    /// * [`EncryptionMode::CommitteeKey`] — the pool generates a fresh random
    ///   epoch key for the configured epoch id (kept in memory only; a
    ///   restart starts a new epoch, and leftovers from a previous epoch
    ///   fail closed at decrypt time);
    /// * [`EncryptionMode::TeeSealedKey`] — data keys are wrapped with the
    ///   enclave sealing key and guarded by the external rollback floor.
    pub fn with_content_encryption(
        enclave: Arc<TeeEnclave>,
        config: TeeMempoolConfig,
        encryption: ContentEncryptionConfig,
    ) -> TeeResult<Self> {
        let kem = match encryption.mode {
            EncryptionMode::MlKem768 { epoch_id } => Arc::new(KeyEncapsulation::MlKem768(
                crate::tee_mempool::crypto::MlKem768KemKey::generate(epoch_id)?,
            )),
            EncryptionMode::TeeSealedKey => Arc::new(KeyEncapsulation::TeeSealed(enclave.clone())),
        };
        let mut config = config;
        config.encrypt_contents = true;
        Self::with_encryption(enclave, config, Some(ContentEncryption { kem }))
    }

    /// Common constructor body shared by the public constructors.
    fn with_encryption(
        enclave: Arc<TeeEnclave>,
        config: TeeMempoolConfig,
        content_encryption: Option<ContentEncryption>,
    ) -> TeeResult<Self> {
        if !enclave.is_ready() {
            return Err(TeeError::EnclaveNotInitialized);
        }

        info!(
            "Creating TEE mempool with policy {:?}, capacity {}, encrypted contents {}",
            config.ordering_policy,
            config.capacity,
            content_encryption.is_some()
        );

        Ok(Self {
            enclave,
            config,
            content_encryption,
            transactions: RwLock::new(HashMap::new()),
            ordered: RwLock::new(BTreeMap::new()),
            fee_tracker: RwLock::new(FeeMedianTracker::default()),
            sequence_counter: RwLock::new(0),
            current_batch: RwLock::new(0),
            last_batch_time: RwLock::new(Instant::now()),
            ordering_proof: RwLock::new(None),
        })
    }

    /// Add a transaction to the mempool
    ///
    /// Returns the assigned sequence number if successful.
    ///
    /// With content encryption enabled the payload is sealed before storage
    /// and the plaintext buffer is zeroized; encryption failure fails closed
    /// (the transaction is not added).
    pub fn add_transaction(
        &self,
        tx_hash: [u8; 32],
        mut tx_data: Vec<u8>,
        network_fee: i64,
        system_fee: i64,
        sender: [u8; 20],
    ) -> TeeResult<u64> {
        if tx_data.len() > MAX_TEE_TX_DATA_BYTES {
            tx_data.zeroize();
            return Err(TeeError::Other(format!(
                "Transaction payload ({} bytes) exceeds maximum {MAX_TEE_TX_DATA_BYTES}",
                tx_data.len()
            )));
        }

        // Fail fast on guaranteed capacity/duplicate rejections before incrementing
        // the sequence counter or invoking encryption / KEM operations.
        {
            let transactions = self.transactions.read();
            if transactions.len() >= self.config.capacity {
                tx_data.zeroize();
                return Err(TeeError::MempoolFull);
            }
            if transactions.contains_key(&tx_hash) {
                tx_data.zeroize();
                return Err(TeeError::Other("Transaction already in pool".to_string()));
            }
        }

        // Assign sequence number atomically
        let sequence = {
            let mut counter = self.sequence_counter.write();
            *counter += 1;
            *counter
        };

        // Check if we need to start a new batch
        self.maybe_rotate_batch();

        // Create timing info
        let batch_id = *self.current_batch.read();
        let timing = TransactionTiming::new(sequence).with_batch(batch_id);

        // Reference fee anchoring the FcfsWithGasCap fee cap: O(log N) incremental median lookup.
        let reference_fee = if matches!(
            self.config.ordering_policy,
            FairOrderingPolicy::FcfsWithGasCap { .. }
        ) {
            self.fee_tracker.read().median()
        } else {
            0
        };

        // Compute ordering key based on policy
        let ordering_key = compute_ordering_key(
            self.config.ordering_policy,
            &timing,
            &tx_hash,
            network_fee,
            reference_fee,
        );

        // Phase A: seal the payload at intake when content encryption is
        // enabled. The stored bytes are the ciphertext envelope; the
        // plaintext buffer is zeroized immediately after sealing.
        let (stored_data, content_state) = match &self.content_encryption {
            Some(encryption) => {
                let ciphertext = ContentCipher::seal(&tx_data, &tx_hash, &encryption.kem)?;
                tx_data.zeroize();
                (ciphertext.encode()?, ContentState::Encrypted)
            }
            None => (tx_data, ContentState::Resolved),
        };

        let entry = TeeMempoolEntry {
            hash: tx_hash,
            data: stored_data,
            timing,
            ordering_key: ordering_key.clone(),
            network_fee,
            system_fee,
            sender,
            content_state,
            resolved_data: None,
        };

        // Insert into both indexes atomically under write locks to keep both
        // indexes consistent under concurrent writers.
        let mut transactions = self.transactions.write();
        let mut ordered = self.ordered.write();

        if transactions.len() >= self.config.capacity {
            return Err(TeeError::MempoolFull);
        }

        if transactions.contains_key(&tx_hash) {
            return Err(TeeError::Other("Transaction already in pool".to_string()));
        }

        transactions.insert(tx_hash, entry);
        if let Some(replaced_hash) = ordered.insert(ordering_key, tx_hash)
            && replaced_hash != tx_hash
        {
            // Roll back on unexpected index collision.
            transactions.remove(&tx_hash);
            return Err(TeeError::Other(
                "Ordering index collision while inserting transaction".to_string(),
            ));
        }
        self.fee_tracker.write().insert(network_fee);

        debug!(
            "Added transaction {} with sequence {sequence} to batch {batch_id}",
            Hex::encode(&tx_hash[..8])
        );

        Ok(sequence)
    }

    /// Insert an already-encrypted [`MempoolCiphertext`] envelope directly as
    /// [`ContentState::Encrypted`] without storing or broadcasting plaintext.
    ///
    /// Fails closed when content encryption is not enabled, capacity is full,
    /// or `tx_hash` is already present.
    pub fn add_ciphertext(
        &self,
        tx_hash: [u8; 32],
        ciphertext_bytes: Vec<u8>,
        network_fee: i64,
        system_fee: i64,
        sender: [u8; 20],
    ) -> TeeResult<u64> {
        if self.content_encryption.is_none() {
            return Err(TeeError::Other(
                "add_ciphertext requires content encryption to be enabled".to_string(),
            ));
        }
        if ciphertext_bytes.len() > MAX_TEE_TX_DATA_BYTES.saturating_add(4096) {
            return Err(TeeError::Other(
                "Encrypted transaction envelope exceeds maximum size".to_string(),
            ));
        }
        // Validate wire envelope header before accepting into pool.
        let _ = MempoolCiphertext::decode(&ciphertext_bytes)?;

        {
            let transactions = self.transactions.read();
            if transactions.len() >= self.config.capacity {
                return Err(TeeError::MempoolFull);
            }
            if transactions.contains_key(&tx_hash) {
                return Err(TeeError::Other("Transaction already in pool".to_string()));
            }
        }

        let sequence = {
            let mut counter = self.sequence_counter.write();
            *counter += 1;
            *counter
        };
        self.maybe_rotate_batch();
        let batch_id = *self.current_batch.read();
        let timing = TransactionTiming::new(sequence).with_batch(batch_id);
        let reference_fee = if matches!(
            self.config.ordering_policy,
            FairOrderingPolicy::FcfsWithGasCap { .. }
        ) {
            self.fee_tracker.read().median()
        } else {
            0
        };
        let ordering_key = compute_ordering_key(
            self.config.ordering_policy,
            &timing,
            &tx_hash,
            network_fee,
            reference_fee,
        );
        let entry = TeeMempoolEntry {
            hash: tx_hash,
            data: ciphertext_bytes,
            timing,
            ordering_key: ordering_key.clone(),
            network_fee,
            system_fee,
            sender,
            content_state: ContentState::Encrypted,
            resolved_data: None,
        };

        let mut transactions = self.transactions.write();
        let mut ordered = self.ordered.write();
        if transactions.len() >= self.config.capacity {
            return Err(TeeError::MempoolFull);
        }
        if transactions.contains_key(&tx_hash) {
            return Err(TeeError::Other("Transaction already in pool".to_string()));
        }
        transactions.insert(tx_hash, entry);
        if let Some(replaced_hash) = ordered.insert(ordering_key, tx_hash)
            && replaced_hash != tx_hash
        {
            transactions.remove(&tx_hash);
            return Err(TeeError::Other(
                "Ordering index collision while inserting ciphertext".to_string(),
            ));
        }
        self.fee_tracker.write().insert(network_fee);
        Ok(sequence)
    }

    /// Remove a transaction from the mempool
    pub fn remove_transaction(&self, tx_hash: &[u8; 32]) -> bool {
        self.remove_if(tx_hash, |_| true)
    }

    /// Remove only the resolved bytes inspected by a proposal worker. An N3
    /// transaction ID alone cannot identify the reviewed witnesses.
    pub fn remove_resolved_if_unchanged(&self, tx_hash: &[u8; 32], reviewed: &[u8]) -> bool {
        self.remove_if(tx_hash, |entry| {
            self.resolved_bytes(entry) == Some(reviewed)
        })
    }

    fn remove_if(
        &self,
        tx_hash: &[u8; 32],
        predicate: impl FnOnce(&TeeMempoolEntry) -> bool,
    ) -> bool {
        let mut transactions = self.transactions.write();
        if !transactions.get(tx_hash).is_some_and(predicate) {
            return false;
        }
        let mut ordered = self.ordered.write();

        if let Some(entry) = transactions.remove(tx_hash) {
            ordered.remove(&entry.ordering_key);
            self.fee_tracker.write().remove(entry.network_fee);
            true
        } else {
            false
        }
    }

    /// Maybe rotate to a new batch based on time
    fn maybe_rotate_batch(&self) {
        let should_rotate = {
            let last_time = self.last_batch_time.read();
            last_time.elapsed() >= self.config.batch_interval
        };

        if should_rotate {
            let mut batch = self.current_batch.write();
            let mut last_time = self.last_batch_time.write();
            if last_time.elapsed() >= self.config.batch_interval {
                *batch += 1;
                *last_time = Instant::now();
                debug!("Rotated to batch {}", *batch);
            }
        }
    }
}
