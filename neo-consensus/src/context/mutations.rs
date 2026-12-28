use super::*;
impl ConsensusContext {
    /// Marks the proposed transaction set as locally present and verified.
    ///
    /// The upper layer must call this only after validating every hash in
    /// `proposed_tx_hashes` (C# checks `Transactions.ContainsKey` for all of
    /// them before signing or assembling a block).
    pub fn mark_transactions_available(&mut self) {
        self.transactions_available = true;
    }

    /// Records transactions rejected by a `ChangeView` sender.
    ///
    /// SECURITY: a single validator may contribute at most
    /// [`MAX_REJECTED_HASHES_PER_VALIDATOR_PER_BLOCK`] distinct hashes per
    /// block. Without that budget a Byzantine validator could keep sending
    /// `ChangeView` messages carrying fresh hashes to grow
    /// [`Self::rejected_tx_validators`] without bound. Re-reporting a hash that
    /// is already attributed to the sender is free and does not consume budget.
    ///
    /// Returns the number of hashes newly attributed to `validator_index` and
    /// whether the sender's budget was exhausted before every offered hash was
    /// recorded.
    pub fn record_rejected_hashes(
        &mut self,
        validator_index: u8,
        hashes: &[UInt256],
    ) -> (usize, bool) {
        let mut recorded = 0;
        let mut exhausted = false;
        for hash in hashes {
            let already_attributed = self
                .rejected_tx_validators
                .get(hash)
                .is_some_and(|validators| validators.contains(&validator_index));
            if already_attributed {
                continue;
            }
            let used = self
                .rejected_hash_counts
                .get(&validator_index)
                .copied()
                .unwrap_or(0);
            if used >= MAX_REJECTED_HASHES_PER_VALIDATOR_PER_BLOCK {
                exhausted = true;
                break;
            }
            self.rejected_tx_validators
                .entry(*hash)
                .or_default()
                .insert(validator_index);
            self.rejected_hash_counts.insert(validator_index, used + 1);
            recorded += 1;
        }
        (recorded, exhausted)
    }

    /// Resets the context for a new view
    pub fn reset_for_new_view(&mut self, new_view: u8, timestamp: u64) {
        if new_view == 0 {
            self.last_change_views.clear();
        } else {
            self.last_change_views = self
                .change_views
                .iter()
                .filter_map(|(&validator_index, &(entry_new_view, _reason))| {
                    if entry_new_view < new_view {
                        return None;
                    }
                    let invocation_script = self
                        .change_view_invocations
                        .get(&validator_index)
                        .filter(|inv| !inv.is_empty())
                        .cloned()?;
                    Some((
                        validator_index,
                        LastChangeViewEntry {
                            original_view: entry_new_view.saturating_sub(1),
                            timestamp: self
                                .last_change_view_timestamps
                                .get(&validator_index)
                                .copied()
                                .unwrap_or(0),
                            invocation_script,
                        },
                    ))
                })
                .collect();
        }
        self.enter_view(new_view, timestamp);
        self.clear_proposal();
        if let Some(my_index) = self.my_index {
            self.last_seen_messages.insert(my_index, self.block_index);
        }
        // Keep change_views for recovery
    }

    /// Enters `view_number`: resets the round timer and re-derives this node's role.
    fn enter_view(&mut self, view_number: u8, timestamp: u64) {
        self.view_number = view_number;
        self.view_start_time = timestamp;
        self.timer_timeout = None;
        self.proposal_requested = false;
        self.state = if self.is_primary() {
            ConsensusState::Primary
        } else {
            ConsensusState::Backup
        };
    }

    /// Clears the current proposal and the signatures collected for it.
    fn clear_proposal(&mut self) {
        self.proposed_block_hash = None;
        self.preparation_hash = None;
        self.proposed_timestamp = 0;
        self.proposed_tx_hashes.clear();
        self.transactions_available = false;
        self.nonce = 0;
        self.prepare_request_received = false;
        self.prepare_responses.clear();
        self.prepare_response_hashes.clear();
        self.prepare_request_invocation = None;
        self.pending_commit_validators.clear();
    }

