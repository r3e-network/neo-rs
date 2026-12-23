use super::*;
use neo_cryptography::ECPoint;
use neo_primitives::WitnessScope;
use neo_vm::binary_serializer::BinarySerializer;
#[derive(Default)]
struct WitnessContractCache {
    current: Option<Option<Arc<ContractState>>>,
    calling: Option<Option<Arc<ContractState>>>,
}

impl WitnessContractCache {
    fn resolve_contract(
        app: &ApplicationEngine,
        hash: Option<UInt160>,
    ) -> Result<Option<Arc<ContractState>>> {
        let Some(hash) = hash else {
            return Ok(None);
        };
        if let Some(contract) = app.contracts.get(&hash) {
            return Ok(Some(Arc::clone(contract)));
        }
        if let Some(contract) = app.cached_contract_metadata(&hash) {
            return Ok(Some(contract));
        }
        Ok(app
            .native_state_reader
            .contract(app.snapshot_cache.as_ref(), &hash)?
            .map(Arc::new))
    }

    fn current(&mut self, app: &ApplicationEngine) -> Result<Option<&ContractState>> {
        if self.current.is_none() {
            let loaded = Self::resolve_contract(app, app.current_script_hash())?;
            self.current = Some(loaded);
        }
        Ok(self.current.as_ref().and_then(|c| c.as_deref()))
    }

    fn calling(&mut self, app: &ApplicationEngine) -> Result<Option<&ContractState>> {
        if self.calling.is_none() {
            let loaded = Self::resolve_contract(app, app.get_calling_script_hash())?;
            self.calling = Some(loaded);
        }
        Ok(self.calling.as_ref().and_then(|c| c.as_deref()))
    }
}

impl ApplicationEngine {
    /// Installs an opt-in witness override hook (strictly for local dev/fork
    /// sandboxes; production and consensus engines always leave this `None`).
    pub fn set_witness_override(
        &mut self,
        hook: Option<Arc<dyn Fn(&UInt160) -> bool + Send + Sync>>,
    ) {
        self.witness_override = hook;
    }

    /// Validates that the provided hash has a matching witness in the current
    /// transaction, also reporting how many of the signer's own witness rules
    /// were evaluated (C# v3.11.2 `CheckWitnessInternal(hash, out int rulesCount)`).
    /// This matches C# ApplicationEngine.CheckWitnessInternal exactly, including witness rules.
    pub(crate) fn check_witness_internal_counted(&self, hash: &UInt160) -> Result<(bool, i64)> {
        // 1. Calling script hash always succeeds.
        if self.get_calling_script_hash() == Some(*hash) {
            return Ok((true, 0));
        }
        // 1b. Opt-in dev/fork-sandbox impersonation hook (always `None` in consensus).
        if let Some(hook) = self.witness_override.as_ref()
            && hook(hash)
        {
            return Ok((true, 0));
        }
        let Some(container) = self.script_container.as_ref() else {
            return Ok((false, 0));
        };
        // 2. Transaction container path (witness rules and scopes).
        if let Some(tx) = container.as_any().downcast_ref::<Transaction>() {
            let mut signers = std::borrow::Cow::Borrowed(tx.signers());
            // OracleResponse transactions inherit signers from the original request.
            if let Some(oracle_id) = tx.attributes().iter().find_map(|attr| match attr {
                TransactionAttribute::OracleResponse(resp) => Some(resp.id),
                _ => None,
            }) {
                let Some(original_signers) = self
                    .native_state_reader
                    .oracle_original_signers(self.snapshot_cache.as_ref(), oracle_id)?
                else {
                    return Err(Error::invalid_operation(
                        "Oracle request or original transaction not found".to_string(),
                    ));
                };
                signers = std::borrow::Cow::Owned(original_signers);
            }
            let Some(signer) = signers.iter().find(|s| s.account == *hash) else {
                return Ok((false, 0));
            };
            // Scope-derived rules are free and evaluated in exact C# `Signer.GetScopeRules()`
            // order (`Global`, `CalledByEntry`, `CustomContracts`, `CustomGroups`);
            // only the signer's own witness rules are priced through `rules_count`.
            let scopes = signer.scopes();
            if scopes == WitnessScope::GLOBAL {
                return Ok((true, 0));
            }
            let mut contract_cache = WitnessContractCache::default();
            if scopes.contains(WitnessScope::CALLED_BY_ENTRY)
                && self.match_witness_condition_cached(
                    &WitnessCondition::CalledByEntry,
                    &mut contract_cache,
                )?
            {
                return Ok((true, 0));
            }
            if scopes.contains(WitnessScope::CUSTOM_CONTRACTS)
                && self
                    .current_script_hash()
                    .is_some_and(|current| signer.allowed_contracts.contains(&current))
            {
                return Ok((true, 0));
            }
            if scopes.contains(WitnessScope::CUSTOM_GROUPS) && !signer.allowed_groups.is_empty() {
                if !self.has_call_flags(CallFlags::READ_STATES) {
                    return Err(Error::invalid_operation(
                        "CallFlags::READ_STATES is required to evaluate Group witness conditions"
                            .to_string(),
                    ));
                }
                if let Some(contract) = contract_cache.current(self)?
                    && signer.allowed_groups.iter().any(|group| {
                        contract
                            .manifest
                            .groups
                            .iter()
                            .any(|entry| entry.pub_key == *group)
                    })
                {
                    return Ok((true, 0));
                }
            }
            if scopes.contains(WitnessScope::WITNESS_RULES) {
                for (index, rule) in signer.rules.iter().enumerate() {
                    if self.match_witness_condition_cached(&rule.condition, &mut contract_cache)? {
                        return Ok((rule.action == WitnessRuleAction::Allow, index as i64 + 1));
                    }
                }
                return Ok((false, signer.rules.len() as i64));
            }
            return Ok((false, 0));
        }
        // 3. Non-transaction containers require ReadStates and use verifying script hashes.
        if !self.has_call_flags(CallFlags::READ_STATES) {
            return Err(Error::invalid_operation(
                "Read states not allowed".to_string(),
            ));
        }
        let hashes = self
            .witness_hash_resolver
            .resolve(container.as_ref(), self.snapshot_cache.as_ref());
        Ok((hashes.contains(hash), 0))
    }
    /// Validates that the provided hash has a matching witness in the current transaction.
    fn check_witness_internal(&self, hash: &UInt160) -> Result<bool> {
        self.check_witness_internal_counted(hash)
            .map(|(result, _)| result)
    }
    /// Checks whether the specified hash has witnessed the current execution.
    ///
    /// Public wrapper for C# `CheckWitness(UInt160)` semantics.
    pub fn check_witness(&self, hash: &UInt160) -> Result<bool> {
        self.check_witness_internal(hash)
    }
    /// Backwards-compatible alias mirroring `check_witness`.
    pub fn check_witness_hash(&self, hash: &UInt160) -> Result<bool> {
        self.check_witness_internal(hash)
    }