    /// Resets the context for a new block
    pub fn reset_for_new_block(&mut self, block_index: u32, timestamp: u64) {
        self.block_index = block_index;
        self.enter_view(0, timestamp);

        // Clear all data
        self.version = 0;
        self.prev_hash = UInt256::zero();
        self.prev_timestamp = 0;
        self.next_consensus = None;
        self.clear_proposal();
        self.rejected_tx_validators.clear();
        self.rejected_hash_counts.clear();
        self.commits.clear();
        self.pending_commit_validators.clear();
        self.commit_view_numbers.clear();
        self.change_views.clear();
        self.change_view_invocations.clear();
        self.last_change_views.clear();
        self.commit_invocations.clear();
        self.last_change_view_timestamps.clear();
        // Preserve C# LastSeenMessage history across blocks. On first setup,
        // initialize every validator to the previous block so they are not
        // treated as failed before the round has received any messages, and
        // unconditionally mark our own validator alive at the current block
        // (matching C# ConsensusContext.Reset).
        let previous_block = block_index.saturating_sub(1);
        for validator in &self.validators {
            self.last_seen_messages
                .entry(validator.index)
                .or_insert(previous_block);
        }
        if let Some(my_index) = self.my_index {
            self.last_seen_messages.insert(my_index, block_index);
        }

        // Clear message hash caches at the block boundary.
        self.seen_message_hashes.clear();
        self.recovery_response_hashes.clear();
        self.recovery_response_budget.clear();
        self.pending_commit_block_sig = None;
        self.local_commit_persistence = None;
    }

    /// Rejects an index that does not name a validator of this round.
    fn ensure_validator_index(&self, validator_index: u8) -> ConsensusResult<()> {
        if validator_index as usize >= self.validator_count() {
            return Err(ConsensusError::InvalidValidatorIndex(validator_index));
        }
        Ok(())
    }

    /// Adds a prepare response invocation script
    pub fn add_prepare_response(
        &mut self,
        validator_index: u8,
        invocation_script: Vec<u8>,
        preparation_hash: Option<UInt256>,
    ) -> ConsensusResult<()> {
        self.ensure_validator_index(validator_index)?;
        self.prepare_responses
            .insert(validator_index, invocation_script);
        if let Some(hash) = preparation_hash {
            self.prepare_response_hashes.insert(validator_index, hash);
        }
        Ok(())
    }

    /// Drops buffered `PrepareResponse` entries whose `preparation_hash` does not match `expected`.
    ///
    /// Must run whenever `preparation_hash` is established (both when accepting a
    /// remote `PrepareRequest` and when the primary creates its own proposal) so
    /// stale or equivocated early responses cannot occupy a validator slot and
    /// block its valid response with `AlreadyReceived`.
    pub fn purge_mismatched_prepare_responses(&mut self, expected: UInt256) -> usize {
        let before_count = self.prepare_responses.len();
        self.prepare_responses
            .retain(|idx, _| self.prepare_response_hashes.get(idx) == Some(&expected));
        self.prepare_response_hashes
            .retain(|_, hash| *hash == expected);
        before_count - self.prepare_responses.len()
    }

    /// Adds a commit signature
    pub fn add_commit(
        &mut self,
        validator_index: u8,
        view_number: u8,
        signature: Vec<u8>,
    ) -> ConsensusResult<()> {
        self.ensure_validator_index(validator_index)?;
        if self.commits.contains_key(&validator_index) {
            return Err(ConsensusError::AlreadyReceived(validator_index));
        }
        self.commits.insert(validator_index, signature);
        self.pending_commit_validators.remove(&validator_index);
        self.commit_view_numbers
            .insert(validator_index, view_number);
        Ok(())
    }

    /// Adds a change view request monotonically per validator, ignoring stale or
    /// duplicate requests (`new_view <= existing`) just like C#
    /// `ConsensusService.OnChangeViewMessageReceived`.
    pub fn add_change_view(
        &mut self,
        validator_index: u8,
        new_view: u8,
        reason: ChangeViewReason,
        timestamp: u64,
    ) -> ConsensusResult<()> {
        self.ensure_validator_index(validator_index)?;
        if let Some((expected_view, _)) = self.change_views.get(&validator_index)
            && new_view <= *expected_view
        {
            return Ok(());
        }
        self.change_views
            .insert(validator_index, (new_view, reason));
        self.last_change_view_timestamps
            .insert(validator_index, timestamp);
        Ok(())
    }

    /// Changes the active timer, matching C# `ChangeTimer`.
    ///
    /// The timer is represented by its start timestamp and duration so callers
    /// can deterministically reschedule it without relying on wall-clock state.
    pub fn change_timer(&mut self, timestamp: u64, timeout: u64) {
        self.view_start_time = timestamp;
        self.timer_timeout = Some(timeout);
    }

    /// Marks the primary proposal request as dispatched after the initial timer.
    pub fn mark_proposal_requested(&mut self) {
        self.proposal_requested = true;
    }

    /// Reschedules the timer for a prospective view during a view change.
    pub fn change_timer_for_view(&mut self, timestamp: u64, view_number: u8) {
        self.change_timer(timestamp, self.shifted_timeout(view_number));
    }

    /// Extends the active timer by a fraction of a block interval.
    ///
    /// This matches C# `ExtendTimerByFactor`: elapsed time is removed from the
    /// existing delay, then `factor * block_time / M` is added. A timer is never
    /// shortened by this operation.
    pub fn extend_timer_by_factor(&mut self, current_time: u64, factor: u64) {
        // C# only extends an active normal-round timer. Once this node has
        // requested a view change or sent Commit (including buffered pre-proposal
        // commits in `pending_commit_validators`), the deadline is governed by
        // the recovery/view-change path and must remain unchanged.
        if self.view_changing() || self.has_sent_commit() {
            return;
        }
        let elapsed = current_time.saturating_sub(self.view_start_time);
        let current_timeout = self.get_timeout();
        let extension = self
            .effective_block_time()
            .saturating_mul(factor)
            .checked_div(self.m().max(1) as u64)
            .unwrap_or(0);
        // Keep the original deadline and move it forward by the extension.
        // If that deadline has already elapsed, C# leaves the timer untouched.
        let next_deadline = current_timeout.saturating_add(extension);
        if next_deadline > elapsed {
            self.change_timer(current_time, next_deadline - elapsed);
        }
    }

    /// Updates the last seen message for a validator (monotonically keeping the highest block).
    pub fn update_last_seen_message(&mut self, validator_index: u8, block_index: u32) {
        self.last_seen_messages
            .entry(validator_index)
            .and_modify(|seen| *seen = (*seen).max(block_index))
            .or_insert(block_index);
    }

    /// Marks a message hash as seen (replay attack prevention)
    ///
    /// This method adds the message hash to the cache to prevent duplicate processing.
    /// The cache is automatically cleared when starting a new block via `reset_for_new_block()`.
    ///
    /// Security: uses a bounded LRU cache (`MAX_MESSAGE_CACHE_SIZE`) to prevent memory
    /// exhaustion attacks while avoiding a clear-all window for recently seen messages.
    ///
    /// # Arguments
    /// * `hash` - The message hash to mark as seen
    pub fn mark_message_seen(&mut self, hash: &UInt256) {
        if self.seen_message_hashes.contains(hash) {
            return;
        }
        self.seen_message_hashes.put(*hash, ());
    }

    /// Marks `hash` as verification-rejected at timestamp `now` (ms).
    ///
    /// Fail-closed capacity behavior: the cache is hard-bounded by LRU
    /// eviction at [`MAX_REJECTED_MESSAGE_CACHE_SIZE`]. An evicted hash merely
    /// degrades to the pre-fix behavior of one extra secp256r1 verification
    /// per replay — an attacker can never turn eviction into acceptance of an
    /// invalid message, and memory remains bounded under flood.
    pub fn mark_message_rejected(&mut self, hash: &UInt256, now: u64) {
        if let Some(timestamp) = self.rejected_message_hashes.get_mut(hash) {
            // Rejected again after the TTL expired: slide the window forward.
            *timestamp = now;
        } else {
            self.rejected_message_hashes.put(*hash, now);
        }
    }

    /// Records a recovery response for this request payload.
    pub fn mark_recovery_response_sent(&mut self, hash: &UInt256) {
        self.recovery_response_hashes.put(*hash, ());
    }