    /// Fast direct-entry witness verification for a transaction signer when no
    /// `OracleResponse` attribute or `WITNESS_RULES` scope requires snapshot lookups.
    ///
    /// Returns `Some(true)` only when authorization is proven without mutating state;
    /// returns `None` to signal canonical fallback in all other cases.
    pub fn check_witness_hash_direct_entry(
        &self,
        account: &UInt160,
        target_contract: &UInt160,
    ) -> Option<bool> {
        if self.witness_override.is_some() {
            return None;
        }
        let container = self.script_container.as_ref()?;
        let tx = container.as_any().downcast_ref::<Transaction>()?;
        if tx
            .attributes()
            .iter()
            .any(|attr| matches!(attr, TransactionAttribute::OracleResponse(_)))
        {
            return None;
        }
        let signer = tx.signers().iter().find(|s| s.account == *account)?;
        let scopes = signer.scopes();
        if scopes == WitnessScope::GLOBAL
            || scopes.contains(WitnessScope::CALLED_BY_ENTRY)
            || (scopes.contains(WitnessScope::CUSTOM_CONTRACTS)
                && signer.allowed_contracts.contains(target_contract))
        {
            return Some(true);
        }
        None
    }
    /// Evaluates a witness condition in the current execution context.
    /// Matches all Neo N3 witness condition types.
    #[cfg(test)]
    pub(in crate::application_engine) fn match_witness_condition(
        &self,
        condition: &WitnessCondition,
    ) -> Result<bool> {
        let mut cache = WitnessContractCache::default();
        self.match_witness_condition_cached(condition, &mut cache)
    }