    /// Checks and consumes the per-validator recovery-response rate limit
    /// (at most 4 responses per validator within a 2-second window).
    pub fn allow_recovery_response(&mut self, validator_index: u8, now_ms: u64) -> bool {
        const RECOVERY_RESPONSE_WINDOW_MS: u64 = 2_000;
        const MAX_RECOVERY_RESPONSES_PER_WINDOW: u8 = 4;

        let entry = self
            .recovery_response_budget
            .entry(validator_index)
            .or_insert((now_ms, 0));
        if now_ms.saturating_sub(entry.0) >= RECOVERY_RESPONSE_WINDOW_MS {
            *entry = (now_ms, 0);
        }
        if entry.1 >= MAX_RECOVERY_RESPONSES_PER_WINDOW {
            return false;
        }
        entry.1 += 1;
        true
    }

    pub(super) fn current_commit_persistence_permit(
        &self,
    ) -> ConsensusResult<Option<CommitPersistencePermit>> {
        let Some(validator_index) = self.my_index else {
            return Ok(None);
        };
        let Some(signature) = self.commits.get(&validator_index) else {
            return Ok(None);
        };
        if self.commit_view_numbers.get(&validator_index).copied() != Some(self.view_number) {
            return Ok(None);
        }
        let Some(proposal_hash) = self.proposed_block_hash else {
            return Err(ConsensusError::Persistence(
                "local Commit has no verified proposal hash".to_string(),
            ));
        };
        let permit = CommitPersistencePermit {
            block_index: self.block_index,
            view_number: self.view_number,
            validator_index,
            proposal_hash,
            signature: signature.clone(),
            recovery_state: self.to_bytes()?,
        };
        permit.validate()?;
        Ok(Some(permit))
    }

    /// Seals the exact post-signing recovery record for later egress checks.
    pub fn seal_commit_persistence_permit(&mut self) -> ConsensusResult<()> {
        self.local_commit_persistence = self.current_commit_persistence_permit()?;
        if self.local_commit_persistence.is_none() {
            return Err(ConsensusError::Persistence(
                "no current-view local Commit is available to seal".to_string(),
            ));
        }
        Ok(())
    }

    /// Saves exact recovery bytes durably (`write -> fsync -> atomic rename -> dir fsync`).
    pub fn save_bytes_durable(path: &Path, encoded: &[u8]) -> ConsensusResult<()> {
        neo_primitives::durable_fs::write_file_durable(path, encoded)?;
        Ok(())
    }

    /// Saves the consensus state to disk for crash recovery
    ///
    /// Uses atomic write (write to temp file + rename) to prevent corruption.
    /// Only saves the essential state needed to resume consensus after a restart.
    ///
    /// # Arguments
    /// * `path` - Path to save the state file
    ///
    /// # Returns
    /// * `Ok(())` on success
    /// * `Err(ConsensusError)` on IO or serialization failure
    pub fn save(&self, path: &Path) -> ConsensusResult<()> {
        let encoded = self.to_bytes()?;

        Self::save_bytes_durable(path, &encoded)?;

        tracing::debug!(
            "Saved consensus state: block={}, view={}, size={} bytes",
            self.block_index,
            self.view_number,
            encoded.len()
        );

        Ok(())
    }

    /// The subset of the context that survives a restart.
    fn persisted_state(&self) -> PersistedConsensusState {
        PersistedConsensusState {
            block_index: self.block_index,
            view_number: self.view_number,
            proposed_block_hash: self.proposed_block_hash,
            preparation_hash: self.preparation_hash,
            proposed_timestamp: self.proposed_timestamp,
            proposed_tx_hashes: self.proposed_tx_hashes.clone(),
            nonce: self.nonce,
            prepare_request_received: self.prepare_request_received,
            prepare_responses: self.prepare_responses.clone(),
            prepare_response_hashes: self.prepare_response_hashes.clone(),
            commits: self.commits.clone(),
            commit_view_numbers: self.commit_view_numbers.clone(),
            change_views: self.change_views.clone(),
            prepare_request_invocation: self.prepare_request_invocation.clone(),
            change_view_invocations: self.change_view_invocations.clone(),
            change_view_timestamps: self.last_change_view_timestamps.clone(),
            commit_invocations: self.commit_invocations.clone(),
            last_change_views: self.last_change_views.clone(),
        }
    }

    /// Serializes the persisted consensus state to bytes.
    pub fn to_bytes(&self) -> ConsensusResult<Vec<u8>> {
        Self::encode_state(&self.persisted_state())
    }

    /// Loads the consensus state from disk for crash recovery
    ///
    /// This method loads only the persisted state. The caller must provide:
    /// - `validators`: Current validator list (from chain state)
    /// - `my_index`: This node's validator index (from config)
    ///
    /// The loaded context will have:
    /// - `state`: Set to `Initial` (caller should update based on role)
    /// - `view_start_time`: Set to 0 (caller should update to current time)
    /// - `expected_block_time`: Set to 0 (caller should update)
    /// - `last_change_view_timestamps`: Empty (not persisted)
    ///
    /// # Arguments
    /// * `path` - Path to load the state file from
    /// * `validators` - Current validator list
    /// * `my_index` - This node's validator index
    ///
    /// # Returns
    /// * `Ok(ConsensusContext)` on success
    /// * `Err(ConsensusError)` on IO or deserialization failure
    pub fn load(
        path: &Path,
        validators: Vec<ValidatorInfo>,
        my_index: Option<u8>,
    ) -> ConsensusResult<Self> {
        // Read the file
        let encoded = fs::read(path)?;
        Self::from_bytes(&encoded, validators, my_index)
    }

    /// Deserializes a consensus context from raw bytes.
    pub fn from_bytes(
        encoded: &[u8],
        validators: Vec<ValidatorInfo>,
        my_index: Option<u8>,
    ) -> ConsensusResult<Self> {
        let state = Self::decode_state(encoded)?;

        tracing::info!(
            "Loaded consensus state: block={}, view={}, prepare_responses={}, commits={}, change_views={}",
            state.block_index,
            state.view_number,
            state.prepare_responses.len(),
            state.commits.len(),
            state.change_views.len()
        );

        let local_commit_persistence = my_index.and_then(|validator_index| {
            let signature = state.commits.get(&validator_index)?.clone();
            let view_number = *state.commit_view_numbers.get(&validator_index)?;
            let proposal_hash = state.proposed_block_hash?;
            (view_number == state.view_number).then(|| CommitPersistencePermit {
                block_index: state.block_index,
                view_number,
                validator_index,
                proposal_hash,
                signature,
                recovery_state: encoded.to_vec(),
            })
        });

        // Reconstruct the full context
        Ok(Self {
            block_index: state.block_index,
            view_number: state.view_number,
            validators,
            my_index,
            state: ConsensusState::Initial, // Caller should update based on role
            // SAFETY: caller MUST call set_view_start_time(current_time) (or
            // equivalent timer initialisation) immediately after from_bytes.
            // Leaving view_start_time at 0 will cause the timeout logic to fire
            // instantly on the first on_timer_tick call.
            view_start_time: 0,
            expected_block_time: 0, // Caller updates via set_expected_block_time; effective_block_time() defaults to DEFAULT_BLOCK_TIME_MS
            timer_timeout: None,
            proposal_requested: state.prepare_request_received,
            version: 0,
            prev_hash: UInt256::zero(),
            prev_timestamp: 0,
            next_consensus: None,
            max_transactions_per_block: DEFAULT_MAX_TRANSACTIONS_PER_BLOCK,
            proposed_block_hash: state.proposed_block_hash,
            preparation_hash: state.preparation_hash,
            proposed_timestamp: state.proposed_timestamp,
            proposed_tx_hashes: state.proposed_tx_hashes,
            transactions_available: false,
            rejected_tx_validators: HashMap::new(),
            rejected_hash_counts: HashMap::new(),
            nonce: state.nonce,
            prepare_request_received: state.prepare_request_received,
            prepare_responses: state.prepare_responses,
            prepare_response_hashes: state.prepare_response_hashes,
            commits: state.commits,
            pending_commit_validators: std::collections::HashSet::new(),
            commit_view_numbers: state.commit_view_numbers,
            change_views: state.change_views,
            prepare_request_invocation: state.prepare_request_invocation,
            change_view_invocations: state.change_view_invocations,
            last_change_views: state.last_change_views,
            commit_invocations: state.commit_invocations,
            last_change_view_timestamps: state.change_view_timestamps,
            last_seen_messages: HashMap::new(), // Seeded in ConsensusService::resume
            seen_message_hashes: Self::new_seen_message_cache(), // Not persisted
            rejected_message_hashes: Self::new_rejected_message_cache(), // Not persisted
            recovery_response_hashes: Self::new_seen_message_cache(), // Not persisted
            recovery_response_budget: HashMap::new(), // Not persisted
            pending_commit_block_sig: None,     // Not persisted
            local_commit_persistence,
        })
    }