    fn match_witness_condition_cached(
        &self,
        condition: &WitnessCondition,
        cache: &mut WitnessContractCache,
    ) -> Result<bool> {
        match condition {
            WitnessCondition::Boolean { value } => Ok(*value),
            WitnessCondition::Not { condition } => {
                Ok(!self.match_witness_condition_cached(condition.as_ref(), cache)?)
            }
            WitnessCondition::And { conditions } => {
                for sub in conditions {
                    if !self.match_witness_condition_cached(sub, cache)? {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            WitnessCondition::Or { conditions } => {
                for sub in conditions {
                    if self.match_witness_condition_cached(sub, cache)? {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
            WitnessCondition::ScriptHash { hash } => Ok(self.current_script_hash() == Some(*hash)),
            WitnessCondition::CalledByContract { hash } => {
                Ok(self.get_calling_script_hash() == Some(*hash))
            }
            WitnessCondition::CalledByEntry => {
                if !self.has_current_context {
                    return Err(Error::invalid_operation("No current execution context"));
                }
                Ok(self.current_called_by_entry)
            }
            WitnessCondition::Group { group } => {
                if !self.has_call_flags(CallFlags::READ_STATES) {
                    return Err(Error::invalid_operation(
                        "CallFlags::READ_STATES is required to evaluate Group witness conditions"
                            .to_string(),
                    ));
                }
                let contract = cache.current(self)?;
                self.contract_matches_group(contract, group)
            }
            WitnessCondition::CalledByGroup { group } => {
                if !self.has_call_flags(CallFlags::READ_STATES) {
                    return Err(Error::invalid_operation(
                        "CallFlags::READ_STATES is required to evaluate CalledByGroup witness conditions"
                            .to_string(),
                    ));
                }
                let contract = cache.calling(self)?;
                self.contract_matches_group(contract, group)
            }
        }
    }
    fn contract_matches_group(
        &self,
        contract: Option<&ContractState>,
        group: &[u8],
    ) -> Result<bool> {
        let Some(contract) = contract else {
            return Ok(false);
        };
        if contract
            .manifest
            .groups
            .iter()
            .any(|entry| entry.pub_key.as_bytes() == group)
        {
            return Ok(true);
        }
        let group_point =
            ECPoint::from_bytes_with_curve(neo_cryptography::ECCurve::Secp256r1, group)
                .map_err(|e| Error::invalid_data(format!("Invalid witness group: {e}")))?;
        Ok(contract
            .manifest
            .groups
            .iter()
            .any(|entry| entry.pub_key == group_point))
    }
    /// Gets the current execution context.
    /// This matches C# ApplicationEngine.CurrentContext exactly.
    pub fn current_context(&self) -> Option<&ExecutionContext> {
        // This implements the C# logic: engine.CurrentContext property
        self.vm_engine.current_context()
    }
    /// Deletes storage items by prefix.
    pub fn delete_storage_by_prefix(&mut self, prefix: &[u8]) -> Result<()> {
        let keys: Vec<_> = self
            .snapshot_cache
            .find(None, SeekDirection::Forward)
            .filter(|(key, _)| key.suffix().starts_with(prefix))
            .map(|(key, _)| key)
            .collect();
        for key in keys {
            self.record_rw_storage_write_key(&key);
            self.snapshot_cache.delete(&key);
            self.invalidate_shared_cache_for_native_write(key.id());
        }
        Ok(())
    }
    /// Gets the trigger type.
    pub fn get_trigger_type(&self) -> TriggerType {
        self.trigger
    }
    /// Returns all storage entries for a given contract.
    pub fn storage_entries_for_contract(
        &self,
        contract_hash: &UInt160,
    ) -> Vec<(StorageKey, StorageItem)> {
        let Some(contract_id) = self.get_contract_id_by_hash(contract_hash) else {
            return Vec::new();
        };
        let prefix = StorageKey::new(contract_id, Vec::new());
        self.snapshot_cache
            .find(Some(&prefix), SeekDirection::Forward)
            .collect()
    }
    /// Finds storage entries with a prefix.
    pub fn find_storage_entries_with_prefix(
        &self,
        contract_hash: &UInt160,
        prefix: &[u8],
    ) -> Vec<(StorageKey, StorageItem)> {
        let Some(contract_id) = self.get_contract_id_by_hash(contract_hash) else {
            return Vec::new();
        };
        self.promote_reads_for_storage_iterator();
        let search_key = StorageKey::from_slice(contract_id, prefix);
        self.snapshot_cache
            .find(Some(&search_key), SeekDirection::Forward)
            .collect()
    }
    /// Registers a weak lifetime token for an engine-owned iterator id so
    /// iterators whose `IteratorInterop` handle was dropped by the VM can be
    /// reclaimed automatically.
    pub(crate) fn track_iterator_token(&mut self, iterator_id: u32, token: std::sync::Weak<()>) {
        self.iterator_tokens.insert(iterator_id, token);
    }

    fn prune_dropped_iterators(&mut self) {
        if self.storage_iterators.len() < 4 || self.iterator_tokens.is_empty() {
            return;
        }
        let dropped: Vec<u32> = self
            .iterator_tokens
            .iter()
            .filter_map(|(&id, token)| (token.strong_count() == 0).then_some(id))
            .collect();
        for id in dropped {
            self.iterator_tokens.remove(&id);
            self.storage_iterators.remove(&id);
        }
    }

    /// Creates a storage iterator.
    /// This matches C# Neo's ApplicationEngine.Find method exactly.
    pub fn create_storage_iterator(
        &mut self,
        results: Vec<(StorageKey, StorageItem)>,
    ) -> Result<u32> {
        self.prune_dropped_iterators();
        let iterator_id = self.allocate_iterator_id()?;
        let iterator = StorageIterator::new(results, 0, FindOptions::None);
        self.storage_iterators.insert(iterator_id, iterator);
        Ok(iterator_id)
    }
    /// Creates a storage iterator with specific options.
    /// This matches C# Neo's ApplicationEngine.Find method with FindOptions exactly.
    pub fn create_storage_iterator_with_options(
        &mut self,
        results: Vec<(StorageKey, StorageItem)>,
        prefix_length: usize,
        options: FindOptions,
    ) -> Result<u32> {
        self.prune_dropped_iterators();
        let iterator_id = self.allocate_iterator_id()?;
        let iterator = StorageIterator::new(results, prefix_length, options);
        self.storage_iterators.insert(iterator_id, iterator);
        Ok(iterator_id)
    }
    /// Stores an existing storage iterator and returns its identifier.
    pub fn store_storage_iterator(&mut self, iterator: StorageIterator) -> Result<u32, String> {
        self.prune_dropped_iterators();
        let iterator_id = self.allocate_iterator_id().map_err(|err| err.to_string())?;
        self.storage_iterators.insert(iterator_id, iterator);
        Ok(iterator_id)
    }
    /// Gets a storage iterator by ID.
    pub fn get_storage_iterator(&self, iterator_id: u32) -> Option<&StorageIterator> {
        self.storage_iterators.get(&iterator_id)
    }
    /// Gets a mutable storage iterator by ID.
    pub fn get_storage_iterator_mut(&mut self, iterator_id: u32) -> Option<&mut StorageIterator> {
        self.storage_iterators.get_mut(&iterator_id)
    }
    /// Removes a storage iterator from the engine and returns it.
    ///
    /// This is primarily used by the RPC layer to persist iterators across requests
    /// without keeping them attached to the engine's internal iterator table.
    pub fn take_storage_iterator(&mut self, iterator_id: u32) -> Option<StorageIterator> {
        self.iterator_tokens.remove(&iterator_id);
        self.storage_iterators.remove(&iterator_id)
    }
    /// Advances a storage iterator to the next element.
    /// Returns true if successful, false if at the end.
    pub fn iterator_next(&mut self, iterator_id: u32) -> Result<bool> {
        match self.storage_iterators.get_mut(&iterator_id) {
            Some(iterator) => iterator.try_next().map_err(Error::invalid_operation),
            None => Err(Error::not_found(format!(
                "Iterator {iterator_id} not found"
            ))),
        }
    }
    /// Gets the current value from a storage iterator.
    pub fn iterator_value(&self, iterator_id: u32) -> Result<StackItem> {
        match self.storage_iterators.get(&iterator_id) {
            Some(iterator) => Ok(iterator.value()),
            None => Err(Error::not_found(format!(
                "Iterator {iterator_id} not found"
            ))),
        }
    }
    /// Removes a storage iterator (cleanup).
    pub fn dispose_iterator(&mut self, iterator_id: u32) -> Result<()> {
        self.iterator_tokens.remove(&iterator_id);
        self.storage_iterators.remove(&iterator_id);
        Ok(())
    }
    /// Sets the current script hash.
    pub fn set_current_script_hash(&mut self, hash: Option<UInt160>) {
        self.current_script_hash = hash;
    }
    /// Sets the calling script hash.
    /// This is primarily used for testing purposes to simulate contract callers.
    ///
    /// When a current execution context exists, the hash is also stored in the
    /// context state's `native_calling_script_hash` so that
    /// [`refresh_context_tracking`] preserves it across native contract calls.
    #[doc(hidden)]
    pub fn set_calling_script_hash(&mut self, hash: Option<UInt160>) {
        self.calling_script_hash = hash;
        // Propagate into the execution context state so that
        // refresh_context_tracking() (which re-derives calling_script_hash
        // from the context) does not discard the value.
        if let Some(state_arc) = self.active_context_state.as_ref() {
            state_arc.lock().native_calling_script_hash = hash;
        }
        // Also store as an override so refresh_context_tracking preserves it
        // when no execution context exists (e.g. direct call_native_contract
        // invocations in tests).
        self.native_calling_override = hash;
    }
    fn allocate_iterator_id(&mut self) -> Result<u32> {
        let id = self.next_iterator_id;
        self.next_iterator_id = self
            .next_iterator_id
            .checked_add(1)
            .ok_or_else(|| Error::invalid_operation("Iterator identifier overflow"))?;
        Ok(id)
    }
    /// Gets contract ID for a given hash.
    pub(super) fn get_contract_id_by_hash(&self, hash: &UInt160) -> Option<i32> {
        if let Some(contract) = self.contracts.get(hash) {
            return Some(contract.id);
        }
        self.native_registry.get(hash).map(|native| native.id())
    }
    /// Sets a storage item directly (for testing and internal use).
    pub fn set_storage(&mut self, key: StorageKey, item: StorageItem) -> Result<()> {
        let contract_id = key.id();
        if self.snapshot_cache.get(&key).is_some() {
            self.snapshot_cache.update(key.clone(), item);
        } else {
            self.snapshot_cache.add(key.clone(), item);
        }
        self.record_rw_storage_write_key(&key);
        self.invalidate_shared_cache_for_native_write(contract_id);
        Ok(())
    }
    /// Gets a storage item directly (for testing and internal use).
    pub fn get_storage(&self, key: &StorageKey) -> Option<StorageItem> {
        let item = self.snapshot_cache.get(key);
        self.record_rw_storage_read(key.id(), key.suffix(), item.is_some());
        item
    }
    /// Deletes a storage item directly (for testing and internal use).
    pub fn delete_storage(&mut self, key: &StorageKey) -> Result<()> {
        self.snapshot_cache.delete(key);
        self.record_rw_storage_write_key(key);
        self.invalidate_shared_cache_for_native_write(key.id());
        Ok(())
    }
    /// Gets the storage context for a native contract.
    pub fn get_native_storage_context(&self, contract_hash: &UInt160) -> Result<StorageContext> {
        // Create storage context for native contracts using the best available source:
        // preloaded contract metadata first, then native registry fallback.
        let contract_id = self
            .get_contract(contract_hash)
            .map(|contract| contract.id)
            .or_else(|| {
                self.native_registry
                    .get(contract_hash)
                    .map(|native| native.id())
            })
            .ok_or_else(|| {
                Error::not_found(format!("Native contract not found: {contract_hash}"))
            })?;
        Ok(StorageContext {
            id: contract_id,
            is_read_only: false,
        })
    }
    /// Gets a storage item by key (legacy API for native contracts).
    pub fn get_storage_item_legacy(&self, key: &[u8]) -> Option<Vec<u8>> {
        if let Some(current_hash) = &self.current_script_hash
            && let Ok(context) = self.get_native_storage_context(current_hash)
        {
            return self.get_storage_item(&context, key);
        }
        None
    }
    /// Puts a storage item (legacy API for native contracts).
    pub fn put_storage_item_legacy(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        if let Some(current_hash) = &self.current_script_hash {
            let context = self.get_native_storage_context(current_hash)?;
            return self.put_storage_item(&context, key, value);
        }
        Err(Error::invalid_operation(
            "No current contract context".to_string(),
        ))
    }
    /// Creates the script hash of a single-key (signature) account, charging the
    /// CheckSig fee (`System.Contract.CreateStandardAccount`).
    pub fn create_standard_account(&mut self, public_key: &[u8]) -> Result<UInt160> {
        // Neo v3.11.6 (`ApplicationEngine.Contract.cs:158-168`): `CreateStandardAccount`
        // takes `ReadOnlyMemory<byte>` and charges the pre-HF_Huyao CheckSig fee
        // BEFORE decoding the public key.
        if !self.is_hardfork_enabled(Hardfork::HfHuyao) {
            let fee = if self.is_hardfork_enabled(Hardfork::HfAspidochelone) {
                CHECK_SIG_PRICE
            } else {
                1 << 8
            };
            self.add_cpu_fee(fee)?;
        }
        // C# decodes either compressed (33B) or uncompressed (65B) secp256r1 encoding.
        let point =
            ECPoint::from_bytes_with_curve(neo_cryptography::ECCurve::Secp256r1, public_key)
                .map_err(|error| {
                    Error::invalid_operation(format!("Invalid public key: {error}"))
                })?;
        let compressed = point
            .encode_point(true)
            .map_err(|error| Error::invalid_operation(format!("Invalid public key: {error}")))?;
        let script = Helper::signature_redeem_script(&compressed);
        let hash = UInt160::from_bytes(&Crypto::hash160(&script))
            .map_err(|e| Error::invalid_operation(format!("Invalid script hash: {e}")))?;
        Ok(hash)
    }
    /// Creates the script hash of an m-of-n multisig account
    /// (`System.Contract.CreateMultisigAccount`).
    pub fn create_multisig_account(
        &mut self,
        required_signatures: i32,
        public_keys_items: Vec<StackItem>,
    ) -> Result<UInt160> {
        // Neo v3.11.6 (`[MaxArrayLength(1024)]`, PR #4909): validate public key array length
        // before element conversion.
        if public_keys_items.len() > 1024 {
            return Err(Error::invalid_operation(format!(
                "Array length {} exceeds maximum allowed length of 1024.",
                public_keys_items.len()
            )));
        }
        // C# `CreateMultisigAccount(int m, byte[][] pubKeys)`: parameter conversion
        // (`item.GetSpan()` -> `byte[]`) runs in `OnSysCall` BEFORE bounds validation
        // and fee charging; validate convertibility without copying large buffers up front.
        for item in &public_keys_items {
            match item {
                StackItem::ByteString(_)
                | StackItem::Buffer(_)
                | StackItem::Integer(_)
                | StackItem::Boolean(_) => {}
                other => {
                    other.as_bytes().map_err(|_| {
                        Error::invalid_operation("Cannot convert to bytes".to_string())
                    })?;
                }
            }
        }
        let count = public_keys_items.len() as i64;
        let m = required_signatures as i64;
        if !(1 <= m && m <= count && count <= 1024) {
            return Err(Error::invalid_operation(format!(
                "Invalid multisig parameters: m={m}, publicKeys.Count={count}"
            )));
        }
        let m = m as usize;
        // The fee is charged before DecodePublicKeys runs: legacy
        // hardforks keep the CheckSig-per-key rule, Huyao uses its per-key
        // price (C# `CreateMultisigAccountPricePerKey`).
        if !self.is_hardfork_enabled(Hardfork::HfHuyao) {
            let fee = if self.is_hardfork_enabled(Hardfork::HfAspidochelone) {
                CHECK_SIG_PRICE
                    .checked_mul(count)
                    .ok_or_else(|| Error::invalid_operation("Multisig fee overflow"))?
            } else {
                1 << 8
            };
            self.add_cpu_fee(fee)?;
        } else {
            let femto = op_code_prices_v1::CREATE_MULTISIG_ACCOUNT_PRICE_PER_KEY
                .checked_mul(count)
                .and_then(|value| value.checked_mul(i64::from(self.exec_fee_factor)))
                .ok_or_else(|| Error::invalid_operation("Multisig fee overflow"))?;
            self.add_femto_gas(femto, true)?;
        }
        // The keys are decoded after fee charging (`DecodePublicKeys`).
        let mut public_keys: Vec<ECPoint> = Vec::with_capacity(public_keys_items.len());
        for item in public_keys_items {
            let point = match &item {
                StackItem::ByteString(bytes) => {
                    ECPoint::from_bytes_with_curve(neo_cryptography::ECCurve::Secp256r1, bytes)
                }
                _ => {
                    let bytes = item.as_bytes().map_err(|_| {
                        Error::invalid_operation("Cannot convert to bytes".to_string())
                    })?;
                    ECPoint::from_bytes_with_curve(neo_cryptography::ECCurve::Secp256r1, &bytes)
                }
            }
            .map_err(|error| {
                Error::invalid_operation(format!("Invalid multisig public key: {error}"))
            })?;
            public_keys.push(point);
        }
        // The keys go into the script sorted (C# `Contract.CreateMultiSigRedeemScript`).
        let script = crate::contract::Contract::try_create_multi_sig_redeem_script(m, &public_keys)
            .map_err(Error::invalid_operation)?;
        let hash = UInt160::from_bytes(&Crypto::hash160(&script))
            .map_err(|e| Error::invalid_operation(format!("Invalid script hash: {e}")))?;
        Ok(hash)
    }
    /// Deletes a storage item (legacy API for native contracts).
    pub fn delete_storage_item_legacy(&mut self, key: &[u8]) -> Result<()> {
        if let Some(current_hash) = &self.current_script_hash {
            let context = self.get_native_storage_context(current_hash)?;
            return self.delete_storage_item(&context, key);
        }
        Err(Error::invalid_operation(
            "No current contract context".to_string(),
        ))
    }
    /// Synchronizes cached script hash, calling hash, and call flags from the current VM execution context.
    pub fn refresh_context_tracking(&mut self) -> Result<()> {
        let current = self.vm_engine.engine().current_context().cloned();
        let depth = self.vm_engine.engine().invocation_stack().len();
        self.refresh_context_tracking_from(current.as_ref(), depth)
    }

    /// Synchronizes cached context tracking using an already-borrowed `ExecutionEngine`.
    pub(crate) fn refresh_context_tracking_with_vm(&mut self, vm: &ExecutionEngine) -> Result<()> {
        self.refresh_context_tracking_from(vm.current_context(), vm.invocation_stack().len())
    }

    fn refresh_context_tracking_from(
        &mut self,
        current_context: Option<&ExecutionContext>,
        depth: usize,
    ) -> Result<()> {
        self.cached_invocation_depth = depth;
        if let Some(current_context) = current_context {
            let state_arc = current_context
                .get_state_with_factory::<ExecutionContextState, _>(ExecutionContextState::new);
            self.has_current_context = true;
            self.active_context_state = Some(Arc::clone(&state_arc));
            let (
                stored_script_hash,
                call_flags,
                calling_script_hash,
                called_by_entry,
                context_snapshot,
            ) = {
                let state = state_arc.lock();
                let stored_script_hash = state.script_hash;
                let calling_script_hash = state
                    .native_calling_script_hash
                    .or(state.calling_script_hash)
                    .or_else(|| {
                        state.calling_context.as_ref().and_then(|ctx| {
                            let ctx_state = ctx.get_state_with_factory::<ExecutionContextState, _>(
                                ExecutionContextState::new,
                            );
                            let ctx_state = ctx_state.lock();
                            ctx_state
                                .script_hash
                                .or_else(|| UInt160::from_bytes(&ctx.script_hash()).ok())
                        })
                    });
                (
                    stored_script_hash,
                    state.call_flags,
                    calling_script_hash,
                    state.called_by_entry,
                    state.snapshot_cache.clone(),
                )
            };
            let current_hash = match stored_script_hash {
                Some(hash) => hash,
                None => UInt160::from_bytes(&current_context.script_hash())
                    .map_err(|e| Error::invalid_operation(format!("Invalid script hash: {e}")))?,
            };
            self.current_script_hash = Some(current_hash);
            if self.entry_script_hash.is_none() {
                self.entry_script_hash = Some(current_hash);
            }
            self.call_flags = call_flags;
            self.calling_script_hash = calling_script_hash;
            self.current_called_by_entry = called_by_entry;
            self.snapshot_cache =
                context_snapshot.unwrap_or_else(|| Arc::clone(&self.original_snapshot_cache));
        } else {
            self.has_current_context = false;
            self.active_context_state = None;
            self.current_script_hash = None;
            // Preserve an explicitly set calling_script_hash override when no
            // execution context is loaded (e.g. direct call_native_contract).
            self.calling_script_hash = self.native_calling_override;
            self.current_called_by_entry = true;
            self.entry_script_hash = None;
            self.call_flags = CallFlags::ALL;
            self.snapshot_cache = Arc::clone(&self.original_snapshot_cache);
        }
        Ok(())
    }
    /// Registers native contracts in the contracts HashMap so they can be found
    pub(super) fn register_native_contracts(&mut self) {
        let block_height = self.current_block_index();
        self.register_native_contracts_at(block_height, None);
    }

    pub(super) fn register_native_contracts_at(
        &mut self,
        block_height: u32,
        precomputed_hf_mask: Option<u32>,
    ) {
        type NativeContractStateKey = (std::any::TypeId, UInt160, i32, u32);
        static NATIVE_CONTRACT_STATE_CACHE: OnceLock<
            parking_lot::RwLock<HashMap<NativeContractStateKey, Arc<ContractState>>>,
        > = OnceLock::new();

        if !self.has_hardfork_activation_at(block_height) {
            return;
        }
        let block_hf_mask =
            precomputed_hf_mask.unwrap_or_else(|| self.compute_hardfork_mask(block_height));
        let (primary, contracts) = self.native_registry.snapshot_parts();
        let cache =
            NATIVE_CONTRACT_STATE_CACHE.get_or_init(|| parking_lot::RwLock::new(HashMap::new()));
        for contract in primary.iter().chain(contracts.values()) {
            let is_active = contract.is_active_with(
                &|hf, h| {
                    if h == block_height {
                        (block_hf_mask & (1u32 << hf.index())) != 0
                    } else {
                        self.is_hardfork_enabled_at(hf, h)
                    }
                },
                block_height,
            );
            if !is_active {
                continue;
            }
            let (should_initialize, _hardforks_now) = contract
                .is_initialize_block_with(&|hf| self.hardfork_activation_height(hf), block_height);
            if !should_initialize {
                continue;
            }
            let hash = contract.hash();
            if !self.contracts.contains_key(&hash) {
                let state_arc = if contract.has_static_contract_state() {
                    let cache_key = (
                        contract.as_any().type_id(),
                        hash,
                        contract.id(),
                        block_hf_mask,
                    );
                    if let Some(cached) = cache.read().get(&cache_key).cloned() {
                        Some(cached)
                    } else {
                        contract
                            .contract_state_with(
                                &|hf, h| {
                                    if h == block_height {
                                        (block_hf_mask & (1u32 << hf.index())) != 0
                                    } else {
                                        self.is_hardfork_enabled_at(hf, h)
                                    }
                                },
                                block_height,
                            )
                            .map(|state| {
                                let arc = Arc::new(state);
                                let mut guard = cache.write();
                                if guard.len() < 1024 {
                                    guard.insert(cache_key, Arc::clone(&arc));
                                }
                                arc
                            })
                    }
                } else {
                    contract
                        .contract_state_with(
                            &|hf, h| {
                                if h == block_height {
                                    (block_hf_mask & (1u32 << hf.index())) != 0
                                } else {
                                    self.is_hardfork_enabled_at(hf, h)
                                }
                            },
                            block_height,
                        )
                        .map(Arc::new)
                };
                if let Some(state_arc) = state_arc {
                    self.contracts.insert(hash, state_arc);
                    self.contracts_dirty = true;
                }
            }
            // Initialization runs from ContractManagement.OnPersist so genesis
            // notifications stay in C# order: initialize, then Deploy, per
            // native contract. Doing it here emits the NEO and GAS mints
            // before any Deploy.
        }
    }
    pub(super) fn refresh_policy_settings(&mut self) {
        let block_height = self.persisting_index();
        let faun_enabled = self.is_hardfork_enabled(Hardfork::HfFaun);
        self.refresh_policy_settings_at(block_height, faun_enabled);
    }

    pub(super) fn refresh_policy_settings_at(&mut self, block_height: u32, faun_enabled: bool) {
        if let Some(policy) = self.policy_contract() {
            // Neo v3.11.6 (`ApplicationEngine.cs:269-270`): OnPersist reads the Policy value
            // stored by the previous block, so Faun scaling uses `block_height - 1`.
            let fee_factor_index = if self.trigger == TriggerType::OnPersist && block_height > 0 {
                block_height - 1
            } else {
                block_height
            };
            let fee_faun_enabled = if fee_factor_index == block_height {
                faun_enabled
            } else {
                self.is_hardfork_enabled_at(Hardfork::HfFaun, fee_factor_index)
            };
            let on_persist_transition =
                self.trigger == TriggerType::OnPersist && block_height > 0 && !fee_faun_enabled;
            let policy_id = policy.id();
            let store_generation = self.snapshot_cache.store_generation();
            let can_cache = store_generation > 0
                && super::fees_events_native::native_fee_cache_enabled()
                && !self.native_fee_cache_dirty
                && self.snapshot_cache.has_backing_store()
                && !self.snapshot_cache.has_pending_contract_writes(policy_id);
            if can_cache
                && let Some((exec_fee_factor, storage_price)) = self
                    .native_contract_cache
                    .lock()
                    .policy_fees(store_generation, fee_faun_enabled, on_persist_transition)
            {
                self.exec_fee_factor = exec_fee_factor;
                self.storage_price = storage_price;
                return;
            }

            if let Some((exec_fee_factor, storage_price)) =
                policy.direct_policy_fee_settings(self, fee_faun_enabled, false)
            {
                if let Some(value) = exec_fee_factor {
                    self.exec_fee_factor = value;
                }
                if let Some(value) = storage_price {
                    self.storage_price = value;
                }
            } else {
                let mut got_pico = false;
                if fee_faun_enabled
                    && let Ok(raw) = policy.invoke(self, "getExecPicoFeeFactor", &[])
                    && !raw.is_empty()
                {
                    let mut buffer = [0u8; 4];
                    let len = raw.len().min(4);
                    buffer[..len].copy_from_slice(&raw[..len]);
                    self.exec_fee_factor = u32::from_le_bytes(buffer);
                    got_pico = true;
                }
                if !got_pico
                    && let Ok(raw) = policy.invoke(self, "getExecFeeFactor", &[])
                    && !raw.is_empty()
                {
                    let mut buffer = [0u8; 4];
                    let len = raw.len().min(4);
                    buffer[..len].copy_from_slice(&raw[..len]);
                    let val = u32::from_le_bytes(buffer);
                    self.exec_fee_factor = val * (FEE_FACTOR as u32);
                }
                if let Ok(raw) = policy.invoke(self, "getStoragePrice", &[])
                    && !raw.is_empty()
                {
                    let mut buffer = [0u8; 4];
                    let len = raw.len().min(4);
                    buffer[..len].copy_from_slice(&raw[..len]);
                    self.storage_price = u32::from_le_bytes(buffer);
                }
            }
            if can_cache {
                self.native_contract_cache.lock().cache_policy_fees(
                    super::native_contract_cache::CachedPolicyFees {
                        store_generation,
                        faun_enabled: fee_faun_enabled,
                        on_persist_transition,
                        exec_fee_factor: self.exec_fee_factor,
                        storage_price: self.storage_price,
                    },
                );
            }
        }
    }
    pub(super) fn initialize_nonce_data(
        container: Option<&Arc<dyn Verifiable>>,
        persisting_block: Option<&Block>,
    ) -> [u8; 16] {
        let mut data = [0u8; 16];
        if let Some(container) = container
            && let Some(transaction) = container.as_any().downcast_ref::<Transaction>()
        {
            // Canonical Transaction uses try_hash(); on failure fall back to zero bytes
            // rather than panicking or using the generic double-SHA default.
            if let Ok(hash) = transaction.try_hash() {
                data.copy_from_slice(&hash.as_ref()[..16]);
            }
        }
        if let Some(block) = persisting_block {
            let nonce_bytes = block.header.nonce().to_le_bytes();
            for (slot, byte) in data.iter_mut().take(8).zip(nonce_bytes.iter()) {
                *slot ^= *byte;
            }
        }
        data
    }
    /// Converts a VM stack item into bytes, mirroring the C# helper.
    pub fn stack_item_to_bytes(item: StackItem) -> Result<Vec<u8>, String> {
        if matches!(item, StackItem::Null) {
            return BinarySerializer::serialize(
                &StackItem::null(),
                &ExecutionEngineLimits::default(),
            );
        }
        match item.as_bytes() {
            Ok(bytes) => Ok(bytes),
            Err(_) => BinarySerializer::serialize(&item, &ExecutionEngineLimits::default()),
        }
    }
}