    fn encode_state(state: &PersistedConsensusState) -> ConsensusResult<Vec<u8>> {
        use neo_primitives::codec::{BinaryWriter, IoResult};

        const PERSISTED_STATE_MAGIC: &[u8; 5] = b"NCON\x01";

        let encode_inner = || -> IoResult<Vec<u8>> {
            let write_opt_hash = |w: &mut BinaryWriter, h: Option<UInt256>| -> IoResult<()> {
                match h {
                    Some(hash) => {
                        w.write_bool(true)?;
                        w.write_bytes(hash.as_byte_slice())?;
                    }
                    None => w.write_bool(false)?,
                }
                Ok(())
            };
            let write_opt_bytes = |w: &mut BinaryWriter, b: Option<&[u8]>| -> IoResult<()> {
                match b {
                    Some(bytes) => {
                        w.write_bool(true)?;
                        w.write_var_bytes(bytes)?;
                    }
                    None => w.write_bool(false)?,
                }
                Ok(())
            };
            let write_u8_bytes_map =
                |w: &mut BinaryWriter, map: &HashMap<u8, Vec<u8>>| -> IoResult<()> {
                    let mut keys: Vec<u8> = map.keys().copied().collect();
                    keys.sort_unstable();
                    w.write_var_int(keys.len() as u64)?;
                    for k in keys {
                        w.write_u8(k)?;
                        w.write_var_bytes(&map[&k])?;
                    }
                    Ok(())
                };

            let mut writer = BinaryWriter::new();
            writer.write_bytes(PERSISTED_STATE_MAGIC)?;
            writer.write_u32(state.block_index)?;
            writer.write_u8(state.view_number)?;
            write_opt_hash(&mut writer, state.proposed_block_hash)?;
            write_opt_hash(&mut writer, state.preparation_hash)?;
            writer.write_u64(state.proposed_timestamp)?;
            writer.write_var_int(state.proposed_tx_hashes.len() as u64)?;
            for tx_hash in &state.proposed_tx_hashes {
                writer.write_bytes(tx_hash.as_byte_slice())?;
            }
            writer.write_u64(state.nonce)?;
            writer.write_bool(state.prepare_request_received)?;

            write_u8_bytes_map(&mut writer, &state.prepare_responses)?;

            let mut pr_hash_keys: Vec<u8> = state.prepare_response_hashes.keys().copied().collect();
            pr_hash_keys.sort_unstable();
            writer.write_var_int(pr_hash_keys.len() as u64)?;
            for k in pr_hash_keys {
                writer.write_u8(k)?;
                writer.write_bytes(state.prepare_response_hashes[&k].as_byte_slice())?;
            }

            write_u8_bytes_map(&mut writer, &state.commits)?;

            let mut cv_num_keys: Vec<u8> = state.commit_view_numbers.keys().copied().collect();
            cv_num_keys.sort_unstable();
            writer.write_var_int(cv_num_keys.len() as u64)?;
            for k in cv_num_keys {
                writer.write_u8(k)?;
                writer.write_u8(state.commit_view_numbers[&k])?;
            }

            let mut cv_keys: Vec<u8> = state.change_views.keys().copied().collect();
            cv_keys.sort_unstable();
            writer.write_var_int(cv_keys.len() as u64)?;
            for k in cv_keys {
                let (new_view, reason) = state.change_views[&k];
                writer.write_u8(k)?;
                writer.write_u8(new_view)?;
                writer.write_u8(reason as u8)?;
            }

            write_opt_bytes(&mut writer, state.prepare_request_invocation.as_deref())?;
            write_u8_bytes_map(&mut writer, &state.change_view_invocations)?;

            let mut ts_keys: Vec<u8> = state.change_view_timestamps.keys().copied().collect();
            ts_keys.sort_unstable();
            writer.write_var_int(ts_keys.len() as u64)?;
            for k in ts_keys {
                writer.write_u8(k)?;
                writer.write_u64(state.change_view_timestamps[&k])?;
            }

            write_u8_bytes_map(&mut writer, &state.commit_invocations)?;

            writer.write_var_int(state.last_change_views.len() as u64)?;
            for (k, entry) in &state.last_change_views {
                writer.write_u8(*k)?;
                writer.write_u8(entry.original_view)?;
                writer.write_u64(entry.timestamp)?;
                writer.write_var_bytes(&entry.invocation_script)?;
            }

            Ok(writer.into_bytes())
        };

        encode_inner().map_err(|err| ConsensusError::SerializationError(err.to_string()))
    }

    pub(super) fn decode_state(encoded: &[u8]) -> ConsensusResult<PersistedConsensusState> {
        use neo_primitives::codec::{IoError, IoResult, MemoryReader};

        const MAX_PERSISTED_CONSENSUS_STATE_BYTES: usize = 16 * 1024 * 1024;
        const PERSISTED_STATE_MAGIC: &[u8; 5] = b"NCON\x01";
        const MAX_TX_HASHES: usize = 65_536;
        const MAX_VALIDATOR_ENTRIES: usize = 256;
        const MAX_BLOB_BYTES: usize = 1024 * 1024;

        if encoded.len() > MAX_PERSISTED_CONSENSUS_STATE_BYTES {
            return Err(ConsensusError::State {
                message: format!(
                    "Persisted consensus state size {} exceeds maximum allowed {} bytes",
                    encoded.len(),
                    MAX_PERSISTED_CONSENSUS_STATE_BYTES
                ),
            });
        }
        let decode_inner = || -> IoResult<PersistedConsensusState> {
            let mut reader = MemoryReader::new(encoded);
            let magic = reader.read_bytes(PERSISTED_STATE_MAGIC.len())?;
            if magic != PERSISTED_STATE_MAGIC {
                return Err(IoError::invalid_data(
                    "invalid persisted consensus state magic/version",
                ));
            }

            let read_count = |r: &mut MemoryReader<'_>, max: usize| -> IoResult<usize> {
                Ok(r.read_var_int(max as u64)? as usize)
            };
            let read_hash = |r: &mut MemoryReader<'_>| -> IoResult<UInt256> {
                let bytes = r.read_bytes(UInt256::LENGTH)?;
                UInt256::from_bytes(&bytes).map_err(|err| IoError::invalid_data(err.to_string()))
            };
            let read_opt_hash = |r: &mut MemoryReader<'_>| -> IoResult<Option<UInt256>> {
                if r.read_bool()? {
                    Ok(Some(read_hash(r)?))
                } else {
                    Ok(None)
                }
            };
            let read_opt_bytes = |r: &mut MemoryReader<'_>| -> IoResult<Option<Vec<u8>>> {
                if r.read_bool()? {
                    Ok(Some(r.read_var_bytes(MAX_BLOB_BYTES)?))
                } else {
                    Ok(None)
                }
            };
            let read_u8_bytes_map = |r: &mut MemoryReader<'_>| -> IoResult<HashMap<u8, Vec<u8>>> {
                let len = read_count(r, MAX_VALIDATOR_ENTRIES)?;
                let mut map = HashMap::with_capacity(len);
                for _ in 0..len {
                    let k = r.read_u8()?;
                    let v = r.read_var_bytes(MAX_BLOB_BYTES)?;
                    if map.insert(k, v).is_some() {
                        return Err(IoError::invalid_data(
                            "duplicate validator index in persisted consensus state",
                        ));
                    }
                }
                Ok(map)
            };

            let block_index = reader.read_u32()?;
            let view_number = reader.read_u8()?;
            let proposed_block_hash = read_opt_hash(&mut reader)?;
            let preparation_hash = read_opt_hash(&mut reader)?;
            let proposed_timestamp = reader.read_u64()?;
            let tx_count = read_count(&mut reader, MAX_TX_HASHES)?;
            let mut proposed_tx_hashes = Vec::with_capacity(tx_count.min(4_096));
            for _ in 0..tx_count {
                proposed_tx_hashes.push(read_hash(&mut reader)?);
            }
            let nonce = reader.read_u64()?;
            let prepare_request_received = reader.read_bool()?;

            let prepare_responses = read_u8_bytes_map(&mut reader)?;

            let pr_hash_len = read_count(&mut reader, MAX_VALIDATOR_ENTRIES)?;
            let mut prepare_response_hashes = HashMap::with_capacity(pr_hash_len);
            for _ in 0..pr_hash_len {
                let k = reader.read_u8()?;
                let h = read_hash(&mut reader)?;
                if prepare_response_hashes.insert(k, h).is_some() {
                    return Err(IoError::invalid_data(
                        "duplicate prepare_response_hashes key",
                    ));
                }
            }

            let commits = read_u8_bytes_map(&mut reader)?;

            let cv_num_len = read_count(&mut reader, MAX_VALIDATOR_ENTRIES)?;
            let mut commit_view_numbers = HashMap::with_capacity(cv_num_len);
            for _ in 0..cv_num_len {
                let k = reader.read_u8()?;
                let v = reader.read_u8()?;
                if commit_view_numbers.insert(k, v).is_some() {
                    return Err(IoError::invalid_data("duplicate commit_view_numbers key"));
                }
            }

            let cv_len = read_count(&mut reader, MAX_VALIDATOR_ENTRIES)?;
            let mut change_views = HashMap::with_capacity(cv_len);
            for _ in 0..cv_len {
                let k = reader.read_u8()?;
                let new_view = reader.read_u8()?;
                let reason_byte = reader.read_u8()?;
                let reason = ChangeViewReason::from_byte(reason_byte).ok_or_else(|| {
                    IoError::invalid_data(format!("invalid ChangeViewReason byte: {reason_byte}"))
                })?;
                if change_views.insert(k, (new_view, reason)).is_some() {
                    return Err(IoError::invalid_data("duplicate change_views key"));
                }
            }

            let prepare_request_invocation = read_opt_bytes(&mut reader)?;
            let change_view_invocations = read_u8_bytes_map(&mut reader)?;

            let ts_len = read_count(&mut reader, MAX_VALIDATOR_ENTRIES)?;
            let mut change_view_timestamps = HashMap::with_capacity(ts_len);
            for _ in 0..ts_len {
                let k = reader.read_u8()?;
                let ts = reader.read_u64()?;
                if change_view_timestamps.insert(k, ts).is_some() {
                    return Err(IoError::invalid_data(
                        "duplicate change_view_timestamps key",
                    ));
                }
            }

            let commit_invocations = read_u8_bytes_map(&mut reader)?;

            let lcv_len = read_count(&mut reader, MAX_VALIDATOR_ENTRIES)?;
            let mut last_change_views = BTreeMap::new();
            for _ in 0..lcv_len {
                let k = reader.read_u8()?;
                let original_view = reader.read_u8()?;
                let timestamp = reader.read_u64()?;
                let invocation_script = reader.read_var_bytes(MAX_BLOB_BYTES)?;
                if last_change_views
                    .insert(
                        k,
                        LastChangeViewEntry {
                            original_view,
                            timestamp,
                            invocation_script,
                        },
                    )
                    .is_some()
                {
                    return Err(IoError::invalid_data("duplicate last_change_views key"));
                }
            }

            if reader.position() != encoded.len() {
                return Err(IoError::invalid_data(
                    "trailing bytes in persisted consensus state",
                ));
            }

            Ok(PersistedConsensusState {
                block_index,
                view_number,
                proposed_block_hash,
                preparation_hash,
                proposed_timestamp,
                proposed_tx_hashes,
                nonce,
                prepare_request_received,
                prepare_responses,
                prepare_response_hashes,
                commits,
                commit_view_numbers,
                change_views,
                prepare_request_invocation,
                change_view_invocations,
                change_view_timestamps,
                commit_invocations,
                last_change_views,
            })
        };

        decode_inner().map_err(|err| ConsensusError::SerializationError(err.to_string()))
    }
}
